//! The walk: one run of a step list, an iteration's `steps` or a hook's
//! list, in order, with a stack of its own.
//!
//! The walk keeps one frame per open step list in a list of its own, sized
//! when the runner was built, instead of calling itself. So nesting costs no
//! boxed future, and a poll goes no deeper as the plan nests. Each frame also
//! holds the limit its steps keep to.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use crate::plan::{MAX_DURATION, Step, Template};
use crate::protocol::http::HttpExecutor;

use super::build::StepTable;
use super::condition::decide;
use super::failure::StepFailure;
use super::inputs::{NONE, Scopes, Variables, Vu};
use super::render::{Budget, Values};
use super::report::{IterationEnd, StepId, StepReport, StepSink};
use super::request::run_request;
use super::step::Timer;

/// The walk yields before starting a step when the steps it started so far,
/// blocks included, are a positive multiple of this.
const STEPS_PER_YIELD: u64 = 16;

/// The settings a list's steps read.
#[derive(Clone, Copy)]
pub(super) struct Settings<'p> {
    /// The plan's `base_url`, which a request's `path` joins.
    pub base_url: Option<&'p Template>,
    /// How many redirects each attempt follows. This and the two below are
    /// the file's for a file hook, and the scenario's merged ones for its
    /// iterations and hooks.
    pub redirects: u32,
    /// The most bytes a value `extract` keeps may have.
    pub max_variable_size: u64,
    /// The limit of a whole hook run. An iteration doesn't read it.
    pub hook_timeout: Duration,
}

/// What a walk runs: one top-level list of a runner's table.
pub(super) struct List<'p> {
    /// The table that numbers the list.
    pub table: &'p StepTable,
    /// The list's steps.
    pub steps: &'p [Step],
    /// The number of `steps[0]`: `table.start(root)`.
    pub first: usize,
    /// What the list's steps read besides their values.
    pub settings: Settings<'p>,
}

/// Whose run it is, and so which scope its store is.
#[derive(Clone, Copy)]
pub(super) enum Own {
    /// A user's iteration, `vu_setup` or `vu_teardown`, with its numbers:
    /// the store is the user's own variables.
    User(Vu),
    /// A file-level hook: the store is the `global.` values.
    Global,
    /// A scenario's hook: the store is its `scenario.` values.
    Scenario,
}

/// What a walk reads and writes besides the plan.
pub(super) struct State<'a, S> {
    /// The session every request of the run is sent on.
    pub session: &'a mut S,
    /// Whose run it is.
    pub own: Own,
    /// The store `extract` writes: the user's variables, or the `global.`
    /// or `scenario.` values.
    pub store: &'a mut Variables,
    /// The read-only stores. The one `own` names is read from `store`
    /// instead.
    pub scopes: Scopes<'a>,
}

impl<S> State<'_, S> {
    /// The values the run's references read. A user's run (an iteration,
    /// `vu_setup` or `vu_teardown`) reads `store` as the user's own names,
    /// and `scopes` for the rest. A file or scenario hook reads its own scope
    /// from `store`, and has no value for a user's own names, `vu.id` or
    /// `vu.iteration`. A file hook has none for `scenario.` names either.
    pub(super) fn values(&self) -> Values<'_> {
        values(self.own, self.store, self.scopes)
    }

    /// The session and the values, borrowed apart, so a request step can
    /// send on the session while its checks still borrow the values.
    pub(super) fn split(&mut self) -> (&mut S, Values<'_>) {
        (self.session, values(self.own, self.store, self.scopes))
    }
}

/// The values a run of `own` reads, with `store` as its own scope.
fn values<'v>(own: Own, store: &'v Variables, scopes: Scopes<'v>) -> Values<'v> {
    match own {
        Own::User(vu) => Values {
            vu: Some(vu),
            user: store,
            scopes,
        },
        Own::Global => Values {
            vu: None,
            user: &NONE,
            scopes: Scopes {
                env: scopes.env,
                global: store,
                scenario: &NONE,
            },
        },
        Own::Scenario => Values {
            vu: None,
            user: &NONE,
            scopes: Scopes {
                env: scopes.env,
                global: scopes.global,
                scenario: store,
            },
        },
    }
}

/// One open step list: the list the walk runs, a `repeat`'s, or the branch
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
    /// The `repeat`'s own deadline. `None` for the list the walk runs, for
    /// a branch, and for a `repeat` whose deadline would overflow the clock.
    own: Option<Instant>,
    /// The limit the list's steps keep to: the earlier of `own` and the
    /// limit of the list below, the limit of the list below for a branch, or
    /// the walk's outer limit for the list the walk runs. `None` for no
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

/// Runs `list`, an iteration's `steps` or a hook's list, on `executor` and
/// `timer`, with `state`'s session and values, and reports each request
/// step to `sink` as it is judged.
///
/// - Each step starts once the one before it has ended, after a yield when
///   the steps started so far are a positive multiple of 16.
/// - A request step is built from `state`'s values, sent on its session and
///   judged, then reported. It writes or clears names in `state.store`. One
///   that reads a name with no value, or would fill in more than
///   [`MAX_FILLED_SIZE`](crate::plan::MAX_FILLED_SIZE), fails without being
///   sent. A failure of a `required` one ends the run there, wherever it is.
/// - A `wait` sleeps its duration through `timer`, `0s` included.
/// - A `repeat` runs its `steps` `count` times. Every round reuses the same
///   numbers.
/// - An `if` judges its `when` once, as it starts, against `state`'s values
///   as they are then. Under a limit, that comes after the one reading as
///   it is due, so a passed limit ends the run first. Judging reads no
///   clock and sends nothing. When `when` holds, its `then` steps run, and
///   otherwise its `else` steps. The chosen branch runs as a list of its
///   own, with one round, no deadline of its own and the limit of the list
///   around the `if`, which stays the running step of that list until the
///   branch closes. An empty branch moves on to the step after the `if`,
///   which under a limit takes one reading as it ends. An `if` isn't
///   reported.
/// - An `if` whose `when` can't be judged ends the run at once as `Failed`,
///   naming the `if`, with `unset_variable`: no branch step runs and no
///   variable changes. So does one whose `when` would fill in more than
///   `MAX_FILLED_SIZE`, a budget of its own, apart from the steps around it.
/// - A list that ends starts its next round, or else closes. When the list
///   the walk runs closes, the run is `Completed`.
///
/// Limits are instants on `timer`'s clock:
///
/// - A `repeat`'s own deadline is its `deadline`, lowered to
///   [`MAX_DURATION`], after the time it starts, or none if that would
///   overflow. Its steps keep to its limit: the earlier of its own deadline
///   and the limit around it. The list the walk runs keeps to `outer`: `None`
///   for an iteration, which has no limit, and the end of `hook_timeout` for
///   a hook run.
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
///   limit ends the run, a request step once it is reported, unless a
///   `required` failure of its own ended it first. One that ends exactly at
///   the limit doesn't, so a list whose last step ends there still finishes
///   normally, and the step due next is checked in turn.
/// - A request step's attempts and retry delays keep to the limit. A failure
///   the limit cut short is `deadline`, and ends the run whether the step is
///   `required` or not. A step that passed stays passed.
/// - A `wait` under a limit ends `duration` after the reading as it is due,
///   or at the limit if that is earlier, and is armed at that instant with
///   [`Timer::sleep_until`], so it ends by the limit even when armed late.
///   When the limit cuts it short, it ends the run once it wakes.
/// - A limit ends the run as `Failed` with `deadline`, naming the outermost
///   `repeat` whose own deadline has passed by the reading that ended it.
///   An `if` has no deadline of its own, so it is never the `repeat` named.
///   When none has passed, which only `outer` can cause, it names the step
///   of the list the walk runs that was running, even one that just ended
///   past the limit, or was due to start, which may be an `if`.
pub(super) async fn walk<E: HttpExecutor, T: Timer, S: StepSink>(
    list: &List<'_>,
    executor: &E,
    timer: &T,
    state: &mut State<'_, E::Session>,
    sink: &mut S,
    outer: Option<Instant>,
) -> IterationEnd {
    let table = list.table;
    let mut frames = Vec::with_capacity(table.depth());
    frames.push(Frame {
        steps: list.steps,
        first: list.first,
        next: 0,
        id: list.first,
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
                    run_request(&list.settings, executor, timer, state, request, limit).await;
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
                let Ok(holds) = decide(&block.when, &state.values(), &mut Budget::new()) else {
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
/// the running or due step of the bottom list, the list the walk runs, which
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
                .expect("the walk's own list is never popped before the walk returns")
                .id
        });
    IterationEnd::Failed {
        step: StepId::new(step),
        failure: StepFailure::Deadline,
    }
}

/// A future that wakes its own waker and returns `Pending` once, so the
/// runtime can run other tasks before its caller goes on. Core has no Tokio,
/// so it is written with std only.
#[derive(Default)]
pub(super) struct Yield {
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
        ClosedStop, ClosedVusLoad, Comparison, Condition, HttpSettings, IfStep, JsonNumber,
        LoadModel, PlanDraft, RepeatStep, ResourceLimits, Scenario, StatePolicy, VarRef,
        WorkloadPlan,
    };
    use crate::protocol::http::{HttpHop, HttpRequest, HttpResponse};
    use crate::protocol::{Failure, JsonValue};
    use crate::runner::render::{Got, Unset};
    use crate::runner::{ScenarioRunner, Scopes, UserState, Variables, Vu};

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

    /// Walks `steps` on `timer` with the outer limit `outer`, as user 1's
    /// first iteration, with a new user and empty scopes.
    fn walk_first(steps: Vec<Step>, timer: &impl Timer, outer: Option<Instant>) -> IterationEnd {
        let runner = runner(steps);
        let empty = Variables::new();
        let mut user = UserState::new(());
        let mut state = State {
            session: &mut user.session,
            own: Own::User(Vu {
                id: NonZeroU32::MIN,
                iteration: 0,
            }),
            store: &mut user.variables,
            scopes: Scopes {
                env: &empty,
                global: &empty,
                scenario: &empty,
            },
        };
        let mut sink = |_: StepReport| panic!("a plan of waits reports nothing");
        block_on(walk(
            &runner.list(0),
            &Unused,
            timer,
            &mut state,
            &mut sink,
            outer,
        ))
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
        let end = walk_first(steps, &timer, outer);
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
        let end = walk_first(steps, &timer, outer);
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

    /// A store that holds `name` as the string `value`.
    fn holding(name: &str, value: &str) -> Variables {
        let mut store = Variables::new();
        store
            .set(name, JsonValue::String(value.to_owned()))
            .unwrap();
        store
    }

    /// The scalar `got` holds, as these stores hold only scalars.
    fn scalar(got: Got<'_>) -> JsonValue {
        match got {
            Got::Value(value) => value.into_owned(),
            Got::Text(_) => panic!("these stores hold no list or object"),
        }
    }

    /// A file or scenario hook's values read its own store for its own scope,
    /// and give no value for the user's names, `vu.id`, `vu.iteration`, or a
    /// scope the hook can't read.
    #[test]
    fn a_hooks_values_read_its_own_store() {
        let string = |text: &str| Ok(JsonValue::String(text.to_owned()));
        let unset = [VarRef::Vu("x".into()), VarRef::VuId, VarRef::VuIteration];
        let env = holding("E", "e");
        let ignored = holding("x", "ignored");

        let mut store = holding("x", "g");
        let state = State {
            session: &mut (),
            own: Own::Global,
            store: &mut store,
            scopes: Scopes {
                env: &env,
                global: &ignored,
                scenario: &ignored,
            },
        };
        let values = state.values();
        let read = |var: VarRef| values.get(&var).map(scalar);
        assert_eq!(read(VarRef::Global("x".into())), string("g"));
        assert_eq!(read(VarRef::Env("E".into())), string("e"));
        for var in unset.iter().cloned().chain([VarRef::Scenario("x".into())]) {
            assert_eq!(read(var), Err(Unset));
        }

        let mut store = holding("x", "s");
        let global = holding("g", "g");
        let state = State {
            session: &mut (),
            own: Own::Scenario,
            store: &mut store,
            scopes: Scopes {
                env: &env,
                global: &global,
                scenario: &ignored,
            },
        };
        let values = state.values();
        let read = |var: VarRef| values.get(&var).map(scalar);
        assert_eq!(read(VarRef::Scenario("x".into())), string("s"));
        assert_eq!(read(VarRef::Global("g".into())), string("g"));
        assert_eq!(read(VarRef::Env("E".into())), string("e"));
        for var in unset.iter().cloned() {
            assert_eq!(read(var), Err(Unset));
        }

        let mut store = holding("x", "u");
        let state = State {
            session: &mut (),
            own: Own::User(Vu {
                id: NonZeroU32::MIN,
                iteration: 0,
            }),
            store: &mut store,
            scopes: Scopes {
                env: &env,
                global: &global,
                scenario: &ignored,
            },
        };
        let values = state.values();
        let read = |var: VarRef| values.get(&var).map(scalar);
        assert_eq!(read(VarRef::Vu("x".into())), string("u"));
        assert_eq!(
            read(VarRef::VuId),
            Ok(JsonValue::Number(JsonNumber::Int(1)))
        );
        assert_eq!(read(VarRef::Global("g".into())), string("g"));
        assert_eq!(read(VarRef::Scenario("x".into())), string("ignored"));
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
