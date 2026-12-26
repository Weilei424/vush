//! A user: its number, its count of iterations and its own values.

use vush_core::plan::Scalar;

use super::*;

fn n(number: u32) -> NonZeroU32 {
    NonZeroU32::new(number).unwrap()
}

/// What a scenario's users share, with every scope `empty`.
fn shared<'a, E: HttpExecutor>(
    runner: &'a ScenarioRunner,
    executor: &'a E,
    timer: &'a FakeTimer,
    empty: &'a Variables,
) -> Shared<'a, E, FakeTimer> {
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
    assert_eq!(user.state().variables.get("token"), Some(&s("abc")));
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
    assert_eq!(user.state().variables.get("token"), Some(&s("CANARY-7f3a")));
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
        Some(&JsonValue::String("t3".to_owned()))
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
