//! The scheduler of an `iteration_rate` scenario: iterations start at the
//! arrival times of its rate schedule, whatever its users are doing, on
//! users it starts as demand needs them, each on a task of its own.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::poll_fn;
use std::mem;
use std::num::NonZeroU32;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use super::build::RunnerError;
use super::closed::{Spawn, Starts, Team, UserSinks};
use super::inbox::{Ending, Inbox};
use super::inputs::Vu;
use super::numbers::UserNumbers;
use super::report::{HookEnd, StepSink};
use super::schedule::Schedule;
use super::step::Timer;
use super::user::{Arrival, IterationSink, User};
use super::walk::Yield;
use crate::plan::LoadModel;
use crate::protocol::http::HttpExecutor;

/// How an arrival load's run ended.
///
/// Every arrival the schedule made is counted once, as `started`,
/// `queue_full`, `expired_before_start` or `no_users`, so once the run
/// returns the four add up to the schedule's arrivals before its end. Every
/// count stops at `u64::MAX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArrivalEnd {
    /// Arrivals handed to a user, whose iteration then started.
    pub started: u64,
    /// Arrivals dropped as they were made, because no user was idle and the
    /// queue was full: the newest arrivals, never queued ones.
    pub queue_full: u64,
    /// Queued arrivals dropped because no user took them within `max_wait`
    /// of when they were made.
    pub expired_before_start: u64,
    /// Arrivals that no user was left to take: those queued or still to be
    /// made once every place of the block was retired, or once the end had
    /// passed and every user had ended. Queued ones already past `max_wait`
    /// then count as `expired_before_start` first.
    pub no_users: u64,
    /// How many users started.
    pub users: u64,
    /// How many users didn't end cleanly: their task panicked, also as the
    /// user's session or sinks dropped after its hooks and iterations
    /// returned, or the spawner dropped it. Only a bug can do this. Such a
    /// user's place is retired: its number isn't handed out again in the
    /// run.
    pub unfinished: u64,
    /// How many users' `vu_setup` ended [`HookEnd::Failed`], whatever
    /// happened after it, so one user can count here and in `unfinished`.
    /// Such a user ran no iteration, and its place is retired.
    pub failed_setups: u64,
    /// How many users' `vu_teardown` ended [`HookEnd::Failed`], whatever
    /// happened after it, so one user can count here, in `failed_setups` and
    /// in `unfinished`. A failed `vu_teardown` alone retires no place.
    pub failed_teardowns: u64,
}

/// The scheduler of one `iteration_rate` scenario. Iterations start at the
/// schedule's arrival times, whatever the users are doing, on at most
/// `max_vus` users, each on a task of its own, with a bounded queue for
/// arrivals that find no free user.
///
/// - **The schedule.** Time zero is the timer's time as the run is first
///   polled. Arrival `k`, from 1, is scheduled as the area under the rate
///   from time zero moves past `k − 1`, rounded up to a whole nanosecond,
///   and only arrivals scheduled before the end, `duration` or the end of
///   the last stage, are made (see [`Schedule`]). A fixed `10/s` for `1s`
///   makes ten arrivals, at 0, 100 ms, …, 900 ms.
/// - **Each wake.** The run first takes its users' news (a user became free
///   or ended), then reads the clock once. Every arrival scheduled at or
///   before that reading and not yet made is made then, in order, and keeps
///   two times: when it was scheduled, and when it was made, which is the
///   reading. So a late wake catches up in one step, and its lateness shows
///   as made minus scheduled.
/// - **An arrival just made** starts on the idle user with the lowest
///   number. With none idle, it joins the queue if the queue has room, and
///   is otherwise dropped as `queue_full`: a full queue drops the newest.
///   Once the queue is full, no user is idle and no user can start, every
///   other arrival due by the reading is dropped at once, however many
///   there are, so a wake's work stays bounded at any rate.
/// - **Users on demand.** A new user starts, on the lowest free number of
///   the scenario's block of `max_vus`, whenever, at the run's reading,
///   fewer users are in `vu_setup` than arrivals are queued, a number is
///   free, and the reading is before the end. The run checks after each
///   user's news and after each arrival it makes. So only the users the
///   demand needs are started, and nothing is sized by `max_vus` up front.
///   A user's place is its number: a retired place's number is never free
///   again.
/// - **A user that becomes free**, as its `vu_setup` completes or its
///   iteration ends, takes the oldest queued arrival at the run's next
///   wake, before any new arrival is made, so a new arrival never overtakes
///   a queued one. Users that became free by one wake take them lowest
///   number first. With none queued, the user becomes idle, or is told to
///   stop once the load is drained.
/// - **Expiry.** An arrival's `max_wait` counts from when it was made, so
///   the run's lateness never uses it up, and only the wait for a user
///   counts. An arrival made at `m` can start at `m + max_wait` but not
///   later: a reading past that drops it as `expired_before_start`. Expired
///   arrivals are dropped from the head of the queue before anything reads
///   the queue, so they never turn a fresh arrival away and never start a
///   user. Under `max_wait: 0s`, an arrival starts only on a user free at
///   the reading that made it.
/// - **Users.** Each user is a new [`User`] with a new session from the
///   executor and no variables, with its sinks from [`UserSinks`], and its
///   step sink gets the reports of its hooks' steps too. Unless the run was
///   dropped before its task began, it runs [`User::run_vu_setup`], then
///   the iterations it is handed, one at a time, and then
///   [`User::run_vu_teardown`]. It keeps its session, its connections and,
///   under `persist`, its variables between iterations, and its number
///   until it ends. `state: reset_each_iteration` and `vu.iteration` work as
///   under a closed load. Its iteration sink gets each iteration's
///   [`Arrival`] through [`IterationSink::arrived`], whose start the user's
///   task reads as the iteration begins.
/// - **Retired places.** A user whose `vu_setup` fails runs no iteration,
///   still runs `vu_teardown`, and retires its place for the rest of the
///   run: its number isn't handed out again. The arrival that started it
///   isn't bound to it: it stays queued for another user, for which a new
///   one starts if a number is free, or it expires. A user whose task
///   doesn't end cleanly (see [`ArrivalEnd::unfinished`]) retires its place
///   too. Any other user gives its number back as it ends, which only
///   happens once no user can start. Once every place of the block is
///   retired, no arrival can ever start, so the run returns at that wake,
///   without waiting for the end. It counts the queued arrivals already past
///   `max_wait` as `expired_before_start` first, then the other queued ones
///   and every arrival the schedule still has before the end as `no_users`.
/// - **The end and the drain.** No arrival is scheduled at or after the
///   end, but one scheduled before it and made at or after it, by a late
///   wake or after a yield, is made as usual. No user starts once the run's
///   reading reaches the end. Users that become free still take queued
///   arrivals after it, until each has started or expired. Once every
///   arrival is made and the queue is empty, idle users are told to stop:
///   each runs `vu_teardown` and ends. A busy user finishes its iteration
///   first, and one in `vu_setup` finishes it, then takes a queued arrival
///   if one is left. No stop cuts a hook or an iteration short. Once the
///   run's reading has reached the end and every user has ended, as when
///   the last user's `vu_setup` fails after the end, no user is left to take
///   an arrival: the run returns, and counts the queued arrivals and any
///   arrival still to be made as `no_users`.
/// - **Yields.** Each arrival handed to a user, each arrival queued and
///   each user started counts toward 1,024 per poll of the run, and a
///   single drop doesn't. At 1,024 the run yields before the next, and goes
///   on with a new reading, so arrivals left for it are made later, with
///   the lateness that shows. Under a [`Coordinator`](super::Coordinator),
///   every scheduler of the run counts into one count instead, which the
///   coordinator sets to 0 as each of its polls begins, so one poll of the
///   whole run hands out and starts at most 1,024.
pub struct ArrivalLoad<E: HttpExecutor, T: Timer> {
    team: Arc<Team<E, T>>,
    numbers: UserNumbers,
    schedule: Schedule,
    /// The most arrivals the queue holds.
    capacity: usize,
    /// How long a queued arrival can wait for a user, from when it was made.
    max_wait: Duration,
    /// The size of the block: `max_vus`.
    size: u64,
}

impl<E: HttpExecutor, T: Timer> ArrivalLoad<E, T> {
    /// The scheduler of the runner's scenario. A scenario whose load isn't
    /// `iteration_rate` gives [`RunnerError::NotArrivals`]; then one that a
    /// `max_request_rate` applies to, at file level or its own, gives
    /// [`RunnerError::RequestRate`], since no budget keeps to one yet. It
    /// runs nothing, reads no clock and sends nothing.
    pub fn new(team: Team<E, T>) -> Result<Self, RunnerError> {
        let LoadModel::IterationRate {
            schedule, queue, ..
        } = &team.runner.scenario().load
        else {
            return Err(RunnerError::NotArrivals);
        };
        let plan = team.runner.plan();
        if plan.max_request_rate().is_some() || team.runner.scenario().max_request_rate.is_some() {
            return Err(RunnerError::RequestRate);
        }
        let numbers = UserNumbers::new(plan, team.runner.index())?;
        let schedule = Schedule::new(schedule);
        let capacity = usize::try_from(queue.capacity.get()).unwrap_or(usize::MAX);
        let max_wait = queue.max_wait;
        let size = u64::from(team.runner.scenario().load.peak_users());
        Ok(Self {
            team: Arc::new(team),
            numbers,
            schedule,
            capacity,
            max_wait,
            size,
        })
    }

    /// Runs the scenario's arrivals, starting each user's task with `spawn`
    /// and giving it its sinks from `sinks`, and gives how every arrival was
    /// counted (see [`ArrivalEnd`]).
    ///
    /// The run sleeps on the timer until the next arrival, the end or a
    /// user's news, whichever is first. It returns once the end has passed
    /// and every user it started has ended, its `vu_teardown` included, or
    /// at the wake that sees every place retired, before the end. Either way
    /// every arrival before the end is counted by then: the ones still
    /// queued or to be made as `no_users`. With the timer waking on time,
    /// every iteration starts before the end plus `max_wait`, and a user in
    /// `vu_setup` at the end ends it within `hook_timeout`, so users end at
    /// most the longer of `max_wait` plus one iteration and one
    /// `hook_timeout`, plus one `vu_teardown`, after the end. A hook or
    /// iteration ends at its limit only once the timer wakes it, so each
    /// late wake adds its lateness.
    ///
    /// Dropping the future tells every user to stop: each finishes the
    /// `vu_setup` or iteration it is in on its own task, runs `vu_teardown`,
    /// and ends. One that hasn't started `vu_setup` runs neither hook. The
    /// queued arrivals drop with the future, and no counts are given. The
    /// future is `Send`.
    pub async fn run<P: Spawn, U: UserSinks>(self, spawn: &P, sinks: Arc<U>) -> ArrivalEnd
    where
        T: 'static,
    {
        let starts = Starts::default();
        let mut run = pin!(self.run_sharing(spawn, sinks, &starts));
        // Each poll of the run starts a new count, as each poll of the
        // coordinator does.
        poll_fn(|context| {
            starts.reset();
            run.as_mut().poll(context)
        })
        .await
    }

    /// Runs the arrivals as [`run`](Self::run) does, but counts each
    /// handout, queued arrival and start into `starts`, which every
    /// scheduler of the run shares, and yields before the next while
    /// `starts` is at 1,024 or more. It never sets `starts` back to 0: the
    /// caller does, as each poll of the run begins.
    pub(super) async fn run_sharing<P: Spawn, U: UserSinks>(
        self,
        spawn: &P,
        sinks: Arc<U>,
        starts: &Starts,
    ) -> ArrivalEnd
    where
        T: 'static,
    {
        let signals = Arc::new(Signals::default());
        let zero = self.team.timer.now();
        let mut run = Run::new(self, zero, starts, Arc::clone(&signals));
        let mut news = Vec::new();
        loop {
            signals.news.swap(&mut news);
            for item in news.drain(..) {
                run.take(item);
            }
            // Read after the news is taken, so each user's news came before
            // the reading.
            let now = run.team.timer.now();
            if run.spent(now) {
                return run.counts;
            }
            if run.pass(now, spawn, &*sinks).is_err() {
                // Lets the runtime run other tasks, including the users just
                // handed work or started. The next pass reads the clock
                // again, under a count set back to 0.
                Yield::default().await;
                continue;
            }
            if run.drained(now) {
                run.roster.stop_idle();
            }
            // Waits for a user's news, or until the next arrival or the end
            // when there is one.
            let sleep = run.wake_at(now).map(|at| run.team.timer.sleep_until(at));
            signals.news.wait(sleep).await;
        }
    }
}

/// The run's start count is full: the next handout, queued arrival or start
/// waits for a later poll.
struct Full;

/// One run of the load: the schedule's place, the queue, the users and the
/// counts. Only the run's future holds it.
struct Run<'a, E: HttpExecutor, T: Timer> {
    team: Arc<Team<E, T>>,
    numbers: UserNumbers,
    schedule: Schedule,
    capacity: usize,
    max_wait: Duration,
    size: u64,
    /// The handouts, queued arrivals and starts of the run's current poll.
    starts: &'a Starts,
    /// Time zero.
    zero: Instant,
    /// The end, or `None` when it is too far to add to the clock, and so is
    /// never reached.
    end: Option<Instant>,
    /// The schedule's arrivals before the end.
    total: u128,
    /// The arrivals made so far: arrival `made + 1` is the next.
    made: u128,
    /// The queued arrivals, oldest first, so in the order they were made.
    queue: VecDeque<Work>,
    roster: Roster,
    counts: ArrivalEnd,
}

impl<'a, E: HttpExecutor, T: Timer> Run<'a, E, T> {
    fn new(
        load: ArrivalLoad<E, T>,
        zero: Instant,
        starts: &'a Starts,
        signals: Arc<Signals>,
    ) -> Self {
        let ArrivalLoad {
            team,
            numbers,
            schedule,
            capacity,
            max_wait,
            size,
        } = load;
        Run {
            team,
            numbers,
            starts,
            zero,
            end: zero.checked_add(schedule.end()),
            total: schedule.total(),
            schedule,
            capacity,
            max_wait,
            size,
            made: 0,
            queue: VecDeque::new(),
            roster: Roster {
                signals,
                live: BTreeMap::new(),
                in_setup: BTreeSet::new(),
                idle: BTreeSet::new(),
                retired: 0,
            },
            counts: ArrivalEnd {
                started: 0,
                queue_full: 0,
                expired_before_start: 0,
                no_users: 0,
                users: 0,
                unfinished: 0,
                failed_setups: 0,
                failed_teardowns: 0,
            },
        }
    }

    /// Takes one user's news. A user whose `vu_setup` completed, or whose
    /// iteration ended, is free, and joins the idle users: no user is idle
    /// while arrivals are queued, so the free users of one wake take the
    /// queue lowest number first. One that ended leaves the roster. If it
    /// returned, as [`Guard`] tells it, and its `vu_setup` didn't fail, it
    /// gives its number back; any other keeps it, and its place is retired.
    /// One that didn't return counts as unfinished, and each failed hook
    /// counts whether it returned or not.
    fn take(&mut self, news: News) {
        let roster = &mut self.roster;
        match news {
            News::SetupEnded { id, failed } => {
                roster.in_setup.remove(&id);
                if !failed {
                    roster.idle.insert(id);
                }
            }
            News::Free { id } => {
                roster.idle.insert(id);
            }
            News::Ended(ending) => {
                let id = ending.id;
                roster.live.remove(&id);
                roster.in_setup.remove(&id);
                roster.idle.remove(&id);
                if ending.returned && !ending.setup_failed {
                    self.numbers.give_back(id);
                } else {
                    roster.retired += 1;
                }
                let counts = &mut self.counts;
                let add =
                    |total: &mut u64, one: bool| *total = total.saturating_add(u64::from(one));
                add(&mut counts.unfinished, !ending.returned);
                add(&mut counts.failed_setups, ending.setup_failed);
                add(&mut counts.failed_teardowns, ending.teardown_failed);
            }
        }
    }

    /// Whether no user can take an arrival ever again, at the reading `now`,
    /// after the news: every place of the block is retired, or `now` has
    /// reached the end and no user is live, so none can start. If so, it
    /// drops the expired arrivals, and counts the queued ones and every one
    /// still to be made as `no_users`, in one step at any rate.
    fn spent(&mut self, now: Instant) -> bool {
        let retired = self.roster.retired == self.size;
        if !retired && !(self.passed(now) && self.roster.live.is_empty()) {
            return false;
        }
        self.expire(now);
        let queued = u64::try_from(self.queue.len()).unwrap_or(u64::MAX);
        let left = u64::try_from(self.total - self.made).unwrap_or(u64::MAX);
        let counts = &mut self.counts;
        counts.no_users = counts.no_users.saturating_add(queued).saturating_add(left);
        self.queue.clear();
        self.made = self.total;
        true
    }

    /// One pass at the reading `now`, after the news: it drops the expired
    /// arrivals, hands queued arrivals to the free users, starts users, and
    /// makes the arrivals due, each in turn. `Full` when the start count
    /// filled before it was done.
    fn pass<P: Spawn, U: UserSinks>(
        &mut self,
        now: Instant,
        spawn: &P,
        sinks: &U,
    ) -> Result<(), Full>
    where
        T: 'static,
    {
        self.expire(now);
        self.hand_queued()?;
        self.start_users(now, spawn, sinks)?;
        self.make_arrivals(now, spawn, sinks)
    }

    /// Drops every queued arrival whose `max_wait` ended before `now`. They
    /// are queued in the order they were made, so they are at the head.
    fn expire(&mut self, now: Instant) {
        // `made` never falls along the queue, so the expired entries are a prefix.
        let expired = self.queue.partition_point(|work| {
            // A limit too far to add to the clock never passes.
            let limit = work.made.checked_add(self.max_wait);
            limit.is_some_and(|limit| limit < now)
        });
        self.queue.drain(..expired);
        let expired = u64::try_from(expired).unwrap_or(u64::MAX);
        self.counts.expired_before_start = self.counts.expired_before_start.saturating_add(expired);
    }

    /// Hands the oldest queued arrivals to the idle users, lowest number
    /// first.
    fn hand_queued(&mut self) -> Result<(), Full> {
        while let Some(&work) = self.queue.front()
            && let Some(&id) = self.roster.idle.first()
        {
            if self.starts.full() {
                return Err(Full);
            }
            self.queue.pop_front();
            self.roster.idle.remove(&id);
            self.hand(id, work);
        }
        Ok(())
    }

    /// Starts users while fewer are in `vu_setup` than arrivals are queued,
    /// a number is free, and `now` is before the end.
    fn start_users<P: Spawn, U: UserSinks>(
        &mut self,
        now: Instant,
        spawn: &P,
        sinks: &U,
    ) -> Result<(), Full>
    where
        T: 'static,
    {
        while self.roster.in_setup.len() < self.queue.len() && !self.passed(now) {
            if self.starts.full() {
                return Err(Full);
            }
            let Some(id) = self.numbers.take() else {
                break;
            };
            let (steps, ends) = sinks.sinks(id);
            let slot = Arc::new(Slot::default());
            self.roster.live.insert(id, Arc::clone(&slot));
            self.roster.in_setup.insert(id);
            let seat = Seat {
                team: Arc::clone(&self.team),
                slot,
                steps,
                ends,
                guard: Guard {
                    ending: Ending::new(id),
                    signals: Arc::clone(&self.roster.signals),
                },
            };
            spawn.spawn(seat.run());
            self.counts.users = self.counts.users.saturating_add(1);
            self.starts.add();
        }
        Ok(())
    }

    /// Makes every arrival due by `now` that isn't made yet, in order: each
    /// starts on the lowest idle user, or joins the queue, or is dropped as
    /// `queue_full`, and then users start as [`start_users`] says.
    ///
    /// [`start_users`]: Self::start_users
    fn make_arrivals<P: Spawn, U: UserSinks>(
        &mut self,
        now: Instant,
        spawn: &P,
        sinks: &U,
    ) -> Result<(), Full>
    where
        T: 'static,
    {
        let due = self
            .schedule
            .due_by(now.saturating_duration_since(self.zero));
        while self.made < due {
            let idle = self.roster.idle.first().copied();
            if idle.is_none() && self.queue.len() >= self.capacity {
                // Users were started after the last arrival, or before the
                // first, as far as they could be, and a drop changes nothing
                // that check reads. So every arrival left would be dropped
                // as this one is: drop them all at once, at any rate.
                let left = u64::try_from(due - self.made).unwrap_or(u64::MAX);
                self.counts.queue_full = self.counts.queue_full.saturating_add(left);
                self.made = due;
                break;
            }
            if self.starts.full() {
                return Err(Full);
            }
            let next = self.made + 1;
            let at = self
                .schedule
                .time_of(next)
                .expect("every arrival up to the count due is scheduled");
            let scheduled = self
                .zero
                .checked_add(at)
                .expect("an arrival due by a reading is scheduled at or before it");
            let work = Work {
                scheduled,
                made: now,
            };
            match idle {
                Some(id) => {
                    self.roster.idle.remove(&id);
                    self.hand(id, work);
                }
                None => {
                    self.queue.push_back(work);
                    self.starts.add();
                }
            }
            self.made = next;
            self.start_users(now, spawn, sinks)?;
        }
        Ok(())
    }

    /// Hands `work` to user `id`, which the caller took out of the idle
    /// users.
    fn hand(&mut self, id: NonZeroU32, work: Work) {
        self.roster.slot(id).hand(work);
        self.counts.started = self.counts.started.saturating_add(1);
        self.starts.add();
    }

    /// Whether `now` has reached the end.
    fn passed(&self, now: Instant) -> bool {
        self.end.is_some_and(|end| now >= end)
    }

    /// Whether the load is drained at `now`: the end has passed, every
    /// arrival is made, and none is queued.
    fn drained(&self, now: Instant) -> bool {
        self.passed(now) && self.made == self.total && self.queue.is_empty()
    }

    /// When the run next has work with no news: the next arrival, or the
    /// end while it hasn't passed, whichever is first.
    fn wake_at(&self, now: Instant) -> Option<Instant> {
        let next = if self.made < self.total {
            self.schedule
                .time_of(self.made + 1)
                .and_then(|at| self.zero.checked_add(at))
        } else {
            None
        };
        next.into_iter()
            .chain(self.end.filter(|&end| now < end))
            .min()
    }
}

/// The users a run has started and not yet seen end. Each change costs
/// O(log n). Dropping it, as the run returns or is dropped, stops every one.
struct Roster {
    signals: Arc<Signals>,
    /// Every user not yet seen to end, by number, with its slot.
    live: BTreeMap<NonZeroU32, Arc<Slot>>,
    /// The users in `vu_setup`.
    in_setup: BTreeSet<NonZeroU32>,
    /// The users that are free and hold no work.
    idle: BTreeSet<NonZeroU32>,
    /// How many users ended and kept their number, so their place stays
    /// empty for the rest of the run.
    retired: u64,
}

impl Roster {
    /// The slot of live user `id`.
    fn slot(&self, id: NonZeroU32) -> &Slot {
        self.live
            .get(&id)
            .expect("an idle user is live: its end takes it out of the idle users")
    }

    /// Tells every idle user to stop.
    fn stop_idle(&mut self) {
        for id in mem::take(&mut self.idle) {
            self.slot(id).stop();
        }
    }
}

impl Drop for Roster {
    fn drop(&mut self) {
        self.signals.stopped.store(true, Ordering::Release);
        for slot in self.live.values() {
            slot.stop();
        }
        // Nothing polls the run any more. The waker drops after the lock is
        // let go, since its own code can end a user's task, whose guard
        // takes the lock.
        self.signals.news.drop_waker();
    }
}

/// An arrival handed to a user or queued: its scheduled time and when it was
/// made.
#[derive(Clone, Copy)]
struct Work {
    scheduled: Instant,
    made: Instant,
}

/// One user's slot: how the run hands it work or tells it to stop.
#[derive(Default)]
struct Slot(Mutex<Post>);

#[derive(Default)]
struct Post {
    /// The arrival handed to the user, until the user takes it.
    work: Option<Work>,
    /// Whether the user must take no more work.
    stop: bool,
    /// The waker of the user's task, while it waits.
    waker: Option<Waker>,
}

impl Slot {
    /// The post, also after a thread panicked holding it: every change to
    /// it is a single assignment or take.
    fn post(&self) -> MutexGuard<'_, Post> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hands the user `work`.
    fn hand(&self, work: Work) {
        self.send(|post| post.work = Some(work));
    }

    /// Tells the user to stop.
    fn stop(&self) {
        self.send(|post| post.stop = true);
    }

    /// Changes the post, then wakes the user, outside the lock.
    fn send(&self, change: impl FnOnce(&mut Post)) {
        let waker = {
            let mut post = self.post();
            change(&mut post);
            post.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Waits for work, or `None` once the user is told to stop or `stopped`
    /// is set. A stop comes first. The waker is copied, and the one it
    /// replaces dropped, outside the lock.
    async fn next(&self, stopped: &AtomicBool) -> Option<Work> {
        poll_fn(|context| {
            let fresh = context.waker().clone();
            let old = {
                let mut post = self.post();
                if post.stop || stopped.load(Ordering::Acquire) {
                    return Poll::Ready(None);
                }
                if let Some(work) = post.work.take() {
                    return Poll::Ready(Some(work));
                }
                post.waker.replace(fresh)
            };
            drop(old);
            Poll::Pending
        })
        .await
    }
}

/// What a run and its users' tasks share.
#[derive(Default)]
struct Signals {
    /// Set once the run ends or is dropped, to stop every user.
    stopped: AtomicBool,
    /// The users' news since the run last looked, and the run's waker.
    news: Inbox<News>,
}

/// What a user's task tells the run. Each user sends at most one
/// `SetupEnded`, one `Free` for each iteration it was handed, and one
/// `Ended`, last, so the inbox holds at most three items for each user.
enum News {
    /// The user's `vu_setup` ended, as `failed` says.
    SetupEnded { id: NonZeroU32, failed: bool },
    /// The user's iteration ended, and its sink has the ending.
    Free { id: NonZeroU32 },
    /// The user's task ended, as far as it got.
    Ended(Ending),
}

/// Tells the run that a user's task ended, as it drops, whether the task
/// returned, panicked or was dropped. The user returned only if its task did
/// and the guard doesn't drop in an unwind, which after the task's last step
/// can only come from the user's session or sinks panicking as they drop.
struct Guard {
    ending: Ending,
    signals: Arc<Signals>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let mut ending = self.ending;
        ending.returned &= !thread::panicking();
        self.signals.news.post(News::Ended(ending));
    }
}

/// What a user's task owns. Fields drop in order, so the guard drops last,
/// after the user's sinks, also when the task is dropped before it runs.
struct Seat<E: HttpExecutor, T: Timer, S, N> {
    team: Arc<Team<E, T>>,
    slot: Arc<Slot>,
    steps: S,
    ends: N,
    guard: Guard,
}

impl<E: HttpExecutor, T: Timer, S: StepSink, N: IterationSink> Seat<E, T, S, N> {
    /// Runs a new user: its `vu_setup`, then each arrival it is handed, one
    /// at a time, until it is told to stop, then its `vu_teardown`. One
    /// whose run is already stopped runs none of them, and one whose
    /// `vu_setup` fails takes no arrival.
    async fn run(mut self) {
        let team = &*self.team;
        let shared = team.shared();
        let id = self.guard.ending.id;
        let signals = &*self.guard.signals;
        // Declared after the seat, so it drops before the guard.
        let mut user = User::new(id, team.executor.new_session());
        if !signals.stopped.load(Ordering::Acquire) {
            let setup = user.run_vu_setup(&shared, &mut self.steps).await;
            let failed = matches!(setup, HookEnd::Failed { .. });
            self.guard.ending.setup_failed = failed;
            signals.news.post(News::SetupEnded { id, failed });
            if !failed {
                while let Some(work) = self.slot.next(&signals.stopped).await {
                    let started = team.timer.now();
                    let vu = Vu {
                        id,
                        iteration: user.iterations(),
                    };
                    let end = user.run_iteration(&shared, &mut self.steps).await;
                    let arrival = Arrival {
                        scheduled: work.scheduled,
                        made: work.made,
                        started,
                    };
                    self.ends.arrived(vu, arrival, end);
                    signals.news.post(News::Free { id });
                    // One poll runs at most one iteration that never waits.
                    Yield::default().await;
                }
            }
            let teardown = user.run_vu_teardown(&shared, &mut self.steps).await;
            self.guard.ending.teardown_failed = matches!(teardown, HookEnd::Failed { .. });
        }
        self.guard.ending.returned = true;
    }
}
