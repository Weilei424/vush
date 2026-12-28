//! A user: its number, its count of iterations and its own values.

use vush_core::plan::Scalar;

use super::*;

fn n(number: u32) -> NonZeroU32 {
    NonZeroU32::new(number).unwrap()
}

/// What a scenario's users share, with every scope `empty`.
fn shared<'a, E: HttpExecutor, T: Timer>(
    runner: &'a ScenarioRunner,
    executor: &'a E,
    timer: &'a T,
    empty: &'a Variables,
) -> Shared<'a, E, T> {
    Shared {
        runner,
        executor,
        timer,
        scopes: Scopes {
            env: empty,
            global: empty,
            scenario: empty,
        },
    }
}

/// Runs one iteration of `user`, and ignores its reports.
fn once<E: HttpExecutor>(
    user: &mut User<E::Session>,
    shared: &Shared<'_, E, FakeTimer>,
) -> IterationEnd {
    block_on(user.run_iteration(shared, &mut |_: StepReport| {}))
}

/// A first step that sends the token the last iteration extracted, if any,
/// and a second that logs in and extracts one.
fn token_steps(login: &str) -> Vec<Step> {
    vec![
        with(get("/use/${token}"), |r| r.required = false),
        takes(get(login), "token", "X-Token"),
    ]
}

/// A login's answer that holds `token`.
fn login(token: &str) -> Reply {
    answer(200, &[("X-Token", token)], "")
}

#[test]
fn each_iteration_reads_the_users_number_and_count() {
    let runner = runner(vec![get("/u${vu.id}/i${vu.iteration}")]);
    let fake = Fake::new((0..3).map(|_| ok(200, Duration::ZERO)).collect());
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    for _ in 0..3 {
        assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    }
    assert_eq!(fake.paths(), ["/u1/i0", "/u1/i1", "/u1/i2"]);
    assert_eq!(user.iterations(), 3);
    assert_eq!(user.id(), n(1));
}

#[test]
fn a_value_extracted_in_one_iteration_is_sent_in_the_next() {
    let runner = runner(token_steps("/login"));
    let fake = Fake::new(vec![login("abc"), ok(200, Duration::ZERO), login("abc")]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    once(&mut user, &shared);
    once(&mut user, &shared);
    assert_eq!(fake.paths(), ["/login", "/use/abc", "/login"]);
    assert_eq!(
        user.state().variables.get("token"),
        Some(Stored::Scalar(&s("abc")))
    );
}

#[test]
fn a_failed_iteration_still_counts() {
    let runner = runner(vec![get("/i${vu.iteration}")]);
    let fake = Fake::new(vec![ok(500, Duration::ZERO), ok(200, Duration::ZERO)]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    assert_eq!(
        ending(once(&mut user, &shared)),
        Some((0, StepFailure::Status))
    );
    assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    assert_eq!(fake.paths(), ["/i0", "/i1"]);
    assert_eq!(user.iterations(), 2);
}

#[test]
fn a_cancelled_iteration_still_counts() {
    let runner = runner(vec![get("/i${vu.iteration}")]);
    let fake = Fake::new(vec![Reply::Stall, ok(200, Duration::ZERO)]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let mut sink = |_: StepReport| {};
    let mut future = Box::pin(user.run_iteration(&shared, &mut sink));
    let poll = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
    assert!(poll.is_pending());
    drop(future);
    assert_eq!(user.iterations(), 1);
    assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    assert_eq!(fake.paths(), ["/i0", "/i1"]);
}

#[test]
fn two_users_on_one_executor_keep_their_own_values() {
    let runner = runner(token_steps("/login/${vu.id}"));
    let fake = Fake::new(vec![
        login("one"),
        login("two"),
        ok(200, Duration::ZERO),
        login("one"),
        ok(200, Duration::ZERO),
        login("two"),
    ]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut first = User::new(n(1), ());
    let mut second = User::new(n(2), ());
    for _ in 0..2 {
        once(&mut first, &shared);
        once(&mut second, &shared);
    }
    assert_eq!(
        fake.paths(),
        [
            "/login/1", "/login/2", "/use/one", "/login/1", "/use/two", "/login/2"
        ]
    );
}

#[test]
fn a_users_debug_shows_its_number_and_count_only() {
    let runner = runner(vec![takes(get("/login"), "token", "X-Token")]);
    let fake = Fake::new(vec![login("CANARY-7f3a")]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    once(&mut user, &shared);
    assert_eq!(
        user.state().variables.get("token"),
        Some(Stored::Scalar(&s("CANARY-7f3a")))
    );
    assert_eq!(format!("{user:?}"), "User { id: 1, iterations: 1 }");
}

/// An ending as the loop tests keep it: the user's number, the iteration and
/// the failed step, if any.
type Ended = (u32, u64, Option<(usize, StepFailure)>);

/// Runs `user`'s closed loop, ignores its step reports, and gives how it
/// ended and the iterations that did.
fn looped(
    user: &mut User<()>,
    shared: &Shared<'_, Fake, FakeTimer>,
    limit: Option<u64>,
    stop: &impl Stop,
) -> (LoopEnd, Vec<Ended>) {
    let mut ended = Vec::new();
    let end = block_on(user.run_closed(
        shared,
        limit.map(|limit| NonZeroU64::new(limit).unwrap()),
        stop,
        &mut |_: StepReport| {},
        &mut |vu: Vu, end| ended.push((vu.id.get(), vu.iteration, ending(end))),
    ));
    (end, ended)
}

#[test]
fn the_loop_runs_until_its_limit() {
    let runner = runner(vec![get("/u${vu.id}/i${vu.iteration}")]);
    let fake = Fake::new((0..3).map(|_| ok(200, Duration::ZERO)).collect());
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let (end, ended) = looped(&mut user, &shared, Some(3), &AtomicBool::new(false));
    assert_eq!(end, LoopEnd::Limit);
    assert_eq!(fake.paths(), ["/u1/i0", "/u1/i1", "/u1/i2"]);
    assert_eq!(ended, [(1, 0, None), (1, 1, None), (1, 2, None)]);
}

#[test]
fn failed_iterations_count_toward_the_limit() {
    let runner = runner(vec![get("/i${vu.iteration}")]);
    let fake = Fake::new(vec![ok(500, Duration::ZERO), ok(200, Duration::ZERO)]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let (end, ended) = looped(&mut user, &shared, Some(2), &AtomicBool::new(false));
    assert_eq!(end, LoopEnd::Limit);
    assert_eq!(
        ended,
        [(1, 0, Some((0, StepFailure::Status))), (1, 1, None)]
    );
}

#[test]
fn a_stop_before_the_start_runs_nothing() {
    let runner = runner(vec![get("/a")]);
    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let (end, ended) = looped(&mut user, &shared, None, &AtomicBool::new(true));
    assert_eq!(end, LoopEnd::Stopped);
    assert!(fake.paths().is_empty() && ended.is_empty());
    assert_eq!(user.iterations(), 0);
    // A closure is a stop too.
    let (end, ended) = looped(&mut user, &shared, None, &|| true);
    assert_eq!(end, LoopEnd::Stopped);
    assert!(fake.paths().is_empty() && ended.is_empty());
}

#[test]
fn a_stop_during_an_iteration_lets_it_finish() {
    let runner = runner(vec![get("/a${vu.iteration}"), get("/b${vu.iteration}")]);
    let fake = Fake::new((0..4).map(|_| ok(200, Duration::ZERO)).collect());
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let stop = AtomicBool::new(false);
    let mut reports = 0;
    let mut ended = Vec::new();
    let end = block_on(user.run_closed(
        &shared,
        None,
        &stop,
        &mut |_: StepReport| {
            reports += 1;
            // Iteration 1's first step.
            if reports == 3 {
                stop.store(true, Ordering::Release);
            }
        },
        &mut |_: Vu, end| ended.push(end),
    ));
    assert_eq!(end, LoopEnd::Stopped);
    assert_eq!(fake.paths(), ["/a0", "/b0", "/a1", "/b1"]);
    assert_eq!(ended.len(), 2);
}

#[test]
fn a_stop_set_by_ends_stops_before_the_next_iteration() {
    let runner = runner(vec![get("/a")]);
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let stop = AtomicBool::new(false);
    let mut ended = Vec::new();
    let end = block_on(user.run_closed(
        &shared,
        None,
        &stop,
        &mut |_: StepReport| {},
        &mut |_: Vu, end| {
            ended.push(end);
            stop.store(true, Ordering::Release);
        },
    ));
    assert_eq!(end, LoopEnd::Stopped);
    assert_eq!(ended.len(), 1);
}

#[test]
fn the_limit_wins_over_a_stop_at_the_same_check() {
    let runner = runner(vec![get("/a")]);
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let stop = AtomicBool::new(false);
    let end = block_on(user.run_closed(
        &shared,
        Some(NonZeroU64::MIN),
        &stop,
        &mut |_: StepReport| {},
        &mut |_: Vu, _| stop.store(true, Ordering::Release),
    ));
    assert_eq!(end, LoopEnd::Limit);
}

#[test]
fn the_limit_counts_iterations_run_before_the_loop() {
    let runner = runner(vec![get("/a")]);
    let fake = Fake::new((0..2).map(|_| ok(200, Duration::ZERO)).collect());
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    once(&mut user, &shared);
    once(&mut user, &shared);
    let (end, ended) = looped(&mut user, &shared, Some(2), &AtomicBool::new(false));
    assert_eq!(end, LoopEnd::Limit);
    assert_eq!(fake.paths().len(), 2);
    assert!(ended.is_empty());
}

#[test]
fn dropping_the_loop_mid_iteration_reports_no_ending() {
    let runner = runner(vec![get("/i${vu.iteration}")]);
    let fake = Fake::new(vec![Reply::Stall, ok(200, Duration::ZERO)]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let stop = AtomicBool::new(false);
    let mut sink = |_: StepReport| {};
    let mut ended = Vec::new();
    let mut ends = |_: Vu, end| ended.push(end);
    let mut future = Box::pin(user.run_closed(&shared, None, &stop, &mut sink, &mut ends));
    let poll = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
    assert!(poll.is_pending());
    drop(future);
    assert_eq!(user.iterations(), 1);
    assert!(ended.is_empty());
    // The next iteration runs as the one after the cancelled one.
    assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    assert_eq!(fake.paths(), ["/i0", "/i1"]);
}

#[test]
fn dropping_the_loop_at_its_yield_starts_nothing() {
    let runner = runner(vec![get("/i${vu.iteration}")]);
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let stop = AtomicBool::new(false);
    let mut sink = |_: StepReport| {};
    let mut ended = Vec::new();
    let mut ends = |_: Vu, end| ended.push(end);
    let mut future = Box::pin(user.run_closed(&shared, None, &stop, &mut sink, &mut ends));
    let poll = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
    assert!(poll.is_pending());
    drop(future);
    assert_eq!(user.iterations(), 1);
    assert_eq!(ended.len(), 1);
    assert_eq!(fake.paths(), ["/i0"]);
}

#[test]
fn each_poll_runs_at_most_one_iteration_that_never_waits() {
    // The first step needs a token that only the second extracts, so every
    // iteration fails at once and sends nothing.
    let runner = runner(vec![
        get("/${token}"),
        takes(get("/login"), "token", "X-Token"),
    ]);
    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let stop = AtomicBool::new(false);
    let mut context = Context::from_waker(Waker::noop());
    let mut sink = |_: StepReport| {};

    let mut user = User::new(n(1), ());
    let mut ends = |_: Vu, end| {
        assert_eq!(ending(end), Some((0, StepFailure::UnsetVariable)));
    };
    let mut pending = 0;
    {
        let mut future =
            pin!(user.run_closed(&shared, NonZeroU64::new(1000), &stop, &mut sink, &mut ends));
        let end = loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(end) => break end,
                Poll::Pending => pending += 1,
            }
            assert!(pending <= 1000);
        };
        assert_eq!(end, LoopEnd::Limit);
    }
    assert_eq!(pending, 1000);
    assert_eq!(user.iterations(), 1000);

    let mut user = User::new(n(2), ());
    let ended = AtomicUsize::new(0);
    let mut sink = |_: StepReport| {};
    let mut ends = |_: Vu, _| {
        ended.fetch_add(1, Ordering::Relaxed);
    };
    {
        let mut future = pin!(user.run_closed(&shared, None, &stop, &mut sink, &mut ends));
        for polls in 1..=3 {
            assert!(future.as_mut().poll(&mut context).is_pending());
            assert_eq!(ended.load(Ordering::Relaxed), polls);
        }
        stop.store(true, Ordering::Release);
        assert_eq!(
            future.as_mut().poll(&mut context),
            Poll::Ready(LoopEnd::Stopped)
        );
    }
    assert_eq!(user.iterations(), 3);
    assert_eq!(ended.load(Ordering::Relaxed), 3);
    assert!(fake.paths().is_empty());
}

#[test]
fn the_loop_future_is_send() {
    fn assert_send<T: Send>(_: &T) {}

    let runner = runner(vec![get("/a")]);
    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let stop = AtomicBool::new(false);
    let mut sink = |_: StepReport| {};
    let mut ends = |_: Vu, _| {};
    let future = user.run_closed(&shared, None, &stop, &mut sink, &mut ends);
    assert_send(&future);
}

/// An executor whose session is a counter. Each `send` records the value it
/// finds, adds 1 to it, and is answered by `fake`.
struct Counting {
    fake: Fake,
    seen: Mutex<Vec<u32>>,
}

impl Counting {
    fn new(replies: Vec<Reply>) -> Self {
        Self {
            fake: Fake::new(replies),
            seen: Mutex::new(Vec::new()),
        }
    }

    /// The session each `send` found, in order.
    fn seen(&self) -> Vec<u32> {
        self.seen.lock().unwrap().clone()
    }
}

impl HttpExecutor for Counting {
    type Session = u32;

    fn new_session(&self) -> u32 {
        0
    }

    async fn send(&self, session: &mut u32, request: &HttpRequest, deadline: Instant) -> HttpHop {
        self.seen.lock().unwrap().push(*session);
        *session += 1;
        self.fake.send(&mut (), request, deadline).await
    }

    fn follow(
        &self,
        request: &HttpRequest,
        response: &HttpResponse,
    ) -> Result<Option<HttpRequest>, Failure> {
        self.fake.follow(request, response)
    }
}

/// The first iteration logs in and extracts a token. Each later one needs
/// that token for a required request.
fn login_once_steps() -> Vec<Step> {
    vec![Step::If(IfStep {
        when: Condition::Compare {
            var: VarRef::VuIteration,
            op: Comparison::Equals(Scalar::Number(JsonNumber::Int(0))),
        },
        then: vec![takes(get("/login"), "token", "X-Token")],
        otherwise: vec![get("/use/${token}")],
    })]
}

#[test]
fn under_reset_a_value_from_one_iteration_is_gone_in_the_next() {
    let runner = runner_with(token_steps("/login"), StatePolicy::ResetEachIteration);
    let fake = Fake::new(vec![login("t1"), login("t2"), login("t3")]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    for _ in 0..3 {
        assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    }
    assert_eq!(fake.paths(), ["/login", "/login", "/login"]);
    // What the last iteration left is still there after it.
    assert_eq!(
        user.state().variables.get("token"),
        Some(Stored::Scalar(&JsonValue::String("t3".to_owned())))
    );
}

#[test]
fn under_reset_the_closed_loop_resets_too() {
    let runner = runner_with(token_steps("/login"), StatePolicy::ResetEachIteration);
    let fake = Fake::new(vec![login("t1"), login("t2")]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let (end, _) = looped(&mut user, &shared, Some(2), &AtomicBool::new(false));
    assert_eq!(end, LoopEnd::Limit);
    assert_eq!(fake.paths(), ["/login", "/login"]);
}

#[test]
fn under_reset_a_required_read_of_an_old_value_fails() {
    let runner = runner_with(login_once_steps(), StatePolicy::ResetEachIteration);
    let fake = Fake::new(vec![login("abc")]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    assert_eq!(
        ending(once(&mut user, &shared)),
        Some((2, StepFailure::UnsetVariable))
    );
    assert_eq!(fake.paths(), ["/login"]);
}

#[test]
fn under_persist_a_required_read_of_an_old_value_is_sent() {
    let runner = runner_with(login_once_steps(), StatePolicy::Persist);
    let fake = Fake::new(vec![login("abc"), ok(200, Duration::ZERO)]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    assert_eq!(fake.paths(), ["/login", "/use/abc"]);
}

/// The sessions three iterations of two requests find, and the session they
/// leave, from a user whose session starts at 5.
fn sessions_under(state: StatePolicy) -> (Vec<u32>, u32) {
    let runner = runner_with(vec![get("/a"), get("/b")], state);
    let counting = Counting::new((0..6).map(|_| ok(200, Duration::ZERO)).collect());
    let timer = counting.fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &counting, &timer, &empty);
    let mut user = User::new(n(1), 5);
    for _ in 0..3 {
        assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    }
    (counting.seen(), user.state().session)
}

#[test]
fn under_reset_each_iteration_starts_with_the_same_session() {
    let (seen, left) = sessions_under(StatePolicy::ResetEachIteration);
    assert_eq!(seen, [5, 6, 5, 6, 5, 6]);
    // The last iteration's two sends, not undone after it.
    assert_eq!(left, 7);
    let (seen, left) = sessions_under(StatePolicy::Persist);
    assert_eq!(seen, [5, 6, 7, 8, 9, 10]);
    assert_eq!(left, 11);
}

#[test]
fn under_reset_a_failed_iterations_changes_are_gone() {
    let mut steps = token_steps("/login");
    steps.push(get("/then"));
    let runner = runner_with(steps, StatePolicy::ResetEachIteration);
    let fake = Fake::new(vec![
        login("t1"),
        ok(500, Duration::ZERO),
        login("t2"),
        ok(200, Duration::ZERO),
    ]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    assert_eq!(
        ending(once(&mut user, &shared)),
        Some((2, StepFailure::Status))
    );
    assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    assert_eq!(fake.paths(), ["/login", "/then", "/login", "/then"]);
}

#[test]
fn under_reset_a_cancelled_iterations_changes_are_gone() {
    let runner = runner_with(vec![get("/a")], StatePolicy::ResetEachIteration);
    let counting = Counting::new(vec![Reply::Stall, ok(200, Duration::ZERO)]);
    let timer = counting.fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &counting, &timer, &empty);
    let mut user = User::new(n(1), 5);
    let mut sink = |_: StepReport| {};
    let mut future = Box::pin(user.run_iteration(&shared, &mut sink));
    let poll = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
    assert!(poll.is_pending());
    drop(future);
    assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    assert_eq!(counting.seen(), [5, 5]);
}

#[test]
fn vu_iteration_counts_on_under_reset() {
    let runner = runner_with(
        vec![get("/i${vu.iteration}")],
        StatePolicy::ResetEachIteration,
    );
    let fake = Fake::new((0..3).map(|_| ok(200, Duration::ZERO)).collect());
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    for _ in 0..3 {
        assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    }
    assert_eq!(fake.paths(), ["/i0", "/i1", "/i2"]);
}

/// Both scenarios are in one plan, so a runner that read another scenario's
/// `state` than its own would give both users the same one.
#[test]
fn each_user_follows_its_own_scenarios_state() {
    let persist = scenario(token_steps("/login/${vu.id}"));
    let mut reset = scenario(token_steps("/login/${vu.id}"));
    reset.name = "s1".to_owned();
    reset.state = StatePolicy::ResetEachIteration;
    let plan = plan(None, vec![persist, reset]);
    let persisting = ScenarioRunner::new(Arc::clone(&plan), 0).unwrap();
    let resetting = ScenarioRunner::new(plan, 1).unwrap();
    assert_eq!(
        (persisting.state(), resetting.state()),
        (StatePolicy::Persist, StatePolicy::ResetEachIteration)
    );
    let fake = Fake::new(vec![
        login("one"),
        login("two"),
        ok(200, Duration::ZERO),
        login("one"),
        login("two"),
    ]);
    let timer = fake.timer();
    let empty = Variables::new();
    let persisting = shared(&persisting, &fake, &timer, &empty);
    let resetting = shared(&resetting, &fake, &timer, &empty);
    let mut first = User::new(n(1), ());
    let mut second = User::new(n(2), ());
    for _ in 0..2 {
        once(&mut first, &persisting);
        once(&mut second, &resetting);
    }
    assert_eq!(
        fake.paths(),
        ["/login/1", "/login/2", "/use/one", "/login/1", "/login/2"]
    );
}

/// A scenario with per-user hooks around `steps`.
fn hooked(vu_setup: Vec<Step>, steps: Vec<Step>, vu_teardown: Vec<Step>) -> Scenario {
    let mut found = scenario(steps);
    found.vu_setup = vu_setup;
    found.vu_teardown = vu_teardown;
    found
}

fn runner_of(found: Scenario) -> ScenarioRunner {
    ScenarioRunner::new(plan(None, vec![found]), 0).unwrap()
}

/// Runs `user`'s `vu_setup`, and ignores its reports.
fn set_up<E: HttpExecutor, T: Timer>(
    user: &mut User<E::Session>,
    shared: &Shared<'_, E, T>,
) -> HookEnd {
    block_on(user.run_vu_setup(shared, &mut |_: StepReport| {}))
}

/// Runs `user`'s `vu_teardown`, and ignores its reports.
fn tear_down<E: HttpExecutor, T: Timer>(
    user: &mut User<E::Session>,
    shared: &Shared<'_, E, T>,
) -> HookEnd {
    block_on(user.run_vu_teardown(shared, &mut |_: StepReport| {}))
}

/// A step that logs in and extracts `token`.
fn logs_in() -> Step {
    takes(get("/login"), "token", "X-Token")
}

#[test]
fn vu_setup_values_reach_every_iteration() {
    let runner = runner_of(hooked(vec![logs_in()], vec![get("/use/${token}")], vec![]));
    let fake = Fake::new(vec![
        login("t1"),
        ok(200, Duration::ZERO),
        ok(200, Duration::ZERO),
    ]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    assert_eq!(set_up(&mut user, &shared), HookEnd::Completed);
    for _ in 0..2 {
        assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    }
    assert_eq!(fake.paths(), ["/login", "/use/t1", "/use/t1"]);
}

#[test]
fn vu_setup_session_changes_reach_every_iteration() {
    let runner = runner_of(hooked(vec![get("/a")], vec![get("/b")], vec![]));
    let counting = Counting::new((0..3).map(|_| ok(200, Duration::ZERO)).collect());
    let timer = counting.fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &counting, &timer, &empty);
    let mut user = User::new(n(1), 5);
    assert_eq!(set_up(&mut user, &shared), HookEnd::Completed);
    for _ in 0..2 {
        assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    }
    assert_eq!(counting.seen(), [5, 6, 7]);
}

#[test]
fn the_hooks_read_the_users_numbers() {
    let runner = runner_of(hooked(
        vec![get("/s${vu.id}-${vu.iteration}")],
        vec![get("/i${vu.iteration}")],
        vec![get("/t${vu.id}-${vu.iteration}")],
    ));
    let fake = Fake::new((0..5).map(|_| ok(200, Duration::ZERO)).collect());
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(7), ());
    assert_eq!(set_up(&mut user, &shared), HookEnd::Completed);
    for _ in 0..3 {
        assert_eq!(once(&mut user, &shared), IterationEnd::Completed);
    }
    assert_eq!(tear_down(&mut user, &shared), HookEnd::Completed);
    assert_eq!(fake.paths(), ["/s7-0", "/i0", "/i1", "/i2", "/t7-3"]);
    assert_eq!(user.iterations(), 3);
}

#[test]
fn vu_teardown_reads_what_the_last_iteration_left_under_reset() {
    let mut found = hooked(
        vec![],
        vec![takes(get("/next"), "n", "X-N")],
        vec![get("/bye/${n}")],
    );
    found.state = StatePolicy::ResetEachIteration;
    let runner = runner_of(found);
    let takes_n = |n| answer(200, &[("X-N", n)], "");
    let counting = Counting::new(vec![
        takes_n("n1"),
        takes_n("n2"),
        takes_n("n3"),
        ok(200, Duration::ZERO),
    ]);
    let timer = counting.fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &counting, &timer, &empty);
    let mut user = User::new(n(1), 5);
    assert_eq!(set_up(&mut user, &shared), HookEnd::Completed);
    let end = block_on(user.run_closed(
        &shared,
        NonZeroU64::new(3),
        &AtomicBool::new(false),
        &mut |_: StepReport| {},
        &mut |_: Vu, _| {},
    ));
    assert_eq!(end, LoopEnd::Limit);
    assert_eq!(tear_down(&mut user, &shared), HookEnd::Completed);
    assert_eq!(
        counting.fake.paths(),
        ["/next", "/next", "/next", "/bye/n3"]
    );
    // Each iteration starts from the same session, and the teardown finds
    // the one the last iteration left.
    assert_eq!(counting.seen(), [5, 5, 5, 6]);
}

#[test]
fn under_reset_every_iteration_starts_from_the_state_after_vu_setup() {
    let mut found = hooked(
        vec![logs_in()],
        vec![
            get("/use/${token}"),
            takes(get("/next"), "token", "X-Token"),
        ],
        vec![],
    );
    found.state = StatePolicy::ResetEachIteration;
    let runner = runner_of(found);
    let fake = Fake::new(vec![
        login("t1"),
        ok(200, Duration::ZERO),
        login("t2"),
        ok(200, Duration::ZERO),
        login("t3"),
        ok(200, Duration::ZERO),
        login("t4"),
    ]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    assert_eq!(set_up(&mut user, &shared), HookEnd::Completed);
    let (end, _) = looped(&mut user, &shared, Some(3), &AtomicBool::new(false));
    assert_eq!(end, LoopEnd::Limit);
    assert_eq!(
        fake.paths(),
        [
            "/login", "/use/t1", "/next", "/use/t1", "/next", "/use/t1", "/next"
        ]
    );
}

#[test]
fn a_failed_vu_setup_ends_failed() {
    let runner = runner_of(hooked(vec![get("/login")], vec![get("/a")], vec![]));
    let fake = Fake::new(vec![ok(500, Duration::ZERO)]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let end = set_up(&mut user, &shared);
    let HookEnd::Failed { step, failure } = end else {
        panic!("{end:?}");
    };
    assert_eq!(failure, StepFailure::Status);
    assert_eq!(
        runner.path(step).map(|path| path.to_string()).as_deref(),
        Some("scenarios[0].vu_setup[0]")
    );
}

#[test]
fn an_optional_failure_in_vu_setup_still_completes() {
    let optional = with(get("/login"), |r| r.required = false);
    let runner = runner_of(hooked(vec![optional], vec![get("/a")], vec![]));
    let fake = Fake::new(vec![ok(500, Duration::ZERO)]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    assert_eq!(set_up(&mut user, &shared), HookEnd::Completed);
    assert_eq!(fake.paths(), ["/login"]);
}

#[test]
fn vu_setup_keeps_to_hook_timeout() {
    let second = Duration::from_secs(1);
    let mut found = hooked(vec![wait(5 * second)], vec![get("/a")], vec![]);
    found.limits.hook_timeout = second;
    let runner = runner_of(found);
    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let before = timer.now();
    let end = set_up(&mut user, &shared);
    assert!(
        matches!(
            end,
            HookEnd::Failed {
                failure: StepFailure::Deadline,
                ..
            }
        ),
        "{end:?}"
    );
    assert_eq!(timer.now() - before, second);
}

#[test]
fn a_teardown_after_a_failed_setup_reads_what_the_setup_left() {
    let guarded = Step::If(IfStep {
        when: Condition::Compare {
            var: "token".parse().unwrap(),
            op: Comparison::Exists(true),
        },
        then: vec![get("/bye/${token}")],
        otherwise: vec![],
    });
    let unset = Some(StepFailure::UnsetVariable);
    let rows = [
        (get("/bye/${token}"), unset, vec!["/login"]),
        (guarded, None, vec!["/login"]),
        (get("/t${vu.iteration}"), None, vec!["/login", "/t0"]),
    ];
    for (index, (teardown, want, paths)) in rows.into_iter().enumerate() {
        let runner = runner_of(hooked(vec![logs_in()], vec![get("/a")], vec![teardown]));
        let fake = Fake::new(vec![ok(500, Duration::ZERO), ok(200, Duration::ZERO)]);
        let timer = fake.timer();
        let empty = Variables::new();
        let shared = shared(&runner, &fake, &timer, &empty);
        let mut user = User::new(n(1), ());
        assert_ne!(
            set_up(&mut user, &shared),
            HookEnd::Completed,
            "row {index}"
        );
        let failure = match tear_down(&mut user, &shared) {
            HookEnd::Completed => None,
            HookEnd::Failed { failure, .. } => Some(failure),
        };
        assert_eq!(failure, want, "row {index}");
        assert_eq!(fake.paths(), paths, "row {index}");
    }
}

/// Dropping a user's hook drops the step it is in, which then extracts
/// nothing, but what the executor already changed in the session stays, as a
/// response's cookies do once its head has arrived. `Counting` changes the
/// session as `send` starts.
#[test]
fn a_cancelled_vu_setup_keeps_its_session_changes_and_sets_no_variable() {
    let guarded = Step::If(IfStep {
        when: Condition::Compare {
            var: "token".parse().unwrap(),
            op: Comparison::Exists(true),
        },
        then: vec![get("/had")],
        otherwise: vec![get("/bye")],
    });
    let runner = runner_of(hooked(vec![logs_in()], vec![get("/a")], vec![guarded]));
    let counting = Counting::new(vec![Reply::Stall, ok(200, Duration::ZERO)]);
    let timer = counting.fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &counting, &timer, &empty);
    let mut user = User::new(n(1), 5);
    let mut sink = |_: StepReport| {};
    let mut future = Box::pin(user.run_vu_setup(&shared, &mut sink));
    let poll = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
    assert!(poll.is_pending());
    drop(future);
    assert_eq!(tear_down(&mut user, &shared), HookEnd::Completed);
    assert_eq!(counting.fake.paths(), ["/login", "/bye"]);
    assert_eq!(counting.seen(), [5, 6]);
}

#[test]
fn empty_hooks_complete_at_once() {
    let runner = runner(vec![get("/a")]);
    let fake = Fake::new(vec![]);
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &NoClock, &empty);
    let mut user = User::new(n(1), ());
    let mut reports = Vec::new();
    let mut sink = |report: StepReport| reports.push(report);
    assert_eq!(
        block_on(user.run_vu_setup(&shared, &mut sink)),
        HookEnd::Completed
    );
    assert_eq!(
        block_on(user.run_vu_teardown(&shared, &mut sink)),
        HookEnd::Completed
    );
    assert!(reports.is_empty());
    assert!(fake.paths().is_empty());
    assert_eq!(user.iterations(), 0);
}

#[test]
fn hook_steps_are_numbered_after_the_teardown() {
    let mut found = hooked(
        vec![get("/vs")],
        vec![get("/a"), get("/b")],
        vec![get("/vt")],
    );
    found.setup = vec![get("/s")];
    found.teardown = vec![get("/t")];
    let runner = runner_of(found);
    let fake = Fake::new((0..2).map(|_| ok(200, Duration::ZERO)).collect());
    let timer = fake.timer();
    let empty = Variables::new();
    let shared = shared(&runner, &fake, &timer, &empty);
    let mut user = User::new(n(1), ());
    let mut reports = Vec::new();
    let mut sink = |report: StepReport| reports.push(report);
    block_on(user.run_vu_setup(&shared, &mut sink));
    block_on(user.run_vu_teardown(&shared, &mut sink));
    assert_eq!(ids(&reports), [4, 5]);
    let path = |id| runner.path(id).map(|path| path.to_string());
    assert_eq!(
        path(reports[0].step).as_deref(),
        Some("scenarios[0].vu_setup[0]")
    );
    assert_eq!(
        path(reports[1].step).as_deref(),
        Some("scenarios[0].vu_teardown[0]")
    );
    // A number past the last: only a runner with more steps can make one.
    let longer = runner_of(scenario((0..7).map(|_| get("/a")).collect()));
    let fake = Fake::new((0..7).map(|_| ok(200, Duration::ZERO)).collect());
    let (_, ran) = run(&longer, &fake, &fake.timer());
    assert_eq!(ran[6].step.index(), 6);
    assert_eq!(runner.path(ran[6].step), None);
    assert_eq!(
        format!("{runner:?}"),
        "ScenarioRunner { scenario: 0, steps: 6 }"
    );
}
