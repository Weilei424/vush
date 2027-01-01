//! The arrival scheduler, on the simulated runtime: when iterations start,
//! which users take them, the queue, lateness, and the drain at the end.

use std::sync::PoisonError;

use vush_core::plan::{QueuePolicy, RateSchedule, Stage};
use vush_core::runner::{Arrival, ArrivalEnd, ArrivalLoad, IterationSink, StepSink, UserSinks};

use super::closed::{counted, ms, n, secs, team, team_in};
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
fn arriving(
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

/// A recording [`UserSinks`], with the simulated time of each sighting.
#[derive(Clone)]
struct Log {
    sim: Sim,
    /// Time zero on the simulated clock.
    zero: Instant,
    seen: Arc<Mutex<Sightings>>,
}

impl Log {
    fn new(sim: &Sim) -> Log {
        Log {
            sim: sim.clone(),
            zero: sim.now() - sim.elapsed(),
            seen: Arc::default(),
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
/// after the run returned, and that no task panicked.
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
    assert_eq!(sim.panics(), 0);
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
