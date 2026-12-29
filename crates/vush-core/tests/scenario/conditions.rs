//! `if` steps: which branch runs, the numbers and paths of steps in
//! branches, what a `when` reads and when it can't be judged, and the limits
//! and yields around a branch.

use vush_core::plan::Scalar;
use vush_core::runner::StepId;

use super::*;

/// The user names the plans here read. A runner from [`branching`] has a
/// `vu_setup` that extracts them, so the plan accepts reading them.
const NAMES: [&str; 9] = ["x", "z", "d", "t", "u", "flag", "seen", "none", "keep"];

/// A `GET /hook` that extracts each of `names`.
fn extracts(names: &[&str]) -> Step {
    with(get("/hook"), |r| {
        r.extract = names
            .iter()
            .map(|name| Extraction {
                var: (*name).to_owned(),
                source: ExtractSource::Header("X".to_owned()),
            })
            .collect();
    })
}

/// A runner of `steps` that may read every name in [`NAMES`], through its
/// `vu_setup`, and `scenario.currency`, through its `setup`. The runner
/// runs no hook.
fn branching(steps: Vec<Step>) -> ScenarioRunner {
    let mut found = scenario(steps);
    found.setup = vec![extracts(&["currency"])];
    found.vu_setup = vec![extracts(&NAMES)];
    ScenarioRunner::new(plan(None, vec![found]), 0).unwrap()
}

/// A comparison of the variable `var` names, such as `x` or `vu.id`.
fn when(var: &str, op: Comparison) -> Condition {
    Condition::Compare {
        var: var.parse().unwrap(),
        op,
    }
}

fn branch(when: Condition, then: Vec<Step>, otherwise: Vec<Step>) -> Step {
    Step::If(IfStep {
        when,
        then,
        otherwise,
    })
}

fn all(conditions: Vec<Condition>) -> Condition {
    Condition::All(conditions)
}

fn any(conditions: Vec<Condition>) -> Condition {
    Condition::Any(conditions)
}

fn not(condition: Condition) -> Condition {
    Condition::Not(Box::new(condition))
}

fn exists(present: bool) -> Comparison {
    Comparison::Exists(present)
}

/// `equals: text`, where `text` is a template.
fn equals(text: &str) -> Comparison {
    Comparison::Equals(Scalar::String(tpl(text)))
}

/// `not_equals: text`, where `text` is a template.
fn not_equals(text: &str) -> Comparison {
    Comparison::NotEquals(Scalar::String(tpl(text)))
}

/// `contains: text`, where `text` is a template.
fn has(text: &str) -> Comparison {
    Comparison::Contains(tpl(text))
}

/// `x equals "yes"`: it holds for [`yes`], and not for [`no`].
fn holds() -> Condition {
    when("x", equals("yes"))
}

/// A user whose `x` is `"yes"`.
fn yes() -> UserState<()> {
    user(&[("x", s("yes"))])
}

/// A user whose `x` is `"no"`.
fn no() -> UserState<()> {
    user(&[("x", s("no"))])
}

/// `step`, made optional.
fn optional(step: Step) -> Step {
    with(step, |r| r.required = false)
}

/// `count` replies of `200` that take no time.
fn oks(count: usize) -> Vec<Reply> {
    (0..count).map(|_| ok(200, Duration::ZERO)).collect()
}

/// A `200` with one header.
fn headed(name: &str, value: &str) -> Reply {
    answer(200, &[(name, value)], "")
}

/// User 1's second iteration.
const SECOND: Vu = Vu {
    id: NonZeroU32::MIN,
    iteration: 1,
};

/// What one iteration did.
struct Ran {
    /// Each request's path, in order.
    paths: Vec<String>,
    /// Each sleep the timer took.
    sleeps: Vec<Duration>,
    end: IterationEnd,
    reports: Vec<StepReport>,
}

/// Runs iteration `vu` of `runner` as `user`, with empty scopes, on a fake
/// that answers with `replies`.
fn iterate_as(
    runner: &ScenarioRunner,
    replies: Vec<Reply>,
    user: &mut UserState<()>,
    vu: Vu,
) -> Ran {
    let fake = Fake::new(replies);
    let timer = fake.timer();
    let empty = Variables::new();
    let scopes = Scopes {
        env: &empty,
        global: &empty,
        scenario: &empty,
    };
    let (end, reports) = run_as(runner, &fake, &timer, user, vu, scopes);
    Ran {
        paths: fake.paths(),
        sleeps: timer.sleeps(),
        end,
        reports,
    }
}

/// The same, in user 1's first iteration.
fn iterate(runner: &ScenarioRunner, replies: Vec<Reply>, user: &mut UserState<()>) -> Ran {
    iterate_as(runner, replies, user, FIRST)
}

/// Step number `index`, taken from the reports of a plan of `index + 1`
/// requests, since only a runner makes numbers.
fn number(index: usize) -> StepId {
    let steps = (0..=index).map(|_| get("/n")).collect();
    let fake = Fake::new(oks(index + 1));
    let (_, reports) = run(&runner(steps), &fake, &fake.timer());
    reports[index].step
}

#[test]
fn an_if_runs_then_or_else_and_moves_on() {
    let both = branching(vec![
        get("/a"),
        branch(holds(), vec![get("/t")], vec![get("/e")]),
        get("/z"),
    ]);
    let then_only = branching(vec![
        get("/a"),
        branch(holds(), vec![get("/t")], vec![]),
        get("/z"),
    ]);
    let rows = [
        (&both, yes(), vec!["/a", "/t", "/z"], vec![0, 2, 4]),
        (&both, no(), vec!["/a", "/e", "/z"], vec![0, 3, 4]),
        (&then_only, yes(), vec!["/a", "/t", "/z"], vec![0, 2, 3]),
        (&then_only, no(), vec!["/a", "/z"], vec![0, 3]),
    ];
    for (index, (runner, mut user, paths, numbers)) in rows.into_iter().enumerate() {
        let ran = iterate(runner, oks(3), &mut user);
        assert_eq!(ran.paths, paths, "row {index}");
        assert_eq!(ids(&ran.reports), numbers, "row {index}");
        assert_eq!(ran.end, IterationEnd::Completed, "row {index}");
    }
}

#[test]
fn steps_in_branches_are_numbered_and_found() {
    let minute = Duration::from_secs(60);
    let numbered = branching(vec![
        get("/a"),
        branch(
            holds(),
            vec![get("/b"), repeat(1, minute, vec![get("/c")])],
            vec![branch(holds(), vec![get("/d")], vec![get("/e")])],
        ),
        repeat(
            1,
            minute,
            vec![branch(
                when("x", equals("no")),
                vec![get("/f")],
                vec![get("/g")],
            )],
        ),
        get("/h"),
    ]);
    let ran = iterate(&numbered, oks(5), &mut yes());
    assert_eq!(ran.paths, ["/a", "/b", "/c", "/g", "/h"]);
    assert_eq!(ids(&ran.reports), [0, 2, 4, 11, 12]);
    assert_eq!(ran.end, IterationEnd::Completed);
    let path = |index| numbered.path(number(index)).map(|path| path.to_string());
    let rows = [
        (4, "scenarios[0].steps[1].if.then[1].repeat.steps[0]"),
        (11, "scenarios[0].steps[2].repeat.steps[0].if.else[0]"),
        (5, "scenarios[0].steps[1].if.else[0]"),
        (7, "scenarios[0].steps[1].if.else[0].if.else[0]"),
    ];
    for (index, want) in rows {
        assert_eq!(path(index).as_deref(), Some(want), "{index}");
    }
    assert_eq!(numbered.step(number(7)), Some(&get("/e")));
    // The fixture's one `setup` step is numbered after the 13 `steps`.
    assert_eq!(path(13).as_deref(), Some("scenarios[0].setup[0]"));
    // Its one `vu_setup` step is numbered after that, and is the last.
    assert_eq!(path(14).as_deref(), Some("scenarios[0].vu_setup[0]"));
    assert_eq!(numbered.step(number(14)), Some(&extracts(&NAMES)));
    assert_eq!(numbered.step(number(15)), None);
    assert_eq!(path(15), None);
    assert_eq!(
        format!("{numbered:?}"),
        "ScenarioRunner { scenario: 0, steps: 15 }"
    );
}

#[test]
fn a_when_reads_the_variables_as_they_are_then() {
    let steps = |login: Step| {
        vec![
            takes(login, "t", "x-t"),
            branch(when("t", exists(true)), vec![get("/yes")], vec![get("/no")]),
        ]
    };
    let replies = vec![headed("x-t", "1"), ok(200, Duration::ZERO)];
    let ran = iterate(&branching(steps(get("/login"))), replies, &mut user(&[]));
    assert_eq!(ran.paths, ["/login", "/yes"]);
    assert_eq!(ran.end, IterationEnd::Completed);

    let cleared = branching(steps(optional(get("/login"))));
    let replies = vec![ok(500, Duration::ZERO), ok(200, Duration::ZERO)];
    let ran = iterate(&cleared, replies, &mut user(&[("t", s("old"))]));
    assert_eq!(ran.paths, ["/login", "/no"]);
    assert_eq!(failures(&ran.reports), [Some(StepFailure::Status), None]);
    assert_eq!(ran.end, IterationEnd::Completed);
}

#[test]
fn a_branch_writes_what_steps_after_it_read() {
    let steps = vec![
        branch(holds(), vec![takes(get("/set"), "u", "x-u")], vec![]),
        branch(when("u", equals("v")), vec![get("/u")], vec![get("/not")]),
    ];
    let replies = vec![headed("x-u", "v"), ok(200, Duration::ZERO)];
    let ran = iterate(&branching(steps), replies, &mut yes());
    assert_eq!(ran.paths, ["/set", "/u"]);
    assert_eq!(ran.end, IterationEnd::Completed);
}

#[test]
fn each_round_judges_when_again() {
    let on = takes(get("/on"), "flag", "x-f");
    let off = optional(takes(get("/off"), "flag", "x-f"));
    let steps = vec![repeat(
        3,
        Duration::from_secs(60),
        vec![branch(when("flag", exists(false)), vec![on], vec![off])],
    )];
    let replies = vec![
        headed("x-f", "1"),
        ok(500, Duration::ZERO),
        headed("x-f", "1"),
    ];
    let ran = iterate(&branching(steps), replies, &mut user(&[]));
    assert_eq!(ran.paths, ["/on", "/off", "/on"]);
    assert_eq!(
        failures(&ran.reports),
        [None, Some(StepFailure::Status), None]
    );
    assert_eq!(ran.end, IterationEnd::Completed);
}

#[test]
fn the_next_iteration_sees_what_a_branch_wrote() {
    let runner = branching(vec![branch(
        when("seen", exists(false)),
        vec![takes(get("/first"), "seen", "x-s")],
        vec![get("/again")],
    )]);
    let mut one = user(&[]);
    let first = iterate_as(&runner, vec![headed("x-s", "1")], &mut one, FIRST);
    assert_eq!(first.paths, ["/first"]);
    assert_eq!(first.end, IterationEnd::Completed);
    let second = iterate_as(&runner, oks(1), &mut one, SECOND);
    assert_eq!(second.paths, ["/again"]);
    assert_eq!(second.end, IterationEnd::Completed);
}

#[test]
fn a_when_that_cant_be_judged_ends_the_iteration() {
    let unset = Some((1, StepFailure::UnsetVariable));
    let stored = [("keep", s("k")), ("x", s("v")), ("z", JsonValue::Null)];
    let conditions = [
        when("none", equals("v")),
        when("none", not_equals("v")),
        when("none", Comparison::Gt(JsonNumber::Int(4))),
        when("none", Comparison::Gte(JsonNumber::Int(4))),
        when("none", Comparison::Lt(JsonNumber::Int(4))),
        when("none", Comparison::Lte(JsonNumber::Int(4))),
        when("none", has("v")),
        when("x", equals("${none}")),
        when("x", not_equals("${none}")),
        when("x", has("${none}")),
        when("x", has("${z}")),
    ];
    for (index, condition) in conditions.into_iter().enumerate() {
        let steps = vec![
            get("/a"),
            branch(condition, vec![get("/t")], vec![get("/e")]),
            get("/z"),
        ];
        let mut held = user(&stored);
        let ran = iterate(&branching(steps), oks(3), &mut held);
        assert_eq!(ending(ran.end), unset, "case {index}");
        assert_eq!(ran.paths, ["/a"], "case {index}");
        assert_eq!(ids(&ran.reports), [0], "case {index}");
        assert_eq!(held.variables, vars(&stored), "case {index}");
    }

    let missing = || when("none", equals("v"));
    let looped = vec![repeat(
        2,
        Duration::from_secs(60),
        vec![branch(missing(), vec![get("/t")], vec![get("/e")])],
    )];
    let ran = iterate(&branching(looped), oks(2), &mut user(&stored));
    assert_eq!(ending(ran.end), unset);
    assert!(ran.paths.is_empty());

    let nested = vec![branch(
        holds(),
        vec![branch(missing(), vec![get("/t")], vec![])],
        vec![],
    )];
    let ran = iterate(&branching(nested), oks(1), &mut yes());
    assert_eq!(ending(ran.end), unset);
    assert!(ran.paths.is_empty());
}

#[test]
fn the_schema_guard_takes_else_when_missing() {
    let guard = all(vec![
        when("d", exists(true)),
        any(vec![
            when("d", Comparison::Gte(JsonNumber::Int(10))),
            when("scenario.currency", equals("USD")),
        ]),
        not(when(
            "vu.iteration",
            Comparison::Equals(Scalar::Number(JsonNumber::Int(0))),
        )),
    ]);
    let runner = branching(vec![branch(guard, vec![get("/note")], vec![get("/plain")])]);
    let twelve = || JsonValue::Number(JsonNumber::Int(12));
    let rows = [
        (None, SECOND, "/plain"),
        (Some(twelve()), SECOND, "/note"),
        (Some(twelve()), FIRST, "/plain"),
    ];
    for (index, (d, vu, path)) in rows.into_iter().enumerate() {
        let pairs: Vec<_> = d.into_iter().map(|d| ("d", d)).collect();
        let ran = iterate_as(&runner, oks(1), &mut user(&pairs), vu);
        assert_eq!(ran.paths, [path], "row {index}");
        assert_eq!(ran.end, IterationEnd::Completed, "row {index}");
    }
}

#[test]
fn an_if_due_at_the_limit_doesnt_start() {
    let secs = Duration::from_secs;
    let steps = vec![repeat(
        1,
        secs(10),
        vec![
            wait(secs(10)),
            branch(when("none", equals("v")), vec![get("/t")], vec![]),
        ],
    )];
    let ran = iterate(&branching(steps), vec![], &mut user(&[]));
    assert_eq!(ran.sleeps, [secs(10)]);
    assert!(ran.paths.is_empty());
    assert_eq!(ending(ran.end), Some((0, StepFailure::Deadline)));
}

#[test]
fn a_branch_keeps_to_the_limit_around_its_if() {
    let secs = Duration::from_secs;
    let steps = vec![repeat(
        1,
        secs(10),
        vec![branch(holds(), vec![wait(secs(20))], vec![])],
    )];
    let ran = iterate(&branching(steps), vec![], &mut yes());
    assert_eq!(ran.sleeps, [secs(10)]);
    assert_eq!(ending(ran.end), Some((0, StepFailure::Deadline)));

    let inner = repeat(
        1,
        secs(5),
        vec![branch(holds(), vec![wait(secs(10))], vec![])],
    );
    let steps = vec![repeat(
        1,
        secs(60),
        vec![branch(holds(), vec![inner], vec![])],
    )];
    let ran = iterate(&branching(steps), vec![], &mut yes());
    assert_eq!(ran.sleeps, [secs(5)]);
    assert_eq!(ending(ran.end), Some((2, StepFailure::Deadline)));

    let steps = vec![
        repeat(
            2,
            secs(10),
            vec![branch(holds(), vec![wait(secs(5))], vec![])],
        ),
        get("/after"),
    ];
    let ran = iterate(&branching(steps), oks(1), &mut yes());
    assert_eq!(ran.sleeps, [secs(5), secs(5)]);
    assert_eq!(ran.paths, ["/after"]);
    assert_eq!(ran.end, IterationEnd::Completed);
}

/// A request in a branch that ends past the limit around its `if` fails as
/// `deadline`, required or not, and the ending names the `repeat`.
#[test]
fn a_request_cut_short_in_a_branch_fails_as_deadline() {
    let secs = Duration::from_secs;
    for (index, slow) in [get("/slow"), optional(get("/slow"))]
        .into_iter()
        .enumerate()
    {
        let steps = vec![repeat(
            1,
            secs(10),
            vec![branch(holds(), vec![slow], vec![])],
        )];
        let ran = iterate(&branching(steps), vec![ok(200, secs(20))], &mut yes());
        assert_eq!(ran.paths, ["/slow"], "case {index}");
        assert_eq!(
            failures(&ran.reports),
            [Some(StepFailure::Deadline)],
            "case {index}"
        );
        assert_eq!(
            ending(ran.end),
            Some((0, StepFailure::Deadline)),
            "case {index}"
        );
    }
}

/// Both `repeat`s' deadlines have passed when the `wait` ends, so the ending
/// names the outer one (#0), not the one in the branch (#2).
#[test]
fn the_outermost_passed_repeat_is_named() {
    let secs = Duration::from_secs;
    let inner = repeat(1, secs(5), vec![wait(secs(10))]);
    let steps = vec![repeat(
        1,
        secs(5),
        vec![branch(holds(), vec![inner], vec![])],
    )];
    let ran = iterate(&branching(steps), vec![], &mut yes());
    assert_eq!(ran.sleeps, [secs(5)]);
    assert_eq!(ending(ran.end), Some((0, StepFailure::Deadline)));
}

#[test]
fn required_and_optional_failures_in_a_branch() {
    let steps = vec![branch(
        holds(),
        vec![optional(get("/bad")), get("/next")],
        vec![],
    )];
    let replies = vec![ok(500, Duration::ZERO), ok(200, Duration::ZERO)];
    let ran = iterate(&branching(steps), replies, &mut yes());
    assert_eq!(ran.paths, ["/bad", "/next"]);
    assert_eq!(failures(&ran.reports), [Some(StepFailure::Status), None]);
    assert_eq!(ran.end, IterationEnd::Completed);

    let steps = vec![branch(holds(), vec![get("/bad"), get("/never")], vec![])];
    let ran = iterate(&branching(steps), vec![ok(500, Duration::ZERO)], &mut yes());
    assert_eq!(ran.paths, ["/bad"]);
    assert_eq!(ending(ran.end), Some((1, StepFailure::Status)));
}

/// As `a_long_loop_yields_every_16_steps`: each round starts an `if` and its
/// `wait`, so the walk yields after every 8 rounds, counting the `repeat`.
#[test]
fn a_loop_of_ifs_yields_every_16_steps() {
    let looped = branching(vec![repeat(
        1000,
        Duration::from_secs(60),
        vec![branch(holds(), vec![wait(Duration::ZERO)], vec![])],
    )]);
    let fake = Fake::new(vec![]);
    let timer = fake.timer();
    let mut held = yes();
    let empty = Variables::new();
    let iteration = Iteration {
        vu: FIRST,
        user: &mut held,
        scopes: Scopes {
            env: &empty,
            global: &empty,
            scenario: &empty,
        },
    };
    let mut sink = |_: StepReport| {};
    let mut future = pin!(looped.run_iteration(&fake, &timer, iteration, &mut sink));
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut context = Context::from_waker(&waker);
    let mut notes = Vec::new();
    let end = loop {
        if let Poll::Ready(end) = future.as_mut().poll(&mut context) {
            break end;
        }
        notes.push(timer.sleeps().len());
        assert!(notes.len() <= 200, "the walk yields without end");
    };
    let want: Vec<usize> = (1..=125).map(|m| 8 * m - 1).collect();
    assert_eq!(notes, want);
    assert_eq!(wakes.0.load(Ordering::SeqCst), 125);
    assert_eq!(timer.sleeps().len(), 1000);
    assert_eq!(end, IterationEnd::Completed);
}

#[test]
fn ifs_nested_1000_deep_run_on_a_small_stack() {
    let (end, reported, segments, deep_whens) = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let present = || when("vu.id", exists(true));
            let mut steps = vec![get("/deep")];
            for _ in 0..1000 {
                steps = vec![branch(present(), steps, vec![])];
            }
            let deep = branching(steps);
            let ran = iterate(&deep, oks(1), &mut user(&[]));
            let segments = ran
                .reports
                .first()
                .and_then(|report| deep.path(report.step))
                .map(|path| path.segments().len());

            let mut nots = present();
            for _ in 0..1000 {
                nots = not(nots);
            }
            let mut mixed = present();
            for level in 0..128 {
                mixed = if level % 2 == 0 {
                    all(vec![mixed])
                } else {
                    any(vec![mixed])
                };
            }
            let deep_whens = [nots, mixed].map(|deep_when| {
                let runner = branching(vec![branch(
                    deep_when,
                    vec![get("/then")],
                    vec![get("/else")],
                )]);
                let ran = iterate(&runner, oks(1), &mut user(&[]));
                (ran.paths, ran.end)
            });
            (ran.end, ids(&ran.reports), segments, deep_whens)
        })
        .expect("the thread starts")
        .join()
        .expect("no stack overflow");
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(reported, [1000]);
    assert_eq!(segments, Some(3004));
    for (paths, end) in deep_whens {
        assert_eq!(paths, ["/then"]);
        assert_eq!(end, IterationEnd::Completed);
    }
}

/// An `if` comparing two stored objects, each held as text, judges them as
/// their trees: the same members in another order are equal, and a key
/// repeated in the response counts once, the last one.
#[test]
fn an_if_compares_two_stored_objects_as_today() {
    let int = |n| JsonValue::Number(JsonNumber::Int(n));
    let x = JsonValue::Object(vec![("a".to_owned(), int(1)), ("b".to_owned(), int(2))]);
    let take_y = extracting(
        get("/y"),
        "y",
        ExtractSource::JsonPath("$.y".parse().unwrap()),
    );
    let y = r#"{"y":{"b":2,"a":5,"a":1}}"#;
    for (op, path) in [(equals("${y}"), "/then"), (not_equals("${y}"), "/else")] {
        let runner = branching(vec![
            take_y.clone(),
            branch(when("x", op), vec![get("/then")], vec![get("/else")]),
        ]);
        let replies = vec![answer(200, &[], y), ok(200, Duration::ZERO)];
        let ran = iterate(&runner, replies, &mut user(&[("x", x.clone())]));
        assert_eq!(ran.paths, ["/y", path]);
        assert_eq!(ran.end, IterationEnd::Completed, "{path}");
    }
}

/// An `if` whose expected text embeds a stored list uses its stored text, in
/// the server's spelling, as a request does (decided after Codex's review of
/// P4.5): `[ 1.0 , 2E1 ]`, extracted, makes `cart=${x}` read
/// `cart=[1.0,2E1]`, not `cart=[1,20]`.
#[test]
fn an_ifs_text_embeds_a_stored_list_in_its_spelling() {
    let take_x = extracting(
        get("/x"),
        "x",
        ExtractSource::JsonPath("$.x".parse().unwrap()),
    );
    for (cart, path) in [("cart=[1.0,2E1]", "/then"), ("cart=[1,20]", "/else")] {
        let runner = branching(vec![
            take_x.clone(),
            branch(
                when("t", equals("cart=${x}")),
                vec![get("/then")],
                vec![get("/else")],
            ),
        ]);
        let replies = vec![
            answer(200, &[], r#"{"x": [ 1.0 , 2E1 ]}"#),
            ok(200, Duration::ZERO),
        ];
        let ran = iterate(&runner, replies, &mut user(&[("t", s(cart))]));
        assert_eq!(ran.paths, ["/x", path], "{cart}");
        assert_eq!(ran.end, IterationEnd::Completed, "{cart}");
    }
}

#[test]
fn no_condition_shows_a_value() {
    let runner = branching(vec![
        branch(
            when("x", equals("CANARY-v")),
            vec![get("/t")],
            vec![get("/e")],
        ),
        branch(when("none", equals("CANARY-m")), vec![get("/m")], vec![]),
    ]);
    let ran = iterate(&runner, oks(1), &mut user(&[("x", s("CANARY-x"))]));
    assert_eq!(ran.paths, ["/e"]);
    assert_eq!(
        ending(ran.end.clone()),
        Some((3, StepFailure::UnsetVariable))
    );
    let shown = format!("{:?} {:?} {runner:?}", ran.end, ran.reports);
    assert!(!shown.contains("CANARY"), "{shown}");
}
