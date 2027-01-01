//! The closed load scheduler, on the simulated runtime: when users start
//! and stop, which numbers they hold, and how a run ends.

use std::collections::BTreeSet;
use std::mem;
use std::ops::RangeInclusive;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{PoisonError, mpsc};
use std::thread;

use vush_core::plan::{QueuePolicy, RateSchedule, Scalar, Stage};
use vush_core::runner::{
    ClosedEnd, ClosedLoad, IterationSink, Spawn, StepId, StepSink, Team, UserSinks,
};

use super::sim::{Dropping, Sim};
use super::*;

pub(super) fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

pub(super) fn secs(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

pub(super) fn n(number: u32) -> NonZeroU32 {
    NonZeroU32::new(number).unwrap()
}

/// A fixed load of `vus` users that each run `iterations`.
pub(super) fn counted(vus: u32, iterations: u64) -> ClosedVusLoad {
    ClosedVusLoad::Fixed {
        vus: n(vus),
        stop: ClosedStop::IterationsPerVu(NonZeroU64::new(iterations).unwrap()),
    }
}

/// A fixed load of `vus` users for `duration`.
pub(super) fn timed(vus: u32, duration: Duration) -> ClosedVusLoad {
    ClosedVusLoad::Fixed {
        vus: n(vus),
        stop: ClosedStop::Duration(duration),
    }
}

/// A ramp from `start` through `stages`, each a `to` and an `over`.
fn ramp(start: u32, stages: &[(u32, Duration)]) -> ClosedVusLoad {
    ClosedVusLoad::Ramping {
        start,
        stages: stages
            .iter()
            .map(|&(to, over)| Stage { to, over })
            .collect(),
    }
}

/// A scenario named `name` with `load` and `steps`.
pub(super) fn closed(name: &str, load: ClosedVusLoad, steps: Vec<Step>) -> Scenario {
    Scenario {
        name: name.to_owned(),
        load: LoadModel::ClosedVus(load),
        ..scenario(steps)
    }
}

/// Steps that wait `then` for user `id`, and `otherwise` for every other.
pub(super) fn by_user(id: i64, then: Vec<Step>, otherwise: Vec<Step>) -> Vec<Step> {
    vec![Step::If(IfStep {
        when: Condition::Compare {
            var: VarRef::VuId,
            op: Comparison::Equals(Scalar::Number(JsonNumber::Int(id))),
        },
        then,
        otherwise,
    })]
}

/// What a team on `sim` shares for scenario `index` of a plan of
/// `scenarios`, with the scripted executor and empty values.
pub(super) fn team(scenarios: Vec<Scenario>, index: usize, sim: &Sim) -> Team<Fake, Sim> {
    team_in(plan(None, scenarios), index, sim)
}

/// The same, for scenario `index` of `plan`.
pub(super) fn team_in(plan: Arc<WorkloadPlan>, index: usize, sim: &Sim) -> Team<Fake, Sim> {
    Team {
        runner: Arc::new(ScenarioRunner::new(plan, index).unwrap()),
        executor: Arc::new(Fake::new(vec![])),
        timer: Arc::new(sim.clone()),
        env: Arc::default(),
        global: Arc::default(),
        scenario: Arc::default(),
    }
}

/// What the log saw of one user number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// A user started: its sinks were made.
    Start,
    /// The user's iteration with this count completed.
    Iteration(u64),
    /// The user's iteration with this count failed.
    Failed(u64),
    /// The user's task ended: its iteration sink dropped.
    End,
}

/// Each sighting: the time since zero, the user number and what was seen.
type Sightings = Vec<(Duration, u32, Seen)>;

/// A recording [`UserSinks`], with the simulated time of each sighting. It
/// can be told to panic as one user's first iteration ends, or as one user's
/// first iteration sink drops, or to take a time to start some users.
#[derive(Clone)]
struct Log {
    sim: Sim,
    seen: Arc<Mutex<Sightings>>,
    /// Each step report, as the user number and the step's number.
    reports: Arc<Mutex<Vec<(u32, StepId)>>>,
    panic_on: Option<u32>,
    drop_panic_on: Option<u32>,
    /// Whether the sink's drop has panicked, which it does once.
    drop_panicked: Arc<AtomicBool>,
    /// Users whose starts each take this long on the clock, after their
    /// `Start` sightings.
    slow_starts: Option<(RangeInclusive<u32>, Duration)>,
}

impl Log {
    fn new(sim: &Sim) -> Log {
        Log {
            sim: sim.clone(),
            seen: Arc::default(),
            reports: Arc::default(),
            panic_on: None,
            drop_panic_on: None,
            drop_panicked: Arc::default(),
            slow_starts: None,
        }
    }

    fn push(&self, id: u32, seen: Seen) {
        let at = self.sim.elapsed();
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((at, id, seen));
    }

    fn seen(&self) -> Sightings {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// One user's step sink: it logs the step of each report.
struct Steps {
    id: u32,
    log: Log,
}

impl StepSink for Steps {
    fn report(&mut self, report: StepReport) {
        self.log
            .reports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((self.id, report.step));
    }
}

/// One user's iteration sink: it logs each ending, and the user's end as it
/// drops.
struct Ends {
    id: u32,
    log: Log,
}

impl IterationSink for Ends {
    fn ended(&mut self, vu: Vu, end: IterationEnd) {
        assert_eq!(vu.id.get(), self.id);
        if self.log.panic_on == Some(self.id) && vu.iteration == 0 {
            panic!("user {} panics as its first iteration ends", self.id);
        }
        let seen = match end {
            IterationEnd::Completed => Seen::Iteration(vu.iteration),
            IterationEnd::Failed { .. } => Seen::Failed(vu.iteration),
        };
        self.log.push(self.id, seen);
    }
}

impl Drop for Ends {
    fn drop(&mut self) {
        self.log.push(self.id, Seen::End);
        // Not while unwinding, where a second panic would abort.
        if self.log.drop_panic_on == Some(self.id)
            && !thread::panicking()
            && !self.log.drop_panicked.swap(true, Ordering::SeqCst)
        {
            panic!("user {}'s sink panics as it drops", self.id);
        }
    }
}

impl UserSinks for Log {
    type Steps = Steps;
    type Ends = Ends;

    fn sinks(&self, id: NonZeroU32) -> (Steps, Ends) {
        self.push(id.get(), Seen::Start);
        if let Some((slow, by)) = &self.slow_starts
            && slow.contains(&id.get())
        {
            self.sim.advance(*by);
        }
        let id = id.get();
        let steps = Steps {
            id,
            log: self.clone(),
        };
        let log = self.clone();
        (steps, Ends { id, log })
    }
}

/// Checks that no two live users share a number, and that every number is
/// in the block of `size` numbers from `first`, so holders never pass it.
fn check_numbers(seen: &Sightings, first: u32, size: u32) {
    let mut live = BTreeSet::new();
    for &(at, id, what) in seen {
        match what {
            Seen::Start => {
                assert!(
                    (first..first + size).contains(&id),
                    "user {id} at {at:?} is outside the block"
                );
                assert!(live.insert(id), "two live users hold {id} at {at:?}");
            }
            Seen::End => assert!(live.remove(&id), "user {id} ended twice at {at:?}"),
            Seen::Iteration(_) | Seen::Failed(_) => {
                assert!(live.contains(&id), "user {id} isn't live at {at:?}");
            }
        }
    }
}

/// What a run left: how it ended, when `run` returned, and the sightings it
/// had by then.
struct Ran {
    end: ClosedEnd,
    at: Duration,
    seen: Sightings,
}

/// Drives `run` on `sim`, and gives its output with the time and the sightings
/// as it returned. [`Sim::run`] runs the tasks on after that, so this checks
/// that they left the clock and the log as they were: no user ran after `run`
/// returned.
fn run_to_return(sim: &Sim, log: &Log, run: impl Future<Output = ClosedEnd>) -> Ran {
    let ran = sim.run(async {
        let end = run.await;
        Ran {
            end,
            at: sim.elapsed(),
            seen: log.seen(),
        }
    });
    assert_eq!(sim.elapsed(), ran.at, "users ran after the run returned");
    assert_eq!(log.seen(), ran.seen, "users ran after the run returned");
    ran
}

/// Runs scenario `index` of `scenarios` on `sim`, with users logged into
/// `log`, then checks the numbers against the block of `first` and `size`
/// and that no task panicked but the ones `log` was told to make.
fn run_with(sim: &Sim, log: Log, scenarios: Vec<Scenario>, index: usize, block: (u32, u32)) -> Ran {
    let load = ClosedLoad::new(team(scenarios, index, sim)).unwrap();
    let panics = usize::from(log.panic_on.is_some()) + usize::from(log.drop_panic_on.is_some());
    let ran = run_to_return(sim, &log, load.run(sim, Arc::new(log.clone())));
    check_numbers(&ran.seen, block.0, block.1);
    assert_eq!(sim.panics(), panics);
    ran
}

/// Runs the only scenario, of `load` and `steps`, on `sim`.
fn run_on(sim: &Sim, load: ClosedVusLoad, steps: Vec<Step>) -> Ran {
    let size = LoadModel::ClosedVus(load.clone()).peak_users();
    let log = Log::new(sim);
    run_with(sim, log, vec![closed("s0", load, steps)], 0, (1, size))
}

/// The same, on a new plain runtime.
fn run_one(load: ClosedVusLoad, steps: Vec<Step>) -> Ran {
    run_on(&Sim::new(), load, steps)
}

/// Every user start, as the time and the number.
fn starts(seen: &Sightings) -> Vec<(Duration, u32)> {
    seen.iter()
        .filter(|(_, _, what)| *what == Seen::Start)
        .map(|&(at, id, _)| (at, id))
        .collect()
}

/// What was seen of number `id`, in order.
fn of(seen: &Sightings, id: u32) -> Vec<(Duration, Seen)> {
    seen.iter()
        .filter(|(_, number, _)| *number == id)
        .map(|&(at, _, what)| (at, what))
        .collect()
}

/// A user's life: its start at `start`, an iteration ending at each of
/// `ends`, and its end with the last.
fn life(start: Duration, ends: &[Duration]) -> Vec<(Duration, Seen)> {
    let mut seen = vec![(start, Seen::Start)];
    for (count, &end) in (0..).zip(ends) {
        seen.push((end, Seen::Iteration(count)));
    }
    seen.push((*ends.last().unwrap(), Seen::End));
    seen
}

/// The numbers held at `at`: started by then and not yet ended.
fn held_at(seen: &Sightings, at: Duration) -> BTreeSet<u32> {
    let mut held = BTreeSet::new();
    for &(_, id, what) in seen.iter().filter(|(when, ..)| *when <= at) {
        match what {
            Seen::Start => {
                held.insert(id);
            }
            Seen::End => {
                held.remove(&id);
            }
            Seen::Iteration(_) | Seen::Failed(_) => {}
        }
    }
    held
}

#[test]
fn fixed_iterations_run_each_user_n_times() {
    let ran = run_one(counted(3, 2), vec![wait(secs(1))]);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(ran.at, secs(2));
    assert_eq!(
        starts(&ran.seen),
        [
            (Duration::ZERO, 1),
            (Duration::ZERO, 2),
            (Duration::ZERO, 3)
        ]
    );
    for id in 1..=3 {
        assert_eq!(
            of(&ran.seen, id),
            life(Duration::ZERO, &[secs(1), secs(2)]),
            "user {id}"
        );
    }
}

#[test]
fn fixed_duration_lets_the_last_iteration_finish() {
    let ran = run_one(timed(2, secs(10)), vec![wait(secs(3))]);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(ran.at, secs(12));
    assert_eq!(
        starts(&ran.seen),
        [(Duration::ZERO, 1), (Duration::ZERO, 2)]
    );
    for id in 1..=2 {
        assert_eq!(
            of(&ran.seen, id),
            life(Duration::ZERO, &[secs(3), secs(6), secs(9), secs(12)]),
            "user {id}"
        );
    }
}

#[test]
fn an_iteration_ending_at_the_end_is_the_last() {
    let ran = run_one(timed(2, secs(10)), vec![wait(secs(5))]);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(ran.at, secs(10));
    for id in 1..=2 {
        assert_eq!(
            of(&ran.seen, id),
            life(Duration::ZERO, &[secs(5), secs(10)]),
            "user {id}"
        );
    }
}

#[test]
fn a_ramp_follows_its_stages() {
    // No iteration of users 1 to 10 ends on a level change: `26 - 2k`
    // seconds is never a multiple of 650 ms.
    let stages = [(10, secs(10)), (10, secs(5)), (0, secs(10))];
    let ran = run_one(ramp(0, &stages), vec![wait(ms(650))]);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    let expected: Vec<_> = (1..=10).map(|k| (secs(u64::from(k)), k)).collect();
    assert_eq!(starts(&ran.seen), expected);
    let mut last = Duration::ZERO;
    for k in 1..=10_u64 {
        // User `k` starts at `k` s and is told to stop at `26 - k` s, user
        // 1 by the ramp's end at 25 s. Its last iteration is the first to
        // end after that.
        let start = 1_000 * k;
        let stop = 1_000 * (26 - k);
        let count = (stop - start) / 650 + 1;
        let ends: Vec<_> = (1..=count).map(|i| ms(start + 650 * i)).collect();
        assert_eq!(
            of(&ran.seen, u32::try_from(k).unwrap()),
            life(ms(start), &ends),
            "user {k}"
        );
        last = last.max(*ends.last().unwrap());
    }
    assert_eq!(last, ms(25_050));
    assert_eq!(ran.at, last);
}

#[test]
fn a_zero_length_stage_jumps_at_once() {
    let stages = [(1, secs(2)), (3, Duration::ZERO), (3, secs(5))];
    let ran = run_one(ramp(1, &stages), vec![wait(ms(700))]);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(
        starts(&ran.seen),
        [(Duration::ZERO, 1), (secs(2), 2), (secs(2), 3)]
    );
    // The ramp ends at 7 s: user 1's tenth iteration ends right then, and
    // users 2 and 3 finish their eighth at 7.6 s.
    let first: Vec<_> = (1..=10).map(|i| ms(700 * i)).collect();
    assert_eq!(of(&ran.seen, 1), life(Duration::ZERO, &first));
    assert_eq!(ran.at, ms(7_600));
}

#[test]
fn a_level_held_for_no_time_starts_no_user() {
    let stages = [
        (1, secs(2)),
        (3, Duration::ZERO),
        (1, Duration::ZERO),
        (1, secs(3)),
    ];
    let ran = run_one(ramp(1, &stages), vec![wait(ms(700))]);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(starts(&ran.seen), [(Duration::ZERO, 1)]);
    assert_eq!(ran.at, ms(5_600));
}

#[test]
fn start_users_begin_at_time_zero() {
    let ran = run_one(ramp(3, &[(3, secs(5))]), vec![wait(secs(2))]);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(
        starts(&ran.seen),
        [
            (Duration::ZERO, 1),
            (Duration::ZERO, 2),
            (Duration::ZERO, 3)
        ]
    );
    for id in 1..=3 {
        assert_eq!(
            of(&ran.seen, id),
            life(Duration::ZERO, &[secs(2), secs(4), secs(6)]),
            "user {id}"
        );
    }
}

#[test]
fn the_end_starts_no_user_at_or_after_it() {
    let ran = run_one(ramp(0, &[(10, secs(10))]), vec![wait(ms(700))]);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    let expected: Vec<_> = (1..=9).map(|k| (secs(u64::from(k)), k)).collect();
    assert_eq!(starts(&ran.seen), expected);
    assert!(of(&ran.seen, 10).is_empty());
}

#[test]
fn a_rise_while_users_stop_waits_for_their_places() {
    let stages = [
        (5, secs(2)),
        (2, Duration::ZERO),
        (2, secs(1)),
        (5, Duration::ZERO),
        (5, secs(10)),
    ];
    let ran = run_one(ramp(5, &stages), vec![wait(secs(4))]);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    let zero = Duration::ZERO;
    assert_eq!(
        starts(&ran.seen),
        [
            (zero, 1),
            (zero, 2),
            (zero, 3),
            (zero, 4),
            (zero, 5),
            (secs(4), 3),
            (secs(4), 4),
            (secs(4), 5),
        ]
    );
    // Users 3, 4 and 5 are told to stop at 2 s and end at 4 s. Their places
    // start new users then, which run to the ramp's end at 13 s.
    let again = [secs(8), secs(12), secs(16)];
    for id in 3..=5 {
        let mut expected = life(zero, &[secs(4)]);
        expected.extend(life(secs(4), &again));
        assert_eq!(of(&ran.seen, id), expected, "user {id}");
    }
    for id in 1..=2 {
        let ends = [secs(4), secs(8), secs(12), secs(16)];
        assert_eq!(of(&ran.seen, id), life(zero, &ends), "user {id}");
    }
    assert_eq!(ran.at, secs(16));
}

#[test]
fn a_free_place_starts_while_a_higher_user_stops() {
    // At 1 s the level falls to 1, so users 3 and 2 are told to stop. User
    // 2 ends at 1.5 s, and as the level rises to 2 at 2 s its place starts
    // a new user, though user 3 still holds its place until 3 s: a stopping
    // user past the level doesn't hold back a free place within it.
    let stages = [
        (3, secs(1)),
        (1, Duration::ZERO),
        (1, secs(1)),
        (2, Duration::ZERO),
        (2, secs(10)),
    ];
    let steps = by_user(2, vec![wait(ms(1_500))], vec![wait(secs(3))]);
    let ran = run_one(ramp(3, &stages), steps);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    let zero = Duration::ZERO;
    assert_eq!(
        starts(&ran.seen),
        [(zero, 1), (zero, 2), (zero, 3), (secs(2), 2)]
    );
    assert_eq!(of(&ran.seen, 3), life(zero, &[secs(3)]));
    // The new user 2 runs to the ramp's end at 12 s.
    let mut expected = life(zero, &[ms(1_500)]);
    let again: Vec<_> = (1..=7).map(|i| ms(2_000 + 1_500 * i)).collect();
    expected.extend(life(secs(2), &again));
    assert_eq!(of(&ran.seen, 2), expected);
    assert_eq!(ran.at, ms(12_500));
}

#[test]
fn numbers_dont_follow_the_order_users_end_in() {
    let stages = [
        (5, ms(500)),
        (2, Duration::ZERO),
        (2, ms(100)),
        (5, Duration::ZERO),
        (5, ms(1_900)),
        (3, Duration::ZERO),
        (3, secs(10)),
    ];
    // In run A user 4 ends first among the stopping users, and in run B
    // user 3 does.
    for first in [4, 3] {
        let steps = by_user(first, vec![wait(secs(1))], vec![wait(secs(3))]);
        let ran = run_one(ramp(5, &stages), steps);
        assert_eq!(
            ran.end,
            ClosedEnd {
                unfinished: 0,
                failed_setups: 0,
                failed_teardowns: 0
            }
        );
        assert_eq!(
            held_at(&ran.seen, secs(5)),
            BTreeSet::from([1, 2, 3]),
            "user {first} ending first"
        );
    }
}

#[test]
fn an_end_and_a_level_change_in_one_wake() {
    // User 3 is told to stop at 1 s, and its loop ends at 2 s, as the level
    // changes. On the plain runtime the scheduler's own sleep wakes it at
    // 2 s first, and user 3's end wakes it again. On the lagging one its
    // sleeps wake 500 ms late, and user 3's iteration is a 1.5 s `wait`
    // that wakes at 2 s, so user 3's end wakes the scheduler at 2 s and it
    // sees both in one wake. Users 1 and 2 take another time, so none of
    // their iterations ends as the level changes.
    struct Order {
        lag: Duration,
        own: Duration,
        others: Duration,
        /// When user 2's iterations end.
        second: [Duration; 2],
    }
    let orders = [
        Order {
            lag: Duration::ZERO,
            own: secs(2),
            others: ms(1_500),
            second: [ms(1_500), secs(3)],
        },
        Order {
            lag: ms(500),
            own: ms(1_500),
            others: ms(1_200),
            second: [ms(1_700), ms(3_400)],
        },
    ];
    let start = [(3, secs(1)), (2, Duration::ZERO), (2, secs(1))];
    let zero = Duration::ZERO;
    for order in orders {
        let steps = by_user(3, vec![wait(order.own)], vec![wait(order.others)]);

        let mut falling = start.to_vec();
        falling.extend([(1, Duration::ZERO), (1, secs(5))]);
        let ran = run_on(&Sim::lagging(order.lag), ramp(3, &falling), steps.clone());
        assert_eq!(
            ran.end,
            ClosedEnd {
                unfinished: 0,
                failed_setups: 0,
                failed_teardowns: 0
            }
        );
        assert_eq!(starts(&ran.seen), [(zero, 1), (zero, 2), (zero, 3)]);
        assert_eq!(of(&ran.seen, 3), life(zero, &[secs(2)]));
        // User 2 is told to stop at 2 s, and finishes the iteration it is in.
        assert_eq!(of(&ran.seen, 2), life(zero, &order.second));

        let mut rising = start.to_vec();
        rising.extend([(3, Duration::ZERO), (3, secs(5))]);
        let ran = run_on(&Sim::lagging(order.lag), ramp(3, &rising), steps);
        assert_eq!(
            ran.end,
            ClosedEnd {
                unfinished: 0,
                failed_setups: 0,
                failed_teardowns: 0
            }
        );
        assert_eq!(
            starts(&ran.seen),
            [(zero, 1), (zero, 2), (zero, 3), (secs(2), 3)]
        );
        // The new user 3 runs to the ramp's end at 7 s.
        let mut expected = life(zero, &[secs(2)]);
        expected.extend(life(secs(2), &[secs(4), secs(6), secs(8)]));
        assert_eq!(of(&ran.seen, 3), expected);
    }
}

#[test]
fn a_ramp_through_zero_starts_from_the_first_number() {
    let stages = [
        (2, secs(1)),
        (0, Duration::ZERO),
        (0, secs(1)),
        (2, Duration::ZERO),
        (2, secs(5)),
    ];
    let ran = run_one(ramp(2, &stages), vec![wait(ms(300))]);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    let zero = Duration::ZERO;
    assert_eq!(
        starts(&ran.seen),
        [(zero, 1), (zero, 2), (secs(2), 1), (secs(2), 2)]
    );
    let first = [ms(300), ms(600), ms(900), ms(1_200)];
    let again: Vec<_> = (1..=17).map(|i| ms(2_000 + 300 * i)).collect();
    for id in 1..=2 {
        let mut expected = life(zero, &first);
        expected.extend(life(secs(2), &again));
        assert_eq!(of(&ran.seen, id), expected, "user {id}");
    }
}

/// An executor whose session counts the requests sent on it. It answers
/// every request at once with a `200` that has an `X-Token`, and records
/// each request's URL with the count its session had then.
#[derive(Default)]
struct Sessions(Mutex<Vec<(String, u32)>>);

impl HttpExecutor for Sessions {
    type Session = u32;

    fn new_session(&self) -> u32 {
        0
    }

    async fn send(&self, session: &mut u32, request: &HttpRequest, _deadline: Instant) -> HttpHop {
        let url = match &request.url {
            RequestUrl::Absolute(url) => url.clone(),
            RequestUrl::Joined { path, .. } => path.clone(),
        };
        self.0.lock().unwrap().push((url, *session));
        *session += 1;
        let Reply::Hop(hop) = answer(200, &[("X-Token", "t")], "") else {
            panic!("an answer is a hop");
        };
        hop
    }

    fn follow(
        &self,
        _request: &HttpRequest,
        _response: &HttpResponse,
    ) -> Result<Option<HttpRequest>, Failure> {
        Ok(None)
    }
}

#[test]
fn a_user_that_takes_a_left_number_starts_afresh() {
    // The level falls to 0 at 1 s and rises to 2 at 2 s, so numbers 1 and 2
    // are each handed out twice. A user's `vu_setup` logs in only if it has
    // no token yet, and its login is its session's first request.
    let stages = [
        (2, secs(1)),
        (0, Duration::ZERO),
        (0, secs(1)),
        (2, Duration::ZERO),
        (2, secs(1)),
    ];
    let mut found = closed("s0", ramp(2, &stages), vec![get("/a"), wait(ms(300))]);
    found.vu_setup = vec![Step::If(IfStep {
        when: Condition::Compare {
            var: VarRef::Vu("token".to_owned()),
            op: Comparison::Exists(true),
        },
        then: vec![get("/carried")],
        otherwise: vec![takes(get("/login"), "token", "X-Token")],
    })];
    let sim = Sim::new();
    let sessions = Arc::new(Sessions::default());
    let team = Team {
        runner: Arc::new(ScenarioRunner::new(plan(None, vec![found]), 0).unwrap()),
        executor: Arc::clone(&sessions),
        timer: Arc::new(sim.clone()),
        env: Arc::default(),
        global: Arc::default(),
        scenario: Arc::default(),
    };
    let log = Log::new(&sim);
    let load = ClosedLoad::new(team).unwrap();
    let ran = run_to_return(&sim, &log, load.run(&sim, Arc::new(log.clone())));
    check_numbers(&ran.seen, 1, 2);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    let zero = Duration::ZERO;
    assert_eq!(
        starts(&ran.seen),
        [(zero, 1), (zero, 2), (secs(2), 1), (secs(2), 2)]
    );
    // All four users logged in, each as its session's first request, and
    // none found a token left by the user before it.
    let sent = sessions.0.lock().unwrap().clone();
    let logins: Vec<_> = sent
        .iter()
        .filter(|(url, _)| url.ends_with("/login"))
        .collect();
    assert_eq!(logins.len(), 4, "{sent:?}");
    assert!(logins.iter().all(|(_, count)| *count == 0), "{sent:?}");
    assert!(
        sent.iter().all(|(url, _)| !url.ends_with("/carried")),
        "{sent:?}"
    );
}

#[test]
fn a_later_scenarios_ramp_uses_its_own_block() {
    let stages = [(2, secs(1)), (1, Duration::ZERO), (1, secs(5))];
    let scenarios = vec![
        closed("s0", counted(2, 1), vec![wait(ms(300))]),
        closed("s1", ramp(2, &stages), vec![wait(ms(300))]),
    ];
    let sim = Sim::new();
    let ran = run_with(&sim, Log::new(&sim), scenarios, 1, (3, 2));
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    let zero = Duration::ZERO;
    assert_eq!(starts(&ran.seen), [(zero, 3), (zero, 4)]);
    // User 4, in place 2, is told to stop at 1 s. User 3 runs to the end
    // at 6 s, where its twentieth iteration ends.
    let first = [ms(300), ms(600), ms(900), ms(1_200)];
    assert_eq!(of(&ran.seen, 4), life(zero, &first));
    let ends: Vec<_> = (1..=20).map(|i| ms(300 * i)).collect();
    assert_eq!(of(&ran.seen, 3), life(zero, &ends));
}

#[test]
fn a_load_that_isnt_closed_is_refused() {
    let schedule = RateSchedule::Fixed {
        rate: "1/s".parse().unwrap(),
        duration: secs(1),
    };
    let loads = [
        LoadModel::IterationRate {
            schedule: schedule.clone(),
            max_vus: n(2),
            queue: QueuePolicy::default(),
        },
        LoadModel::RequestRate {
            schedule,
            vus: n(2),
        },
    ];
    let sim = Sim::new();
    for load in loads {
        let found = Scenario {
            load,
            ..scenario(vec![wait(secs(1))])
        };
        let refused = ClosedLoad::new(team(vec![found], 0, &sim)).err();
        assert_eq!(refused, Some(RunnerError::NotClosed));
    }
    assert_eq!(
        RunnerError::NotClosed.to_string(),
        "the scenario's load isn't closed_vus"
    );
}

#[test]
fn a_request_rate_is_refused_at_either_level() {
    let sim = Sim::new();
    let rate = || Some("1/s".parse().unwrap());
    let load = counted(1, 3);
    let mut file = draft(None, vec![closed("s0", load.clone(), vec![get("/a")])]);
    file.max_request_rate = rate();
    let mut own = draft(None, vec![closed("s0", load, vec![get("/a")])]);
    own.scenarios[0].max_request_rate = rate();
    for found in [file, own] {
        let plan = Arc::new(WorkloadPlan::new(found).unwrap());
        let refused = ClosedLoad::new(team_in(plan, 0, &sim)).err();
        assert_eq!(refused, Some(RunnerError::RequestRate));
    }
    assert_eq!(
        RunnerError::RequestRate.to_string(),
        "a max_request_rate applies to the scenario, and no budget can keep to it yet"
    );
}

#[test]
fn a_panicking_user_is_not_replaced() {
    let sim = Sim::new();
    let log = Log {
        panic_on: Some(2),
        ..Log::new(&sim)
    };
    let load = ramp(2, &[(2, secs(5))]);
    let ran = run_with(
        &sim,
        log,
        vec![closed("s0", load, vec![wait(secs(1))])],
        0,
        (1, 2),
    );
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 1,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(ran.at, secs(5));
    let zero = Duration::ZERO;
    assert_eq!(starts(&ran.seen), [(zero, 1), (zero, 2)]);
    assert_eq!(
        of(&ran.seen, 2),
        [(zero, Seen::Start), (secs(1), Seen::End)]
    );
    let ends: Vec<_> = (1..=5).map(secs).collect();
    assert_eq!(of(&ran.seen, 1), life(zero, &ends));
}

#[test]
fn a_user_that_panics_as_it_drops_is_not_replaced() {
    // The level falls to 0 at 1 s, so user 1 is told to stop, and its sink
    // panics as it drops at 2 s. The level rises to 1 again at 3 s, where
    // user 1 still holds the only place. The run returns at 2 s, when that
    // place, the only one, is retired.
    let stages = [
        (1, secs(1)),
        (0, Duration::ZERO),
        (0, secs(2)),
        (1, Duration::ZERO),
        (1, secs(5)),
    ];
    let sim = Sim::new();
    let log = Log {
        drop_panic_on: Some(1),
        ..Log::new(&sim)
    };
    let scenarios = vec![closed("s0", ramp(1, &stages), vec![wait(secs(2))])];
    let ran = run_with(&sim, log, scenarios, 0, (1, 1));
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 1,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(starts(&ran.seen), [(Duration::ZERO, 1)]);
    assert_eq!(of(&ran.seen, 1), life(Duration::ZERO, &[secs(2)]));
    assert_eq!(ran.at, secs(2));
}

#[test]
fn a_fixed_user_that_panics_as_it_drops_counts_as_unfinished() {
    let sim = Sim::new();
    let log = Log {
        drop_panic_on: Some(2),
        ..Log::new(&sim)
    };
    let scenarios = vec![closed("s0", counted(3, 2), vec![wait(secs(1))])];
    let ran = run_with(&sim, log, scenarios, 0, (1, 3));
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 1,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(ran.at, secs(2));
    for id in 1..=3 {
        assert_eq!(
            of(&ran.seen, id),
            life(Duration::ZERO, &[secs(1), secs(2)]),
            "user {id}"
        );
    }
}

#[test]
fn a_dropped_user_counts_as_unfinished() {
    let sim = Sim::new();
    let log = Log::new(&sim);
    let scenarios = vec![closed("s0", counted(3, 1), vec![wait(secs(1))])];
    let load = ClosedLoad::new(team(scenarios, 0, &sim)).unwrap();
    let run = load.run(&Dropping, Arc::new(log.clone()));
    let Ran { end, at, seen } = run_to_return(&sim, &log, run);
    assert_eq!(
        end,
        ClosedEnd {
            unfinished: 3,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(at, Duration::ZERO);
    check_numbers(&seen, 1, 3);
    assert!(
        seen.iter()
            .all(|(_, _, what)| matches!(what, Seen::Start | Seen::End)),
        "{seen:?}"
    );
}

#[test]
fn users_that_end_after_the_scheduler_is_dropped() {
    let sim = Sim::new();
    let log = Log::new(&sim);
    let scenarios = vec![closed("s0", timed(2, secs(60)), vec![wait(secs(3))])];
    let load = ClosedLoad::new(team(scenarios, 0, &sim)).unwrap();
    let end = sim.run_until(load.run(&sim, Arc::new(log.clone())), secs(5));
    assert_eq!(end, None);
    assert_eq!(sim.panics(), 0);
    assert_eq!(sim.elapsed(), secs(6));
    let seen = log.seen();
    check_numbers(&seen, 1, 2);
    assert_eq!(starts(&seen), [(Duration::ZERO, 1), (Duration::ZERO, 2)]);
    for id in 1..=2 {
        assert_eq!(
            of(&seen, id),
            life(Duration::ZERO, &[secs(3), secs(6)]),
            "user {id}"
        );
    }
}

#[test]
fn a_late_wake_catches_up_in_one_step() {
    let sim = Sim::lagging(ms(500));
    let log = Log::new(&sim);
    let load = ramp(0, &[(10_000, secs(1)), (10_000, secs(10))]);
    let scenarios = vec![closed("s0", load, vec![wait(secs(60))])];
    let load = ClosedLoad::new(team(scenarios, 0, &sim)).unwrap();
    let end = sim.run_until(load.run(&sim, Arc::new(log.clone())), secs(2));
    assert_eq!(end, None);
    let seen = log.seen();
    check_numbers(&seen, 1, 10_000);
    let started = starts(&seen);
    assert_eq!(started.len(), 10_000);
    assert!(started.iter().all(|&(at, _)| at <= secs(2)));
    assert!(sim.main_sleeps() <= 4, "{} sleeps", sim.main_sleeps());
}

/// Runs the only scenario, of `load` and `steps`, where starting user 1 takes
/// `by` on the clock.
fn run_slow_start(by: Duration, load: ClosedVusLoad, steps: Vec<Step>) -> Ran {
    let size = LoadModel::ClosedVus(load.clone()).peak_users();
    let sim = Sim::new();
    let log = Log {
        slow_starts: Some((1..=1, by)),
        ..Log::new(&sim)
    };
    run_with(&sim, log, vec![closed("s0", load, steps)], 0, (1, size))
}

#[test]
fn a_batch_stops_when_the_level_falls_partway() {
    // The level jumps to 3 at 1 s, holds for 1 ms and falls to 0 for 2 s.
    // Starting user 1 takes 5 ms, past the fall.
    let stages = [
        (0, secs(1)),
        (3, Duration::ZERO),
        (3, ms(1)),
        (0, Duration::ZERO),
        (0, secs(2)),
    ];
    let ran = run_slow_start(ms(5), ramp(0, &stages), vec![wait(ms(100))]);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(starts(&ran.seen), [(secs(1), 1)]);
    // User 1 is told to stop before its task first runs, so no iteration
    // starts while the level is 0.
    assert_eq!(
        of(&ran.seen, 1),
        [(secs(1), Seen::Start), (ms(1_005), Seen::End)]
    );
    assert_eq!(ran.seen.len(), 2, "{:?}", ran.seen);
    assert_eq!(ran.at, ms(3_001));
}

#[test]
fn a_batch_cut_by_a_rise_starts_the_new_level_at_once() {
    // 2 users, then 4 from 1 ms on. Starting user 1 takes 5 ms.
    let stages = [(2, ms(1)), (4, Duration::ZERO), (4, ms(10))];
    let ran = run_slow_start(ms(5), ramp(2, &stages), vec![wait(ms(10))]);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(
        starts(&ran.seen),
        [(Duration::ZERO, 1), (ms(5), 2), (ms(5), 3), (ms(5), 4)]
    );
    // The ramp ends at 11 ms, so each user runs one iteration.
    assert_eq!(of(&ran.seen, 1), life(Duration::ZERO, &[ms(15)]));
    for id in 2..=4 {
        assert_eq!(of(&ran.seen, id), life(ms(5), &[ms(15)]), "user {id}");
    }
    assert_eq!(ran.at, ms(15));
}

#[test]
fn a_batch_stops_as_the_clock_reaches_the_next_level_change() {
    // The level falls from 3 to 1 at 5 ms, and starting user 1 takes exactly
    // 5 ms.
    let stages = [(3, ms(5)), (1, Duration::ZERO), (1, ms(10))];
    let ran = run_slow_start(ms(5), ramp(3, &stages), vec![wait(ms(4))]);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(starts(&ran.seen), [(Duration::ZERO, 1)]);
    // User 1 is within the new level, and runs to the ramp's end at 15 ms.
    assert_eq!(
        of(&ran.seen, 1),
        life(Duration::ZERO, &[ms(9), ms(13), ms(17)])
    );
    assert_eq!(ran.at, ms(17));
}

#[test]
fn a_batch_takes_each_level_change_it_crosses_as_it_starts_users() {
    // The level rises by one user each ms up to 5, then holds. Each start
    // takes 2 ms, so the changes come faster than the users start.
    let load = ramp(0, &[(5, ms(5)), (5, ms(20))]);
    let sim = Sim::new();
    let log = Log {
        slow_starts: Some((1..=5, ms(2))),
        ..Log::new(&sim)
    };
    let scenarios = vec![closed("s0", load, vec![wait(ms(40))])];
    let ran = run_with(&sim, log, scenarios, 0, (1, 5));
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    // One batch, from the wake at 1 ms: at 3 ms the level is 3, and at 5 ms
    // and later it is 5.
    let expected = [(ms(1), 1), (ms(3), 2), (ms(5), 3), (ms(7), 4), (ms(9), 5)];
    assert_eq!(starts(&ran.seen), expected);
    // The run slept only before the batch, until 1 ms, and after it, until
    // the end at 25 ms: not once between two starts. This is the check that
    // pins the level change inside the batch: the start times are the same
    // when a batch stops at each change and a wake takes the new level.
    assert_eq!(sim.main_sleeps(), 2);
    // The users' tasks first run once the batch is done, at 11 ms.
    for (start, id) in expected {
        assert_eq!(of(&ran.seen, id), life(start, &[ms(51)]), "user {id}");
    }
    assert_eq!(ran.at, ms(51));
}

/// The simulated clock, counting its readings.
struct Reads {
    sim: Sim,
    count: AtomicUsize,
}

impl Reads {
    fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }
}

impl Timer for Reads {
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send {
        self.sim.sleep(duration)
    }

    fn sleep_until(&self, deadline: Instant) -> impl Future<Output = ()> + Send {
        self.sim.sleep_until(deadline)
    }

    fn now(&self) -> Instant {
        self.count.fetch_add(1, Ordering::SeqCst);
        self.sim.now()
    }
}

#[test]
fn a_batch_of_more_than_1024_starts_yields_between_parts() {
    // 2,049 users are due at time zero, so the first wake starts them all in
    // one batch.
    let sim = Sim::new();
    let log = Log::new(&sim);
    let reads = Arc::new(Reads {
        sim: sim.clone(),
        count: AtomicUsize::new(0),
    });
    let scenarios = vec![closed("s0", counted(2_049, 1), vec![wait(ms(1))])];
    let team = Team {
        runner: Arc::new(ScenarioRunner::new(plan(None, scenarios), 0).unwrap()),
        executor: Arc::new(Fake::new(vec![])),
        timer: Arc::clone(&reads),
        env: Arc::default(),
        global: Arc::default(),
        scenario: Arc::default(),
    };
    let load = ClosedLoad::new(team).unwrap();
    let mut run = pin!(load.run(&sim, Arc::new(log.clone())));
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut context = Context::from_waker(&waker);
    // Each poll: the users started by its end, the clock readings it took
    // and the wakes so far. The clock moves on 1 ms between polls, as other
    // tasks would take it.
    let mut parts = Vec::new();
    for part in 0..3 {
        if part > 0 {
            sim.advance(ms(1));
        }
        let before = reads.count();
        assert!(run.as_mut().poll(&mut context).is_pending());
        let started = starts(&log.seen()).len();
        parts.push((
            started,
            reads.count() - before,
            wakes.0.load(Ordering::SeqCst),
        ));
    }
    // The first poll reads time zero and the wake's time. Each start reads
    // the clock before it, and the last reading finds no place to fill. A
    // part that ends after 1,024 starts asks to be polled again. The last
    // waits for its users.
    assert_eq!(
        parts,
        [(1_024, 2 + 1_024, 1), (2_048, 1_024, 2), (2_049, 2, 2)]
    );
    let expected: Vec<_> = (1..=2_049)
        .map(|id| (ms(u64::from((id - 1) / 1_024)), id))
        .collect();
    assert_eq!(starts(&log.seen()), expected);

    // Every user runs its iteration once the simulation runs its tasks, at
    // 2 ms.
    let ran = run_to_return(&sim, &log, run.as_mut());
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    check_numbers(&ran.seen, 1, 2_049);
    for (start, id) in expected {
        assert_eq!(of(&ran.seen, id), life(start, &[ms(3)]), "user {id}");
    }
    assert_eq!(ran.at, ms(3));
    assert_eq!(sim.panics(), 0);
}

#[test]
fn a_late_clock_reading_after_a_yield_takes_the_new_level() {
    // 2,049 users from time zero, falling to 1,000 at 1 ms, until 1,001 ms.
    let stages = [(2_049, ms(1)), (1_000, Duration::ZERO), (1_000, secs(1))];
    let sim = Sim::new();
    let log = Log::new(&sim);
    let scenarios = vec![closed("s0", ramp(2_049, &stages), vec![wait(ms(100))])];
    let load = ClosedLoad::new(team(scenarios, 0, &sim)).unwrap();
    let mut run = pin!(load.run(&sim, Arc::new(log.clone())));
    let mut context = Context::from_waker(Waker::noop());
    assert!(run.as_mut().poll(&mut context).is_pending());
    let first: Vec<_> = (1..=1_024).map(|id| (Duration::ZERO, id)).collect();
    assert_eq!(starts(&log.seen()), first);
    // Other tasks take the clock past the fall before the batch goes on. Its
    // first reading after the yield takes the level of 1,000: it stops the
    // places above it and starts no user.
    sim.advance(ms(2));
    assert!(run.as_mut().poll(&mut context).is_pending());
    assert_eq!(starts(&log.seen()), first);

    let ran = run_to_return(&sim, &log, run.as_mut());
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    check_numbers(&ran.seen, 1, 2_049);
    assert_eq!(starts(&ran.seen), first);
    // The stopped users run nothing. The others first run at 2 ms, and run
    // iterations of 100 ms until the end.
    let iterations: Vec<_> = (1..=10).map(|k| ms(2 + 100 * k)).collect();
    for id in 1..=1_000 {
        assert_eq!(
            of(&ran.seen, id),
            life(Duration::ZERO, &iterations),
            "user {id}"
        );
    }
    for id in 1_001..=1_024 {
        assert_eq!(
            of(&ran.seen, id),
            [(Duration::ZERO, Seen::Start), (ms(2), Seen::End)],
            "user {id}"
        );
    }
    assert_eq!(ran.at, ms(1_002));
    assert_eq!(sim.panics(), 0);
}

/// The simulated clock, moved on to each deadline as a wait for it is made,
/// as if the work before the wait had taken that long. So every wait the
/// scheduler makes is over at once, and its next wake, with its batch, comes
/// in the same poll.
struct Overdue {
    sim: Sim,
}

impl Timer for Overdue {
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send {
        self.sim.sleep(duration)
    }

    fn sleep_until(&self, deadline: Instant) -> impl Future<Output = ()> + Send {
        self.sim
            .advance(deadline.saturating_duration_since(self.sim.now()));
        self.sim.sleep_until(deadline)
    }

    fn now(&self) -> Instant {
        self.sim.now()
    }
}

#[test]
fn a_poll_that_chains_batches_yields_after_1024_starts_in_all() {
    // 600 users, then 1,200 from 1 ms and 1,800 from 2 ms, until 3 ms. Each
    // batch starts 600, but the waits between them are over at once, so one
    // poll runs batch after batch.
    let stages = [
        (600, ms(1)),
        (1_200, Duration::ZERO),
        (1_200, ms(1)),
        (1_800, Duration::ZERO),
        (1_800, ms(1)),
    ];
    let sim = Sim::new();
    let log = Log::new(&sim);
    let scenarios = vec![closed("s0", ramp(600, &stages), vec![wait(ms(1))])];
    let team = Team {
        runner: Arc::new(ScenarioRunner::new(plan(None, scenarios), 0).unwrap()),
        executor: Arc::new(Fake::new(vec![])),
        timer: Arc::new(Overdue { sim: sim.clone() }),
        env: Arc::default(),
        global: Arc::default(),
        scenario: Arc::default(),
    };
    let load = ClosedLoad::new(team).unwrap();
    let mut run = pin!(load.run(&sim, Arc::new(log.clone())));
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut context = Context::from_waker(&waker);
    let at = |id: u32| match id {
        1..=600 => Duration::ZERO,
        601..=1_200 => ms(1),
        _ => ms(2),
    };
    // The first poll starts the first batch's 600 users and 424 of the
    // second's, then yields.
    assert!(run.as_mut().poll(&mut context).is_pending());
    let first: Vec<_> = (1..=1_024).map(|id| (at(id), id)).collect();
    assert_eq!(starts(&log.seen()), first);
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
    // The second starts the second batch's other 176 and the third's 600,
    // 776 in all, and then waits for the users, past the end.
    assert!(run.as_mut().poll(&mut context).is_pending());
    let expected: Vec<_> = (1..=1_800).map(|id| (at(id), id)).collect();
    assert_eq!(starts(&log.seen()), expected);
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
    assert_eq!(sim.elapsed(), ms(3));

    // The users first run at the end, so each stops before its `vu_setup`.
    let ran = run_to_return(&sim, &log, run.as_mut());
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    check_numbers(&ran.seen, 1, 1_800);
    for (start, id) in expected {
        assert_eq!(
            of(&ran.seen, id),
            [(start, Seen::Start), (ms(3), Seen::End)],
            "user {id}"
        );
    }
    assert_eq!(ran.at, ms(3));
    assert_eq!(sim.panics(), 0);
}

/// A scenario of `load` and `steps` whose users run `vu_setup` and
/// `vu_teardown`.
pub(super) fn hooked(
    load: ClosedVusLoad,
    steps: Vec<Step>,
    vu_setup: Vec<Step>,
    vu_teardown: Vec<Step>,
) -> Scenario {
    Scenario {
        vu_setup,
        vu_teardown,
        ..closed("s0", load, steps)
    }
}

/// `found`, whose hooks have 1 s each, so that a `wait` of 5 s fails one as
/// `deadline` at 1 s. A `wait` of 1 s ends at the limit, and passes.
pub(super) fn short_hooks(mut found: Scenario) -> Scenario {
    found.limits.hook_timeout = secs(1);
    found
}

/// Runs the only scenario, `found`, on `sim`, with users logged into `log`.
fn run_hooked(sim: &Sim, log: Log, found: Scenario) -> Ran {
    let size = found.load.peak_users();
    run_with(sim, log, vec![found], 0, (1, size))
}

/// The same, on a new plain runtime with a plain log.
fn run_scenario(found: Scenario) -> Ran {
    let sim = Sim::new();
    let log = Log::new(&sim);
    run_hooked(&sim, log, found)
}

/// Holds 3 users for 10 s, falls to 1 for 5 s, and rises to 3 for 10 s.
fn fall_and_rise() -> ClosedVusLoad {
    ramp(
        3,
        &[
            (3, secs(10)),
            (1, Duration::ZERO),
            (1, secs(5)),
            (3, Duration::ZERO),
            (3, secs(10)),
        ],
    )
}

#[test]
fn each_user_runs_its_hooks_around_its_iterations() {
    let found = hooked(
        counted(2, 2),
        vec![wait(secs(1))],
        vec![wait(secs(2))],
        vec![wait(secs(3))],
    );
    let ran = run_scenario(found);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(ran.at, secs(7));
    for id in 1..=2 {
        assert_eq!(
            of(&ran.seen, id),
            [
                (Duration::ZERO, Seen::Start),
                (secs(3), Seen::Iteration(0)),
                (secs(4), Seen::Iteration(1)),
                (secs(7), Seen::End),
            ],
            "user {id}"
        );
    }
}

#[test]
fn a_failed_vu_setup_retires_the_user() {
    let found = short_hooks(hooked(
        fall_and_rise(),
        vec![wait(secs(3))],
        by_user(2, vec![wait(secs(5))], vec![]),
        vec![wait(secs(1))],
    ));
    let ran = run_scenario(found);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 1,
            failed_teardowns: 0
        }
    );
    // User 2's setup ends at its limit at 1 s, and its teardown at 2 s.
    assert_eq!(
        of(&ran.seen, 2),
        [(Duration::ZERO, Seen::Start), (secs(2), Seen::End)]
    );
    // The rise at 15 s fills place 3 again, and never place 2.
    let zero = Duration::ZERO;
    assert_eq!(
        starts(&ran.seen),
        [(zero, 1), (zero, 2), (zero, 3), (secs(15), 3)]
    );
    assert_eq!(held_at(&ran.seen, secs(20)), BTreeSet::from([1, 3]));
    assert_eq!(ran.at, secs(28));
}

#[test]
fn a_failed_vu_teardown_counts_and_frees_the_place() {
    let found = short_hooks(hooked(
        fall_and_rise(),
        vec![wait(secs(3))],
        vec![],
        by_user(2, vec![wait(secs(5))], vec![wait(secs(1))]),
    ));
    let ran = run_scenario(found);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 2
        }
    );
    let zero = Duration::ZERO;
    assert_eq!(
        starts(&ran.seen),
        [
            (zero, 1),
            (zero, 2),
            (zero, 3),
            (secs(15), 2),
            (secs(15), 3)
        ]
    );
    assert_eq!(held_at(&ran.seen, secs(20)), BTreeSet::from([1, 2, 3]));
    assert_eq!(ran.at, secs(28));
}

#[test]
fn every_users_setup_failing_ends_the_run() {
    let found = short_hooks(hooked(
        counted(3, 5),
        vec![wait(secs(1))],
        vec![wait(secs(5))],
        vec![wait(secs(1))],
    ));
    let ran = run_scenario(found);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 3,
            failed_teardowns: 0
        }
    );
    assert_eq!(ran.at, secs(2));
    for id in 1..=3 {
        assert_eq!(
            of(&ran.seen, id),
            [(Duration::ZERO, Seen::Start), (secs(2), Seen::End)],
            "user {id}"
        );
    }
}

#[test]
fn a_fixed_duration_load_ends_once_every_user_is_retired() {
    // Every vu_setup fails at 1 s and every vu_teardown ends at 2 s, long
    // before the load's 60 s end.
    let found = short_hooks(hooked(
        timed(3, secs(60)),
        vec![wait(secs(1))],
        vec![wait(secs(5))],
        vec![wait(secs(1))],
    ));
    let ran = run_scenario(found);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 3,
            failed_teardowns: 0
        }
    );
    assert_eq!(ran.at, secs(2));
}

#[test]
fn a_ramp_ends_once_every_place_is_retired() {
    let found = short_hooks(hooked(
        ramp(2, &[(2, secs(60))]),
        vec![wait(secs(1))],
        vec![wait(secs(5))],
        vec![wait(secs(1))],
    ));
    let ran = run_scenario(found);
    assert_eq!(ran.end.failed_setups, 2);
    assert_eq!(
        starts(&ran.seen),
        [(Duration::ZERO, 1), (Duration::ZERO, 2)]
    );
    assert_eq!(ran.at, secs(2));
}

#[test]
fn a_ramp_with_one_place_retired_waits_for_its_end() {
    // Only user 2's vu_setup fails. User 1 is told to stop at 5 s and frees
    // its place, so the ramp waits for its end at 10 s.
    let stages = [(2, secs(5)), (0, Duration::ZERO), (0, secs(5))];
    let found = short_hooks(hooked(
        ramp(2, &stages),
        vec![wait(ms(500))],
        by_user(2, vec![wait(secs(5))], vec![]),
        vec![],
    ));
    let ran = run_scenario(found);
    assert_eq!(ran.end.failed_setups, 1);
    assert_eq!(ran.at, secs(10));
}

#[test]
fn a_ramp_at_level_0_with_a_live_place_waits_for_its_end() {
    // User 1 is told to stop at 1 s and ends soon after. Its place is
    // free, not retired, so the ramp waits for its end at 10 s.
    let stages = [(1, secs(1)), (0, Duration::ZERO), (0, secs(9))];
    let ran = run_one(ramp(1, &stages), vec![wait(ms(500))]);
    assert_eq!(ran.at, secs(10));
}

#[test]
fn a_fixed_duration_load_with_a_live_user_waits_for_its_end() {
    // Only user 2's vu_setup fails; user 1 runs until the end at 10 s.
    let found = short_hooks(hooked(
        timed(2, secs(10)),
        vec![wait(secs(1))],
        by_user(2, vec![wait(secs(5))], vec![]),
        vec![],
    ));
    let ran = run_scenario(found);
    assert_eq!(ran.end.failed_setups, 1);
    assert_eq!(ran.at, secs(10));
}

#[test]
fn a_teardown_after_a_failed_setup_counts_both() {
    // The setup's limit ends it before the request that would set `token`,
    // so the teardown can't fill its own, and sends nothing.
    let found = short_hooks(hooked(
        counted(1, 1),
        vec![wait(secs(1))],
        vec![wait(secs(5)), takes(get("/login"), "token", "X-Token")],
        vec![get("/bye/${token}")],
    ));
    let ran = run_scenario(found);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 1,
            failed_teardowns: 1
        }
    );
    assert_eq!(ran.at, secs(1));
}

#[test]
fn a_user_stopped_before_vu_setup_runs_no_hook() {
    let sim = Sim::new();
    let log = Log {
        slow_starts: Some((1..=1, secs(2))),
        ..Log::new(&sim)
    };
    let found = hooked(
        timed(1, secs(1)),
        vec![wait(secs(1))],
        vec![wait(secs(5))],
        vec![wait(secs(5))],
    );
    let ran = run_hooked(&sim, log, found);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0
        }
    );
    assert_eq!(
        of(&ran.seen, 1),
        [(Duration::ZERO, Seen::Start), (secs(2), Seen::End)]
    );
    assert_eq!(ran.at, secs(2));
}

#[test]
fn an_empty_vu_setup_still_runs_vu_teardown() {
    let found = hooked(
        counted(1, 1),
        vec![wait(secs(1))],
        vec![],
        vec![wait(secs(2))],
    );
    let ran = run_scenario(found);
    assert_eq!(
        of(&ran.seen, 1),
        [
            (Duration::ZERO, Seen::Start),
            (secs(1), Seen::Iteration(0)),
            (secs(3), Seen::End),
        ]
    );
    assert_eq!(ran.at, secs(3));
}

#[test]
fn the_end_during_vu_setup_runs_no_iteration() {
    let found = hooked(
        timed(1, secs(5)),
        vec![wait(secs(1))],
        vec![wait(secs(8))],
        vec![wait(secs(2))],
    );
    let ran = run_scenario(found);
    assert_eq!(
        of(&ran.seen, 1),
        [(Duration::ZERO, Seen::Start), (secs(10), Seen::End)]
    );
    assert_eq!(ran.at, secs(10));
}

#[test]
fn a_retiring_users_place_waits_for_its_vu_teardown() {
    let stages = [
        (2, secs(10)),
        (1, Duration::ZERO),
        (1, secs(1)),
        (2, Duration::ZERO),
        (2, secs(9)),
    ];
    let found = hooked(
        ramp(2, &stages),
        vec![wait(secs(4))],
        vec![],
        vec![wait(secs(3))],
    );
    let ran = run_scenario(found);
    // User 2 is told to stop at 10 s, ends that iteration at 12 s and its
    // teardown at 15 s. Only then does the place, wanted again since 11 s,
    // start a new user.
    let zero = Duration::ZERO;
    assert_eq!(starts(&ran.seen), [(zero, 1), (zero, 2), (secs(15), 2)]);
    assert_eq!(held_at(&ran.seen, ms(14_999)), BTreeSet::from([1, 2]));
    assert_eq!(held_at(&ran.seen, secs(15)), BTreeSet::from([1, 2]));
    assert_eq!(
        of(&ran.seen, 2),
        [
            (zero, Seen::Start),
            (secs(4), Seen::Iteration(0)),
            (secs(8), Seen::Iteration(1)),
            (secs(12), Seen::Iteration(2)),
            (secs(15), Seen::End),
            (secs(15), Seen::Start),
            (secs(19), Seen::Iteration(0)),
            (secs(23), Seen::Iteration(1)),
            (secs(26), Seen::End),
        ]
    );
    assert_eq!(ran.at, secs(26));
}

#[test]
fn a_retired_user_that_panics_counts_in_both() {
    let sim = Sim::new();
    let log = Log {
        drop_panic_on: Some(1),
        ..Log::new(&sim)
    };
    let found = short_hooks(hooked(
        counted(1, 1),
        vec![wait(secs(1))],
        vec![wait(secs(5))],
        vec![],
    ));
    let ran = run_hooked(&sim, log, found);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 1,
            failed_setups: 1,
            failed_teardowns: 0
        }
    );
}

#[test]
fn hook_steps_report_to_the_users_step_sink() {
    // Only the `if` that user 1 skips sets `token`, so each request that
    // reads it fails without sending, and is reported.
    let reads = |path: &str| with(get(path), |request| request.required = false);
    let mut vu_setup = vec![reads("/in/${token}")];
    vu_setup.extend(by_user(
        2,
        vec![takes(get("/login"), "token", "X-Token")],
        vec![],
    ));
    let found = hooked(
        counted(1, 2),
        vec![reads("/step/${token}")],
        vu_setup,
        vec![reads("/out/${token}")],
    );
    let sim = Sim::new();
    let log = Log::new(&sim);
    let team = team(vec![found], 0, &sim);
    let runner = Arc::clone(&team.runner);
    let load = ClosedLoad::new(team).unwrap();
    run_to_return(&sim, &log, load.run(&sim, Arc::new(log.clone())));
    assert_eq!(sim.panics(), 0);
    let reports: Vec<_> = log
        .reports
        .lock()
        .unwrap()
        .iter()
        .map(|&(id, step)| (id, runner.path(step).unwrap().to_string()))
        .collect();
    let want = [
        "scenarios[0].vu_setup[0]",
        "scenarios[0].steps[0]",
        "scenarios[0].steps[0]",
        "scenarios[0].vu_teardown[0]",
    ];
    assert_eq!(reports, want.map(|path| (1, path.to_owned())));
}

#[test]
fn a_setup_failure_is_recorded_before_the_teardown_runs() {
    // The teardown sends, and no reply is scripted, so the user's task
    // panics in it. The failed setup must be counted by then.
    let found = short_hooks(hooked(
        counted(1, 1),
        vec![wait(secs(1))],
        vec![wait(secs(5))],
        vec![get("/bye")],
    ));
    let sim = Sim::new();
    let log = Log::new(&sim);
    let load = ClosedLoad::new(team(vec![found], 0, &sim)).unwrap();
    let ran = run_to_return(&sim, &log, load.run(&sim, Arc::new(log.clone())));
    check_numbers(&ran.seen, 1, 1);
    assert_eq!(sim.panics(), 1);
    assert_eq!(
        ran.end,
        ClosedEnd {
            unfinished: 1,
            failed_setups: 1,
            failed_teardowns: 0
        }
    );
}

#[test]
fn the_load_future_is_send() {
    fn is_send<F: Future + Send>(_: &F) {}
    let sim = Sim::new();
    let scenarios = vec![closed("s0", counted(1, 1), vec![wait(secs(1))])];
    let load = ClosedLoad::new(team(scenarios, 0, &sim)).unwrap();
    let future = load.run(&sim, Arc::new(Log::new(&sim)));
    is_send(&future);
}

/// The users' tasks, kept and never run.
type Tasks = Arc<Mutex<Vec<Pin<Box<dyn Future<Output = ()> + Send>>>>>;

/// A spawner that keeps each task it is given, and never runs one.
#[derive(Default)]
pub(super) struct Kept(pub(super) Tasks);

impl Spawn for Kept {
    fn spawn<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.0.lock().unwrap().push(Box::pin(task));
    }
}

/// A waker that drops the kept tasks as it is woken, and as its last copy
/// drops, as a runtime's waker can free a task then. A user's task that
/// drops tells its scheduler it ended, which takes the scheduler's lock.
pub(super) struct DropsTasks(pub(super) Tasks);

impl DropsTasks {
    fn drop_tasks(&self) {
        let tasks = mem::take(&mut *self.0.lock().unwrap());
        drop(tasks);
    }
}

impl Wake for DropsTasks {
    fn wake(self: Arc<Self>) {
        self.drop_tasks();
    }
}

impl Drop for DropsTasks {
    fn drop(&mut self) {
        self.drop_tasks();
    }
}

/// Runs `body` on a thread of its own, so that a deadlock fails the test
/// instead of hanging it. The wait is a guard, not a timing.
pub(super) fn unlocked(body: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        body();
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(Duration::from_secs(10))
        .expect("the run ended its poll, or its drop");
}

/// A run of two users on `sim`, whose tasks `kept` keeps, polled once with
/// a [`DropsTasks`] waker. Both users have started, and the run holds the
/// only copy of that waker.
fn started<'a>(sim: &Sim, kept: &'a Kept) -> Pin<Box<impl Future<Output = ClosedEnd> + 'a>> {
    let scenarios = vec![closed("s0", counted(2, 1), vec![wait(secs(1))])];
    let load = ClosedLoad::new(team(scenarios, 0, sim)).unwrap();
    let mut run = Box::pin(load.run(kept, Arc::new(Log::new(sim))));
    let dropping = Waker::from(Arc::new(DropsTasks(Arc::clone(&kept.0))));
    assert!(
        run.as_mut()
            .poll(&mut Context::from_waker(&dropping))
            .is_pending()
    );
    assert_eq!(kept.0.lock().unwrap().len(), 2);
    run
}

#[test]
fn a_waker_that_ends_users_as_it_drops_is_dropped_unlocked() {
    unlocked(|| {
        let sim = Sim::new();
        let kept = Kept::default();
        let mut run = started(&sim, &kept);
        // The next poll's waker takes the kept one's place, and dropping
        // that drops both users' tasks unrun.
        let wakes = Arc::new(Wakes::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut context = Context::from_waker(&waker);
        assert!(run.as_mut().poll(&mut context).is_pending());
        assert!(kept.0.lock().unwrap().is_empty());
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        let Poll::Ready(end) = run.as_mut().poll(&mut context) else {
            panic!("the run returns once both users have ended");
        };
        assert_eq!(
            end,
            ClosedEnd {
                unfinished: 2,
                failed_setups: 0,
                failed_teardowns: 0
            }
        );
    });
}

#[test]
fn cancelling_a_run_drops_its_waker_unlocked() {
    unlocked(|| {
        let sim = Sim::new();
        let kept = Kept::default();
        let run = started(&sim, &kept);
        // Dropping the run drops the waker it kept, and that drops both
        // users' tasks, whose guards take the run's lock.
        drop(run);
        assert!(kept.0.lock().unwrap().is_empty());
    });
}
