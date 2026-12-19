//! `expect.body_contains`: how a step's body is judged after its status, and
//! the text it looks for, filled in before the request is sent.

use super::*;

/// `step`, which also checks that its body contains `text`.
fn contains(step: Step, text: &str) -> Step {
    with(step, |r| r.expect.body_contains = Some(tpl(text)))
}

/// A `GET /a` that checks that its body contains `text`.
fn looks_for(text: &str) -> Step {
    contains(get("/a"), text)
}

/// `step`, which also extracts `var` from the header `header`.
fn takes(step: Step, var: &str, header: &str) -> Step {
    with(step, |r| {
        r.extract.push(Extraction {
            var: var.to_owned(),
            source: ExtractSource::Header(header.to_owned()),
        });
    })
}

/// `step` with a retry of 2 attempts and a `backoff` between them.
fn twice(step: Step, backoff: Duration) -> Step {
    with(step, |r| {
        r.retry = Some(RetryPolicy {
            attempts: 2,
            backoff,
            allow_non_idempotent: false,
        });
    })
}

/// A runner of `steps` whose `vu_setup` extracts each of `names`, so a step
/// may read them. The runner runs no hook.
fn reading(names: &[&str], steps: Vec<Step>) -> ScenarioRunner {
    let hook = with(get("/hook"), |r| {
        r.extract = names
            .iter()
            .map(|name| Extraction {
                var: (*name).to_owned(),
                source: ExtractSource::Header("X".to_owned()),
            })
            .collect();
    });
    let mut found = scenario(steps);
    found.vu_setup = vec![hook];
    ScenarioRunner::new(plan(None, vec![found]), 0).unwrap()
}

/// Runs one iteration of `runner` as `user`, with empty scopes, on a fake
/// that answers with `replies` and a timer that adds `cost` to each sleep.
/// It gives the fake, to see what was sent, and how the iteration went.
fn run_on(
    runner: &ScenarioRunner,
    replies: Vec<Reply>,
    cost: Duration,
    user: &mut UserState<()>,
) -> (Fake, IterationEnd, Vec<StepReport>) {
    let fake = Fake::new(replies);
    let empty = Variables::new();
    let scopes = Scopes {
        env: &empty,
        global: &empty,
        scenario: &empty,
    };
    let timer = fake.costly_timer(cost);
    let (end, reports) = run_as(runner, &fake, &timer, user, FIRST, scopes);
    (fake, end, reports)
}

/// The same, with a timer that adds nothing.
fn run_user(
    runner: &ScenarioRunner,
    replies: Vec<Reply>,
    user: &mut UserState<()>,
) -> (Fake, IterationEnd, Vec<StepReport>) {
    run_on(runner, replies, Duration::ZERO, user)
}

/// How `runner`'s one required step, run once as `user` on `reply`, ends:
/// `None` when it passed. It checks that the iteration ends the same way.
fn judged_as(
    runner: &ScenarioRunner,
    reply: Reply,
    user: &mut UserState<()>,
) -> Option<StepFailure> {
    let (_, end, reports) = run_user(runner, vec![reply], user);
    assert_eq!(reports.len(), 1);
    let failure = reports[0].failure;
    assert_eq!(ending(end), failure.map(|failure| (0, failure)));
    failure
}

/// The same, for the one step `step` and a new user.
fn judged(step: Step, reply: Reply) -> Option<StepFailure> {
    judged_as(&runner(vec![step]), reply, &mut user(&[]))
}

#[test]
fn body_contains_passes_on_its_exact_bytes() {
    let body = r#"{"status":"ok"}"#;
    let rows = [
        ("ok", None),
        ("{\"", None),
        ("}", None),
        ("OK", Some(StepFailure::BodyContains)),
        ("", None),
    ];
    for (text, failure) in rows {
        assert_eq!(
            judged(looks_for(text), answer(200, &[], body)),
            failure,
            "{text}"
        );
    }
    let not_utf8 = shaped(200, &[0xff, b'o', b'k'], false, false);
    assert_eq!(judged(looks_for("ok"), not_utf8), None);
    let empty = || answer(200, &[], "");
    assert_eq!(judged(looks_for(""), empty()), None);
    assert_eq!(
        judged(looks_for("ok"), empty()),
        Some(StepFailure::BodyContains)
    );
}

#[test]
fn body_contains_reads_its_text_from_variables() {
    let five = JsonValue::Number(JsonNumber::Int(5));
    let rows = [
        ("${t}", ("t", s("abc")), "xabcx", None),
        ("n=${n}", ("n", five), "n=5", None),
        (
            "${t}",
            ("t", s("abd")),
            "xabcx",
            Some(StepFailure::BodyContains),
        ),
    ];
    for (text, (name, value), body, failure) in rows {
        let runner = reading(&[name], vec![looks_for(text)]);
        let reply = answer(200, &[], body);
        let mut user = user(&[(name, value)]);
        assert_eq!(
            judged_as(&runner, reply, &mut user),
            failure,
            "{text} on {body}"
        );
    }
}

#[test]
fn an_unset_name_in_expect_sends_nothing() {
    let rows = [
        ("${missing}", user(&[("etag", s("old"))])),
        ("${z}", user(&[("z", JsonValue::Null), ("etag", s("old"))])),
        ("x${z}", user(&[("z", JsonValue::Null), ("etag", s("old"))])),
    ];
    for (text, mut user) in rows {
        let step = takes(looks_for(text), "etag", "ETag");
        let runner = reading(&["missing", "z"], vec![step]);
        let (fake, end, reports) = run_user(&runner, vec![], &mut user);
        assert!(fake.requests().is_empty(), "{text}");
        assert_eq!(reports.len(), 1, "{text}");
        assert_eq!(reports[0].record, None, "{text}");
        assert_eq!(
            reports[0].failure,
            Some(StepFailure::UnsetVariable),
            "{text}"
        );
        assert_eq!(ending(end), Some((0, StepFailure::UnsetVariable)), "{text}");
        assert_eq!(user.variables.get("etag"), None, "{text}");
    }
}

#[test]
fn a_cut_body_is_searched_where_it_was_kept() {
    let rows = [
        ("abc", None),
        ("", None),
        ("xyz", Some(StepFailure::Truncated)),
    ];
    for (text, failure) in rows {
        let cut = shaped(200, b"abcdef", true, false);
        assert_eq!(judged(looks_for(text), cut), failure, "{text}");
    }
}

#[test]
fn a_cut_inside_a_character_is_judged_by_its_bytes() {
    let cut = &"aé".as_bytes()[..2];
    assert_eq!(cut, [b'a', 0xc3]);
    let rows = [("a", None), ("é", Some(StepFailure::Truncated))];
    for (text, failure) in rows {
        let reply = shaped(200, cut, true, false);
        assert_eq!(judged(looks_for(text), reply), failure, "{text}");
    }
}

#[test]
fn a_compressed_body_fails_body_contains() {
    for text in ["ok", ""] {
        let encoded = shaped(200, b"ok", false, true);
        assert_eq!(
            judged(looks_for(text), encoded),
            Some(StepFailure::BodyContains),
            "{text}"
        );
        let both = shaped(200, b"ok", true, true);
        assert_eq!(
            judged(looks_for(text), both),
            Some(StepFailure::Truncated),
            "{text}"
        );
    }
}

#[test]
fn checks_run_in_order() {
    assert_eq!(
        judged(looks_for("nope"), answer(500, &[], "ok")),
        Some(StepFailure::Status)
    );
    let step = takes(looks_for("nope"), "etag", "ETag");
    let mut user = user(&[("etag", s("old"))]);
    let reply = answer(200, &[("etag", "new")], "ok");
    let failure = judged_as(&runner(vec![step]), reply, &mut user);
    assert_eq!(failure, Some(StepFailure::BodyContains));
    assert_eq!(user.variables.get("etag"), None);
}

#[test]
fn only_the_last_attempt_is_judged() {
    let step = twice(looks_for("ok"), Duration::ZERO);
    let replies = vec![answer(503, &[], "ok"), answer(200, &[], "no")];
    let (_, end, reports) = run_user(&runner(vec![step]), replies, &mut user(&[]));
    assert_eq!(
        outcomes(&reports[0]),
        [
            Outcome::Response {
                status: 503,
                truncated: false,
            },
            Outcome::Response {
                status: 200,
                truncated: false,
            },
        ]
    );
    assert_eq!(failures(&reports), [Some(StepFailure::BodyContains)]);
    assert_eq!(ending(end), Some((0, StepFailure::BodyContains)));
}

#[test]
fn a_check_reads_the_variables_from_before_the_step() {
    let step = takes(looks_for("${t}"), "t", "X-Token");
    let rows = [
        ("old", None, Some(s("new"))),
        ("new", Some(StepFailure::BodyContains), None),
    ];
    for (body, failure, after) in rows {
        let mut user = user(&[("t", s("old"))]);
        let reply = answer(200, &[("x-token", "new")], body);
        let found = judged_as(&runner(vec![step.clone()]), reply, &mut user);
        assert_eq!(found, failure, "{body}");
        assert_eq!(user.variables.get("t"), after.as_ref(), "{body}");
    }
}

/// P3.2's `a_dropped_response_has_nothing_to_extract`: the step drops its
/// `503` for a retry, and the delay wakes past the `repeat`'s deadline, so
/// the step ends cut short with no response kept, though its status passed.
#[test]
fn a_dropped_response_fails_body_contains_as_deadline() {
    let secs = Duration::from_secs;
    for text in ["x", ""] {
        let step = with(twice(looks_for(text), secs(1)), |r| {
            r.expect.status = StatusMatch::OneOf(vec![503]);
        });
        let runner = runner(vec![repeat(1, secs(3), vec![step])]);
        let replies = vec![ok(503, secs(1))];
        let (_, end, reports) = run_on(&runner, replies, secs(5), &mut user(&[]));
        assert_eq!(
            outcomes(&reports[0]),
            [Outcome::Response {
                status: 503,
                truncated: false,
            }],
            "{text}"
        );
        assert_eq!(failures(&reports), [Some(StepFailure::Deadline)], "{text}");
        assert_eq!(ending(end), Some((0, StepFailure::Deadline)), "{text}");
    }
}

/// A `503` the step would retry, but whose `backoff` reaches the `repeat`'s
/// deadline, so the step keeps the response, waits to the deadline and
/// ends cut short. Its checks still judge it: one that would fail fails as
/// `deadline`, and one that passes stays passed.
#[test]
fn a_step_cut_short_with_its_response_is_judged_by_its_checks() {
    let secs = Duration::from_secs;
    let rows = [("ok", None), ("no", Some(StepFailure::Deadline))];
    for (text, failure) in rows {
        let step = with(twice(looks_for(text), secs(5)), |r| {
            r.expect.status = StatusMatch::OneOf(vec![503]);
        });
        let runner = runner(vec![repeat(1, secs(3), vec![step])]);
        let replies = vec![answer(503, &[], "ok")];
        let (fake, _, reports) = run_user(&runner, replies, &mut user(&[]));
        assert_eq!(fake.requests().len(), 1, "{text}");
        assert_eq!(failures(&reports), [failure], "{text}");
    }
}
