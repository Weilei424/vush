//! A user: its number, its count of iterations and its own values.

use super::*;

fn n(number: u32) -> NonZeroU32 {
    NonZeroU32::new(number).unwrap()
}

/// What a scenario's users share, with every scope `empty`.
fn shared<'a>(
    runner: &'a ScenarioRunner,
    fake: &'a Fake,
    timer: &'a FakeTimer,
    empty: &'a Variables,
) -> Shared<'a, Fake, FakeTimer> {
    Shared {
        runner,
        executor: fake,
        timer,
        scopes: Scopes {
            env: empty,
            global: empty,
            scenario: empty,
        },
    }
}

/// Runs one iteration of `user`, and ignores its reports.
fn once(user: &mut User<()>, shared: &Shared<'_, Fake, FakeTimer>) -> IterationEnd {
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
