//! The arrival scheduler, on the simulated runtime: when iterations start,
//! which users take them, the queue, lateness, and the drain at the end.

use std::pin::Pin;
use std::sync::PoisonError;

use vush_core::plan::{QueuePolicy, RateSchedule, Stage};
use vush_core::runner::{Arrival, ArrivalEnd, ArrivalLoad, IterationSink, StepSink, UserSinks};

use super::closed::{
    DropsTasks, Kept, by_user, counted, ms, n, secs, short_hooks, team, team_in, unlocked,
};
use super::sim::Sim;
use super::*;

/// An end with every count 0, so an expected end spells only the counts
/// that aren't.
const NOTHING: ArrivalEnd = ArrivalEnd {
    started: 0,
    queue_full: 0,
    expired_before_start: 0,
    no_users: 0,
    users: 0,
    unfinished: 0,
    failed_setups: 0,
    failed_teardowns: 0,
};

/// A fixed `rate` for `duration`, on at most `max_vus` users, with a queue
/// of `capacity` whose arrivals wait at most `max_wait`.
pub(super) fn arriving(
    rate: &str,
    duration: Duration,
    max_vus: u32,
    capacity: u32,
    max_wait: Duration,
) -> LoadModel {
    let schedule = RateSchedule::Fixed {
        rate: rate.parse().unwrap(),
        duration,
    };
    arrivals(schedule, max_vus, capacity, max_wait)
}

/// A ramp from `start` through `stages`, each a `to` and an `over`, with
/// users and a queue as [`arriving`] has them.
fn ramping(
    start: &str,
    stages: &[(&str, Duration)],
    max_vus: u32,
    capacity: u32,
    max_wait: Duration,
) -> LoadModel {
    let schedule = RateSchedule::Ramping {
        start: start.parse().unwrap(),
        stages: stages
            .iter()
            .map(|&(to, over)| Stage {
                to: to.parse().unwrap(),
                over,
            })
            .collect(),
    };
    arrivals(schedule, max_vus, capacity, max_wait)
}

fn arrivals(schedule: RateSchedule, max_vus: u32, capacity: u32, max_wait: Duration) -> LoadModel {
    LoadModel::IterationRate {
        schedule,
        max_vus: n(max_vus),
        queue: QueuePolicy {
            capacity: n(capacity),
            max_wait,
        },
    }
}

/// A scenario named `s0` with `load` and `steps`.
fn open(load: LoadModel, steps: Vec<Step>) -> Scenario {
    Scenario {
        name: "s0".to_owned(),
        load,
        ..scenario(steps)
    }
}

/// What the log saw of one user number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// A user started: its sinks were made.
    Start,
    /// An iteration ended that the user had been handed, with its arrival's
    /// times since zero.
    Handed {
        scheduled: Duration,
        made: Duration,
        started: Duration,
    },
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
/// can be told to panic as one user's first iteration ends.
#[derive(Clone)]
struct Log {
    sim: Sim,
    /// Time zero on the simulated clock.
    zero: Instant,
    seen: Arc<Mutex<Sightings>>,
    panic_on: Option<u32>,
}

impl Log {
    fn new(sim: &Sim) -> Log {
        Log {
            sim: sim.clone(),
            zero: sim.now() - sim.elapsed(),
            seen: Arc::default(),
            panic_on: None,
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

    /// `at` as time since zero.
    fn since(&self, at: Instant) -> Duration {
        at.duration_since(self.zero)
    }
}

/// A step sink that keeps nothing.
struct NoReports;

impl StepSink for NoReports {
    fn report(&mut self, _: StepReport) {}
}

/// One user's iteration sink: it logs each ending with its arrival's times,
/// and the user's end as it drops.
struct Ends {
    id: u32,
    log: Log,
}

impl IterationSink for Ends {
    fn ended(&mut self, vu: Vu, end: IterationEnd) {
        assert_eq!(vu.id.get(), self.id);
        let seen = match end {
            IterationEnd::Completed => Seen::Iteration(vu.iteration),
            IterationEnd::Failed { .. } => Seen::Failed(vu.iteration),
        };
        self.log.push(self.id, seen);
    }

    fn arrived(&mut self, vu: Vu, arrival: Arrival, end: IterationEnd) {
        let log = &self.log;
        if log.panic_on == Some(self.id) && vu.iteration == 0 {
            panic!("user {} panics as its first iteration ends", self.id);
        }
        let handed = Seen::Handed {
            scheduled: log.since(arrival.scheduled),
            made: log.since(arrival.made),
            started: log.since(arrival.started),
        };
        log.push(self.id, handed);
        self.ended(vu, end);
    }
}

impl Drop for Ends {
    fn drop(&mut self) {
        self.log.push(self.id, Seen::End);
    }
}

impl UserSinks for Log {
    type Steps = NoReports;
    type Ends = Ends;

    fn sinks(&self, id: NonZeroU32) -> (NoReports, Ends) {
        self.push(id.get(), Seen::Start);
        let id = id.get();
        let log = self.clone();
        (NoReports, Ends { id, log })
    }
}

/// What a run left: how it ended, when `run` returned, and the sightings it
/// had by then.
struct Ran {
    end: ArrivalEnd,
    at: Duration,
    seen: Sightings,
}

/// Runs the only scenario, `found`, on `sim` to its return, with users
/// logged into `log`. [`Sim::run`] runs the tasks on after that, so this
/// checks that they left the clock and the log as they were, so no user ran
/// after the run returned, and that no task panicked but the one `log` was
/// told to make.
fn run_open(sim: &Sim, log: &Log, found: Scenario) -> Ran {
    let load = ArrivalLoad::new(team(vec![found], 0, sim)).unwrap();
    let ran = sim.run(async {
        let end = load.run(sim, Arc::new(log.clone())).await;
        Ran {
            end,
            at: sim.elapsed(),
            seen: log.seen(),
        }
    });
    assert_eq!(sim.elapsed(), ran.at, "users ran after the run returned");
    assert_eq!(log.seen(), ran.seen, "users ran after the run returned");
    assert_eq!(sim.panics(), usize::from(log.panic_on.is_some()));
    ran
}

/// The same, on a new plain runtime.
fn run_plain(found: Scenario) -> Ran {
    let sim = Sim::new();
    let log = Log::new(&sim);
    run_open(&sim, &log, found)
}

/// Each handed iteration, in the order they ended, as the user number and
/// its arrival's scheduled, made and start times.
fn handed(seen: &Sightings) -> Vec<(u32, Duration, Duration, Duration)> {
    seen.iter()
        .filter_map(|&(_, id, what)| match what {
            Seen::Handed {
                scheduled,
                made,
                started,
            } => Some((id, scheduled, made, started)),
            _ => None,
        })
        .collect()
}

/// What was seen of number `id`, in order.
fn of(seen: &Sightings, id: u32) -> Vec<(Duration, Seen)> {
    seen.iter()
        .filter(|(_, number, _)| *number == id)
        .map(|&(at, _, what)| (at, what))
        .collect()
}

/// Every sighting of one kind, as the time and the number.
fn sightings(seen: &Sightings, kind: Seen) -> Vec<(Duration, u32)> {
    seen.iter()
        .filter(|(_, _, what)| *what == kind)
        .map(|&(at, id, _)| (at, id))
        .collect()
}

/// Checks that every arrival of a schedule of `total` was counted once.
fn assert_conserved(end: &ArrivalEnd, total: u64) {
    let counted = u128::from(end.started)
        + u128::from(end.queue_full)
        + u128::from(end.expired_before_start)
        + u128::from(end.no_users);
    assert_eq!(counted, u128::from(total), "{end:?}");
}

#[test]
fn a_load_that_isnt_iteration_rate_is_refused() {
    let schedule = RateSchedule::Fixed {
        rate: "1/s".parse().unwrap(),
        duration: secs(1),
    };
    let loads = [
        LoadModel::ClosedVus(counted(2, 1)),
        LoadModel::RequestRate {
            schedule,
            vus: n(2),
        },
    ];
    let sim = Sim::new();
    for load in loads {
        let found = open(load, vec![wait(secs(1))]);
        let refused = ArrivalLoad::new(team(vec![found], 0, &sim)).err();
        assert_eq!(refused, Some(RunnerError::NotArrivals));
    }
    assert_eq!(
        RunnerError::NotArrivals.to_string(),
        "the scenario's load isn't iteration_rate"
    );
}

#[test]
fn a_request_rate_is_refused_at_either_level() {
    let sim = Sim::new();
    let rate = || Some("1/s".parse().unwrap());
    let found = || {
        open(
            arriving("10/s", secs(1), 1, 10, secs(1)),
            vec![wait(ms(10))],
        )
    };
    let mut file = draft(None, vec![found()]);
    file.max_request_rate = rate();
    let mut own = draft(None, vec![found()]);
    own.scenarios[0].max_request_rate = rate();
    for found in [file, own] {
        let plan = Arc::new(WorkloadPlan::new(found).unwrap());
        let refused = ArrivalLoad::new(team_in(plan, 0, &sim)).err();
        assert_eq!(refused, Some(RunnerError::RequestRate));
    }
}

#[test]
fn arrivals_keep_their_times_while_iterations_run_long() {
    let load = arriving("10/s", secs(1), 10, 1_000, secs(1));
    let ran = run_plain(open(load, vec![wait(ms(350))]));
    // Each iteration runs 350 ms, so four users take turns, each arrival
    // going to the lowest idle user, and a user starts only when none is.
    let users = [1, 2, 3, 4, 1, 2, 3, 4, 1, 2];
    let expected: Vec<_> = (0..10)
        .zip(users)
        .map(|(k, id)| (id, ms(100 * k), ms(100 * k), ms(100 * k)))
        .collect();
    assert_eq!(handed(&ran.seen), expected);
    // User 3 is idle from 950 ms and is stopped at the end. The others
    // finish their last iterations and end then.
    assert_eq!(
        sightings(&ran.seen, Seen::End),
        [(secs(1), 3), (ms(1_050), 4), (ms(1_150), 1), (ms(1_250), 2)]
    );
    assert_eq!(ran.at, ms(1_250));
    assert_eq!(
        ran.end,
        ArrivalEnd {
            started: 10,
            users: 4,
            ..NOTHING
        }
    );
    assert_conserved(&ran.end, 10);
}

#[test]
fn the_lowest_idle_user_takes_each_arrival() {
    // Three arrivals, a second with none, and three more once all three
    // users are idle.
    let load = ramping(
        "10/s",
        &[
            ("10/s", ms(300)),
            ("0/s", Duration::ZERO),
            ("0/s", secs(1)),
            ("10/s", Duration::ZERO),
            ("10/s", ms(300)),
        ],
        3,
        1_000,
        secs(1),
    );
    let ran = run_plain(open(load, vec![wait(ms(250))]));
    let taken: Vec<_> = handed(&ran.seen)
        .into_iter()
        .map(|(id, scheduled, _, _)| (id, scheduled))
        .collect();
    assert_eq!(
        taken,
        [
            (1, ms(0)),
            (2, ms(100)),
            (3, ms(200)),
            (1, ms(1_300)),
            (2, ms(1_400)),
            (3, ms(1_500)),
        ]
    );
    assert_eq!((ran.end.started, ran.end.users), (6, 3));
    assert_conserved(&ran.end, 6);
}

#[test]
fn a_full_queue_drops_the_newest() {
    let load = arriving("10/s", secs(1), 1, 2, secs(10));
    let ran = run_plain(open(load, vec![wait(secs(1))]));
    // The one user is busy for the first second. The queue keeps the
    // arrivals at 100 and 200 ms, and drops the seven after them.
    assert_eq!(
        handed(&ran.seen),
        [
            (1, ms(0), ms(0), ms(0)),
            (1, ms(100), ms(100), ms(1_000)),
            (1, ms(200), ms(200), ms(2_000)),
        ]
    );
    assert_eq!(
        ran.end,
        ArrivalEnd {
            started: 3,
            queue_full: 7,
            users: 1,
            ..NOTHING
        }
    );
    assert_eq!(ran.at, secs(3));
    assert_conserved(&ran.end, 10);
}

#[test]
fn an_arrival_starts_at_exactly_max_wait_and_expires_after() {
    // The user is free at 1 s. The arrival made at 100 ms can wait until
    // exactly then, and starts.
    let load = arriving("10/s", secs(1), 1, 10, ms(900));
    let ran = run_plain(open(load, vec![wait(secs(1))]));
    let times = |ran: &Ran| -> Vec<_> {
        handed(&ran.seen)
            .into_iter()
            .map(|(_, scheduled, _, started)| (scheduled, started))
            .collect()
    };
    assert_eq!(times(&ran), [(ms(0), ms(0)), (ms(100), secs(1))]);
    let expected = ArrivalEnd {
        started: 2,
        expired_before_start: 8,
        users: 1,
        ..NOTHING
    };
    assert_eq!(ran.end, expected);
    assert_conserved(&ran.end, 10);

    // One nanosecond less: at 1 s the 100 ms arrival is 1 ns past its limit
    // and expires, and the 200 ms one starts instead.
    let load = arriving("10/s", secs(1), 1, 10, Duration::from_nanos(899_999_999));
    let ran = run_plain(open(load, vec![wait(secs(1))]));
    assert_eq!(times(&ran), [(ms(0), ms(0)), (ms(200), secs(1))]);
    assert_eq!(ran.end, expected);
    assert_conserved(&ran.end, 10);
}

#[test]
fn max_wait_zero_starts_only_on_a_free_user() {
    // Each iteration runs 150 ms, so the user is busy at every other
    // arrival, and those expire at once.
    let load = arriving("10/s", secs(1), 1, 1_000, Duration::ZERO);
    let ran = run_plain(open(load, vec![wait(ms(150))]));
    let expected: Vec<_> = (0..5)
        .map(|k| (1, ms(200 * k), ms(200 * k), ms(200 * k)))
        .collect();
    assert_eq!(handed(&ran.seen), expected);
    assert_eq!(
        ran.end,
        ArrivalEnd {
            started: 5,
            expired_before_start: 5,
            users: 1,
            ..NOTHING
        }
    );
    assert_conserved(&ran.end, 10);
}

#[test]
fn expired_entries_never_turn_a_fresh_arrival_away() {
    // The queue of two fills with arrivals that expire before the user is
    // free. Each is dropped before the next arrival needs its room.
    let load = arriving("10/s", secs(1), 1, 2, ms(150));
    let ran = run_plain(open(load, vec![wait(secs(1))]));
    let times: Vec<_> = handed(&ran.seen)
        .into_iter()
        .map(|(_, scheduled, _, started)| (scheduled, started))
        .collect();
    assert_eq!(times, [(ms(0), ms(0)), (ms(900), secs(1))]);
    assert_eq!(
        ran.end,
        ArrivalEnd {
            started: 2,
            expired_before_start: 8,
            users: 1,
            ..NOTHING
        }
    );
    assert_conserved(&ran.end, 10);
}

#[test]
fn queued_arrivals_go_before_new_ones() {
    let load = arriving("10/s", secs(1), 1, 10, secs(10));
    let ran = run_plain(open(load, vec![wait(ms(300))]));
    // The user takes the oldest queued arrival each time it is free, so
    // arrivals start in the order they were scheduled, 300 ms apart.
    let times: Vec<_> = handed(&ran.seen)
        .into_iter()
        .map(|(_, scheduled, _, started)| (scheduled, started))
        .collect();
    let expected: Vec<_> = (0..10).map(|k| (ms(100 * k), ms(300 * k))).collect();
    assert_eq!(times, expected);
    assert_eq!(ran.at, secs(3));
    assert_eq!(ran.end.started, 10);
    assert_conserved(&ran.end, 10);
}

#[test]
fn lateness_is_kept_apart_from_max_wait() {
    // Every sleep wakes 40 ms late, so each arrival after the first is made
    // 40 ms after it was scheduled. `max_wait` counts from then, so even at
    // `0s` none expires: the user is free as each is made.
    let sim = Sim::lagging(ms(40));
    let log = Log::new(&sim);
    let load = arriving("10/s", secs(1), 10, 1_000, Duration::ZERO);
    let ran = run_open(&sim, &log, open(load, vec![wait(ms(10))]));
    let mut expected = vec![(1, ms(0), ms(0), ms(0))];
    for k in 1..10 {
        let late = ms(100 * k + 40);
        expected.push((1, ms(100 * k), late, late));
    }
    assert_eq!(handed(&ran.seen), expected);
    assert_eq!(
        ran.end,
        ArrivalEnd {
            started: 10,
            users: 1,
            ..NOTHING
        }
    );
    assert_eq!(ran.at, ms(1_040));
    assert_conserved(&ran.end, 10);
}

#[test]
fn a_slow_vu_setup_starts_a_user_per_queued_arrival() {
    // Each user's `vu_setup` takes 250 ms. While the queue holds more
    // arrivals than users are in `vu_setup`, a user starts. Once user 1 is
    // free, it keeps up with the queue with user 2, so no user 4 starts.
    let load = arriving("10/s", secs(1), 5, 1_000, secs(1));
    // 49 ms, not 50: at 50 user 1's end ties with the 300 ms arrival, the run
    // is polled first, and the rule rightly starts user 4 for it.
    let found = Scenario {
        vu_setup: vec![wait(ms(250))],
        ..open(load, vec![wait(ms(49))])
    };
    let ran = run_plain(found);
    assert_eq!(
        sightings(&ran.seen, Seen::Start),
        [(ms(0), 1), (ms(100), 2), (ms(200), 3)]
    );
    let first: Vec<_> = handed(&ran.seen)
        .into_iter()
        .take(4)
        .map(|(id, scheduled, _, started)| (id, scheduled, started))
        .collect();
    assert_eq!(
        first,
        [
            (1, ms(0), ms(250)),
            (1, ms(100), ms(299)),
            (1, ms(200), ms(348)),
            (2, ms(300), ms(350)),
        ]
    );
    assert_eq!(
        ran.end,
        ArrivalEnd {
            started: 10,
            users: 3,
            ..NOTHING
        }
    );
    assert_conserved(&ran.end, 10);
}

#[test]
fn no_user_starts_at_or_after_the_end() {
    // Every sleep wakes 150 ms late, so the arrival at 900 ms is made at
    // 1,050 ms, past the end. Every user is busy then, and no user starts
    // for it, so it expires.
    let sim = Sim::lagging(ms(150));
    let log = Log::new(&sim);
    let load = arriving("10/s", secs(1), 10, 1_000, secs(1));
    let ran = run_open(&sim, &log, open(load, vec![wait(secs(2))]));
    let starts = sightings(&ran.seen, Seen::Start);
    assert!(starts.iter().all(|&(at, _)| at < secs(1)), "{starts:?}");
    assert_eq!(
        ran.end,
        ArrivalEnd {
            started: 9,
            expired_before_start: 1,
            users: 9,
            ..NOTHING
        }
    );
    assert_conserved(&ran.end, 10);
}

#[test]
fn a_large_max_vus_starts_only_the_users_needed() {
    let load = arriving("10/s", secs(1), 1_000_000, 1_000, secs(1));
    let ran = run_plain(open(load, vec![wait(ms(50))]));
    assert_eq!(
        ran.end,
        ArrivalEnd {
            started: 10,
            users: 1,
            ..NOTHING
        }
    );
    assert_conserved(&ran.end, 10);
}

#[test]
fn one_poll_hands_out_at_most_1024() {
    let sim = Sim::new();
    let log = Log::new(&sim);
    let load = arriving("2000/s", secs(2), 1_500, 3_000, secs(1));
    let found = open(load, vec![wait(ms(1))]);
    let load = ArrivalLoad::new(team(vec![found], 0, &sim)).unwrap();
    let mut run = pin!(load.run(&sim, Arc::new(log.clone())));
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut context = Context::from_waker(&waker);
    // Each poll: the users it started, and whether it asked to be polled
    // again. The first is at time zero, and the rest at 1 s, when 2,000
    // more arrivals are due at once. Nothing runs the users meanwhile, so
    // each arrival queues and starts a user: two counts toward the 1,024.
    // `poll` gives the users started so far, and whether the poll asked to
    // be polled again; `part` turns that into the poll's own users.
    let mut poll = || {
        let woken = wakes.0.load(Ordering::SeqCst);
        assert!(run.as_mut().poll(&mut context).is_pending());
        let started = sightings(&log.seen(), Seen::Start).len();
        (started, wakes.0.load(Ordering::SeqCst) > woken)
    };
    let mut parts = Vec::new();
    let mut started = 0;
    let mut part = |(now, asked): (usize, bool)| {
        let part = (now - started, asked);
        started = now;
        part
    };
    parts.push(part(poll()));
    sim.advance(secs(1));
    while parts.iter().map(|&(users, _)| users).sum::<usize>() < 1_500 {
        parts.push(part(poll()));
    }
    // Poll 1 waits only on the timer. Poll 4 reaches 1,024 as it queues 74
    // arrivals after user 1,500, with no user left to start for them.
    assert_eq!(parts, [(1, false), (512, true), (512, true), (475, true)]);
    // The fifth queues the 427 arrivals left that are due by 1 s, and waits.
    assert_eq!(part(poll()), (0, false));
    let end = sim.run(run.as_mut());
    assert_conserved(&end, 4_000);
    assert_eq!(sim.panics(), 0);
}

#[test]
fn a_full_queue_with_no_user_to_start_drops_the_rest_at_once() {
    // About 1.8e16 arrivals come due at each wake, a millisecond apart. The
    // one user is busy and the queue of one full, so each wake drops them
    // in one step: the run returns, within the simulation's poll guard.
    let sim = Sim::lagging(ms(1));
    let log = Log::new(&sim);
    let rate = format!("{}/s", u64::MAX);
    let load = arriving(&rate, secs(1), 1, 1, secs(1));
    let ran = run_open(&sim, &log, open(load, vec![wait(secs(2))]));
    assert_eq!(ran.end.started, 1);
    assert_conserved(&ran.end, 18_446_744_055_262_807_542);
}

#[test]
fn the_load_future_is_send() {
    fn is_send<F: Future + Send>(_: &F) {}
    let sim = Sim::new();
    let found = open(arriving("1/s", secs(1), 1, 1, secs(1)), vec![wait(ms(1))]);
    let load = ArrivalLoad::new(team(vec![found], 0, &sim)).unwrap();
    let future = load.run(&sim, Arc::new(Log::new(&sim)));
    is_send(&future);
}

/// `found`, whose users run `vu_setup` and `vu_teardown`.
fn with_hooks(found: Scenario, vu_setup: Vec<Step>, vu_teardown: Vec<Step>) -> Scenario {
    Scenario {
        vu_setup,
        vu_teardown,
        ..found
    }
}

#[test]
fn a_failed_vu_setup_retires_its_place_and_another_user_covers_the_queue() {
    // User 1's setup runs until its 1 s limit fails it. At 100 ms two
    // arrivals are queued and one user is in vu_setup, so user 2 starts, and
    // it takes every arrival, the first two late. Number 1 is retired, and
    // no third user starts.
    let load = arriving("10/s", secs(2), 2, 1_000, secs(2));
    let found = short_hooks(with_hooks(
        open(load, vec![wait(ms(50))]),
        by_user(1, vec![wait(secs(5))], vec![]),
        vec![],
    ));
    let ran = run_plain(found);
    assert_eq!(
        sightings(&ran.seen, Seen::Start),
        [(ms(0), 1), (ms(100), 2)]
    );
    assert_eq!(
        of(&ran.seen, 1),
        [(Duration::ZERO, Seen::Start), (secs(1), Seen::End)]
    );
    let mut expected = vec![(2, ms(0), ms(0), ms(100)), (2, ms(100), ms(100), ms(150))];
    expected.extend((2..20).map(|k| (2, ms(100 * k), ms(100 * k), ms(100 * k))));
    assert_eq!(handed(&ran.seen), expected);
    assert_eq!(
        ran.end,
        ArrivalEnd {
            started: 20,
            users: 2,
            failed_setups: 1,
            ..NOTHING
        }
    );
    assert_eq!(ran.at, secs(2));
    assert_conserved(&ran.end, 20);
}

#[test]
fn a_failed_vu_setup_with_queued_arrivals_starts_a_replacement() {
    // The queue of one holds the arrival at 0 while user 1 is in vu_setup
    // for it, so the nine after it are dropped. User 1's setup fails at 1 s
    // and leaves that arrival uncovered, so user 2 starts on the free place
    // and takes it. The arrival at 1 s finds the queue full too.
    let load = arriving("10/s", secs(2), 2, 1, secs(5));
    let found = short_hooks(with_hooks(
        open(load, vec![wait(ms(10))]),
        by_user(1, vec![wait(secs(5))], vec![]),
        vec![],
    ));
    let ran = run_plain(found);
    assert_eq!(
        sightings(&ran.seen, Seen::Start),
        [(ms(0), 1), (secs(1), 2)]
    );
    assert_eq!(handed(&ran.seen)[0], (2, ms(0), ms(0), secs(1)));
    assert_eq!(
        ran.end,
        ArrivalEnd {
            started: 10,
            queue_full: 10,
            users: 2,
            failed_setups: 1,
            ..NOTHING
        }
    );
    assert_eq!(ran.at, secs(2));
    assert_conserved(&ran.end, 20);
}

#[test]
fn every_place_retired_ends_the_load_with_no_users() {
    // Both users' setups fail at their 1 s limits, at 1 s and 1.1 s. Then no
    // arrival can ever start, so the load ends at once, not at 10 s: the 11
    // queued arrivals and the 89 still to come count as no_users.
    let load = arriving("10/s", secs(10), 2, 1_000, secs(5));
    let found = short_hooks(with_hooks(
        open(load, vec![wait(ms(10))]),
        vec![wait(secs(5))],
        vec![],
    ));
    let ran = run_plain(found);
    assert_eq!(
        sightings(&ran.seen, Seen::Start),
        [(ms(0), 1), (ms(100), 2)]
    );
    assert_eq!(
        sightings(&ran.seen, Seen::End),
        [(secs(1), 1), (ms(1_100), 2)]
    );
    assert!(handed(&ran.seen).is_empty());
    assert_eq!(ran.at, ms(1_100));
    assert_eq!(
        ran.end,
        ArrivalEnd {
            no_users: 100,
            users: 2,
            failed_setups: 2,
            ..NOTHING
        }
    );
    assert_conserved(&ran.end, 100);
}

#[test]
fn retired_places_count_expired_arrivals_first() {
    // The only user's setup fails at 1 s. The queued arrival made at 0 is
    // then past its max_wait, so it counts as expired, and the other 99 as
    // no_users.
    let load = arriving("10/s", secs(10), 1, 1_000, ms(950));
    let found = short_hooks(with_hooks(
        open(load, vec![wait(ms(10))]),
        vec![wait(secs(5))],
        vec![],
    ));
    let ran = run_plain(found);
    assert_eq!(ran.at, secs(1));
    assert_eq!(
        ran.end,
        ArrivalEnd {
            expired_before_start: 1,
            no_users: 99,
            users: 1,
            failed_setups: 1,
            ..NOTHING
        }
    );
    assert_conserved(&ran.end, 100);
}

#[test]
fn queued_arrivals_no_user_can_take_after_the_end_count_as_no_users() {
    // The queue of one holds the arrival at 0, and one user is in vu_setup
    // for it, so no second user starts, and the nine after it are dropped.
    // That user's setup fails at 1.5 s, past the end, when no user can start
    // for the queued arrival.
    let load = arriving("10/s", secs(1), 2, 1, secs(5));
    let mut found = with_hooks(open(load, vec![wait(ms(10))]), vec![wait(secs(5))], vec![]);
    found.limits.hook_timeout = ms(1_500);
    let ran = run_plain(found);
    assert_eq!(sightings(&ran.seen, Seen::Start), [(ms(0), 1)]);
    assert_eq!(
        of(&ran.seen, 1),
        [(Duration::ZERO, Seen::Start), (ms(1_500), Seen::End)]
    );
    assert_eq!(ran.at, ms(1_500));
    assert_eq!(
        ran.end,
        ArrivalEnd {
            queue_full: 9,
            no_users: 1,
            users: 1,
            failed_setups: 1,
            ..NOTHING
        }
    );
    assert_conserved(&ran.end, 10);
}

#[test]
fn a_user_that_panics_retires_its_place() {
    // User 1 panics at 150 ms, as its first iteration ends. The arrival at
    // 200 ms finds user 2 busy, so a user starts for it, on number 3: number
    // 1 isn't handed out again.
    let sim = Sim::new();
    let log = Log {
        panic_on: Some(1),
        ..Log::new(&sim)
    };
    let load = arriving("10/s", secs(1), 3, 1_000, secs(1));
    let ran = run_open(&sim, &log, open(load, vec![wait(ms(150))]));
    assert_eq!(
        sightings(&ran.seen, Seen::Start),
        [(ms(0), 1), (ms(100), 2), (ms(200), 3)]
    );
    assert_eq!(
        of(&ran.seen, 1),
        [(Duration::ZERO, Seen::Start), (ms(150), Seen::End)]
    );
    assert_eq!(
        ran.end,
        ArrivalEnd {
            started: 10,
            users: 3,
            unfinished: 1,
            ..NOTHING
        }
    );
    assert_conserved(&ran.end, 10);
}

#[test]
fn an_unfinished_user_retiring_the_last_place_ends_the_run_at_once() {
    // The only user panics at 150 ms, as its first iteration ends, and so
    // retires the only place. The run ends then, not at 10 s: the arrival
    // queued at 100 ms and the 98 still to come count as no_users.
    let sim = Sim::new();
    let log = Log {
        panic_on: Some(1),
        ..Log::new(&sim)
    };
    let load = arriving("10/s", secs(10), 1, 1_000, secs(5));
    let ran = run_open(&sim, &log, open(load, vec![wait(ms(150))]));
    assert_eq!(ran.at, ms(150));
    assert_eq!(
        ran.end,
        ArrivalEnd {
            started: 1,
            no_users: 99,
            users: 1,
            unfinished: 1,
            ..NOTHING
        }
    );
    assert_conserved(&ran.end, 100);
}

#[test]
fn failing_logins_under_a_full_queue_still_add_up() {
    // User 2's setup fails at 1 s while the queue of two is full. Users 1
    // and 3 keep serving, before and after it, and every arrival is counted
    // once.
    let load = arriving("20/s", secs(2), 3, 2, ms(500));
    let found = short_hooks(with_hooks(
        open(load, vec![wait(ms(300))]),
        by_user(2, vec![wait(secs(5))], vec![]),
        vec![],
    ));
    let ran = run_plain(found);
    assert_eq!(ran.end.failed_setups, 1);
    assert_eq!(ran.end.users, 3);
    assert!(ran.end.queue_full > 0, "{:?}", ran.end);
    let served = handed(&ran.seen);
    assert!(served.iter().all(|&(id, ..)| id != 2), "{served:?}");
    assert!(
        served.iter().any(|&(_, _, _, started)| started > secs(1)),
        "{served:?}"
    );
    assert_conserved(&ran.end, 40);
}

#[test]
fn a_failed_vu_teardown_counts() {
    // The user is stopped at the end, and its teardown fails at its 1 s
    // limit.
    let load = arriving("10/s", secs(1), 1, 1_000, secs(1));
    let found = short_hooks(with_hooks(
        open(load, vec![wait(ms(10))]),
        vec![],
        vec![wait(secs(5))],
    ));
    let ran = run_plain(found);
    assert_eq!(sightings(&ran.seen, Seen::End), [(secs(2), 1)]);
    assert_eq!(ran.at, secs(2));
    assert_eq!(
        ran.end,
        ArrivalEnd {
            started: 10,
            users: 1,
            failed_teardowns: 1,
            ..NOTHING
        }
    );
}

#[test]
fn dropping_the_run_stops_every_user() {
    // The run is dropped at 500 ms, with its three users busy. Each
    // finishes its iteration, runs its 100 ms teardown, and ends.
    let sim = Sim::new();
    let log = Log::new(&sim);
    let load = arriving("10/s", secs(10), 5, 1_000, secs(1));
    let found = with_hooks(open(load, vec![wait(ms(300))]), vec![], vec![wait(ms(100))]);
    let load = ArrivalLoad::new(team(vec![found], 0, &sim)).unwrap();
    let end = sim.run_until(load.run(&sim, Arc::new(log.clone())), ms(500));
    assert_eq!(end, None);
    assert_eq!(sim.panics(), 0);
    assert_eq!(sim.elapsed(), ms(800));
    let seen = log.seen();
    let handed_at = |at: u64| Seen::Handed {
        scheduled: ms(at),
        made: ms(at),
        started: ms(at),
    };
    let lives = [
        (1, [0, 300], [ms(300), ms(600)], ms(700)),
        (2, [100, 400], [ms(400), ms(700)], ms(800)),
    ];
    for (id, arrivals, ends, end) in lives {
        assert_eq!(
            of(&seen, id),
            [
                (ms(arrivals[0]), Seen::Start),
                (ends[0], handed_at(arrivals[0])),
                (ends[0], Seen::Iteration(0)),
                (ends[1], handed_at(arrivals[1])),
                (ends[1], Seen::Iteration(1)),
                (end, Seen::End),
            ],
            "user {id}"
        );
    }
    assert_eq!(
        of(&seen, 3),
        [
            (ms(200), Seen::Start),
            (ms(500), handed_at(200)),
            (ms(500), Seen::Iteration(0)),
            (ms(600), Seen::End),
        ]
    );
    assert_eq!(
        sightings(&seen, Seen::End),
        [(ms(600), 3), (ms(700), 1), (ms(800), 2)]
    );
}

#[test]
fn dropping_the_run_during_vu_setup_runs_no_iteration() {
    // With a queue of one, only user 1 starts, at 0, and the run is dropped
    // at 500 ms while its setup runs. It finishes the setup at 1 s, takes no
    // arrival, and runs its teardown.
    let sim = Sim::new();
    let log = Log::new(&sim);
    let load = arriving("10/s", secs(10), 3, 1, secs(5));
    let found = with_hooks(
        open(load, vec![wait(ms(10))]),
        vec![wait(secs(1))],
        vec![wait(ms(100))],
    );
    let load = ArrivalLoad::new(team(vec![found], 0, &sim)).unwrap();
    // It returns only once no task is left.
    let end = sim.run_until(load.run(&sim, Arc::new(log.clone())), ms(500));
    assert_eq!(end, None);
    assert_eq!(sim.panics(), 0);
    assert_eq!(sim.elapsed(), ms(1_100));
    assert_eq!(
        log.seen(),
        [(Duration::ZERO, 1, Seen::Start), (ms(1_100), 1, Seen::End)]
    );
}

/// A run of two users on `sim`, whose tasks `kept` keeps unrun, last polled
/// at its end with a [`DropsTasks`] waker. Every arrival is made by then and
/// the run waits with no sleep, so it holds the only copy of that waker: a
/// sleep on the simulated clock would keep one, and drop it under the
/// clock's lock, which the users' sinks take as they drop.
fn started<'a>(sim: &Sim, kept: &'a Kept) -> Pin<Box<impl Future<Output = ArrivalEnd> + 'a>> {
    let load = arriving("10/s", secs(1), 2, 1_000, secs(1));
    let found = open(load, vec![wait(ms(10))]);
    let load = ArrivalLoad::new(team(vec![found], 0, sim)).unwrap();
    let mut run = Box::pin(load.run(kept, Arc::new(Log::new(sim))));
    let waker = Waker::from(Arc::new(Wakes::default()));
    let mut context = Context::from_waker(&waker);
    // At time zero, user 1 starts for the first arrival.
    assert!(run.as_mut().poll(&mut context).is_pending());
    assert_eq!(kept.0.lock().unwrap().len(), 1);
    // At 100 ms two arrivals are queued and one user is in vu_setup, so
    // user 2 starts.
    sim.advance(ms(100));
    assert!(run.as_mut().poll(&mut context).is_pending());
    assert_eq!(kept.0.lock().unwrap().len(), 2);
    // At the end the other eight arrivals are queued, and no user starts.
    sim.advance(ms(900));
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
            panic!("the run returns once both places are retired");
        };
        assert_eq!(
            end,
            ArrivalEnd {
                no_users: 10,
                users: 2,
                unfinished: 2,
                ..NOTHING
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
