//! `extract`: what a step takes from its response, and when the user's
//! variables are written and cleared.

use super::*;

/// `step`, which also extracts `var` from `source`.
fn extracting(step: Step, var: &str, source: ExtractSource) -> Step {
    with(step, |r| {
        r.extract.push(Extraction {
            var: var.to_owned(),
            source,
        });
    })
}

/// `step`, which also extracts `var` from the header `header`.
fn takes(step: Step, var: &str, header: &str) -> Step {
    extracting(step, var, ExtractSource::Header(header.to_owned()))
}

/// `step`, which also extracts `var` from `path` in the JSON body.
fn reads(step: Step, var: &str, path: &str) -> Step {
    extracting(step, var, ExtractSource::JsonPath(path.parse().unwrap()))
}

/// `step`, which also extracts `t` from `X-Token`.
fn takes_t(step: Step) -> Step {
    takes(step, "t", "X-Token")
}

fn optional(step: Step) -> Step {
    with(step, |r| r.required = false)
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

/// A `200` whose `X-Token` is `token`.
fn token(token: &str) -> Reply {
    answer(200, &[("x-token", token)], "")
}

/// `reply`, with its response changed by `change`.
fn altered(reply: Reply, change: impl FnOnce(&mut HttpResponse)) -> Reply {
    let Reply::Hop(mut hop) = reply else {
        panic!("not a hop");
    };
    change(hop.outcome.as_mut().expect("the hop has a response"));
    Reply::Hop(hop)
}

/// A `POST` to `/p` with the `json` body `members`, whose values are
/// templates.
fn post_json(members: &[(&str, &str)]) -> Step {
    with(get("/p"), |r| {
        r.method = "POST".parse().unwrap();
        r.body = Some(Body::Json(JsonTemplate::Object(
            members
                .iter()
                .map(|(key, value)| ((*key).to_owned(), JsonTemplate::String(tpl(value))))
                .collect(),
        )));
    })
}

/// Runs the iteration numbered `iteration` of user 1, whose state is `user`,
/// with empty scopes.
fn run_nth(
    runner: &ScenarioRunner,
    fake: &Fake,
    timer: &FakeTimer,
    user: &mut UserState<()>,
    iteration: u64,
) -> (IterationEnd, Vec<StepReport>) {
    let empty = Variables::new();
    run_as(
        runner,
        fake,
        timer,
        user,
        Vu { iteration, ..FIRST },
        Scopes {
            env: &empty,
            global: &empty,
            scenario: &empty,
        },
    )
}

/// The same, for the user's first iteration.
fn run_first(
    runner: &ScenarioRunner,
    fake: &Fake,
    timer: &FakeTimer,
    user: &mut UserState<()>,
) -> (IterationEnd, Vec<StepReport>) {
    run_nth(runner, fake, timer, user, 0)
}

/// The `Authorization` each request was sent with, in order.
fn authorizations(fake: &Fake) -> Vec<String> {
    fake.requests()
        .into_iter()
        .flat_map(|request| request.headers)
        .filter(|(name, _)| name == "Authorization")
        .map(|(_, value)| value)
        .collect()
}

#[test]
fn a_header_is_kept_for_later_steps() {
    let runner = runner(vec![takes_t(get("/login")), header_step("Bearer ${t}")]);
    let fake = Fake::new(vec![
        answer(200, &[("x-token", "first"), ("x-token", "second")], ""),
        ok(200, Duration::ZERO),
    ]);
    let mut user = user(&[("t", s("old"))]);
    let (end, reports) = run_first(&runner, &fake, &fake.timer(), &mut user);
    assert_eq!(failures(&reports), [None, None]);
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(authorizations(&fake), ["Bearer first"]);
    assert_eq!(user.variables.get("t"), Some(&s("first")));
}

#[test]
fn a_header_that_cant_be_kept_fails_the_step() {
    let runner = runner(vec![takes_t(get("/a"))]);
    let not_utf8 = vec![("x-token".to_owned(), vec![0xff])];
    let rows = [
        ("no such header", answer(200, &[("x-other", "a")], "")),
        ("not UTF-8", responded(200, not_utf8, "", Duration::ZERO)),
    ];
    for (case, reply) in rows {
        let fake = Fake::new(vec![reply]);
        let mut user = user(&[("t", s("old"))]);
        let (end, reports) = run_first(&runner, &fake, &fake.timer(), &mut user);
        assert_eq!(failures(&reports), [Some(StepFailure::Extract)], "{case}");
        assert!(reports[0].record.is_some(), "{case}");
        assert_eq!(ending(end), Some((0, StepFailure::Extract)), "{case}");
        assert_eq!(user.variables.get("t"), None, "{case}");
    }

    let fake = Fake::new(vec![token("")]);
    let mut user = user(&[("t", s("old"))]);
    let (end, reports) = run_first(&runner, &fake, &fake.timer(), &mut user);
    assert_eq!(failures(&reports), [None]);
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(user.variables.get("t"), Some(&s("")));
}

#[test]
fn a_header_at_the_size_limit_is_kept() {
    let mut found = scenario(vec![takes_t(get("/a"))]);
    found.limits.max_variable_size = ByteSize(4);
    let runner = ScenarioRunner::new(plan(None, vec![found]), 0).unwrap();
    let rows = [
        ("abcd", None, Some(s("abcd"))),
        ("abcde", Some(StepFailure::Extract), None),
    ];
    for (sent, failure, kept) in rows {
        let fake = Fake::new(vec![token(sent)]);
        let mut user = user(&[("t", s("old"))]);
        let (_, reports) = run_first(&runner, &fake, &fake.timer(), &mut user);
        assert_eq!(failures(&reports), [failure], "{sent}");
        assert_eq!(user.variables.get("t"), kept.as_ref(), "{sent}");
    }
}

#[test]
fn extractions_are_all_or_nothing() {
    let step = takes(takes(get("/a"), "a", "X-A"), "b", "X-B");
    let runner = runner(vec![step]);
    let fake = Fake::new(vec![answer(200, &[("x-a", "new")], "")]);
    let mut user = user(&[("a", s("old a")), ("b", s("old b"))]);
    let (_, reports) = run_first(&runner, &fake, &fake.timer(), &mut user);
    assert_eq!(failures(&reports), [Some(StepFailure::Extract)]);
    assert_eq!(user.variables.get("a"), None);
    assert_eq!(user.variables.get("b"), None);
}

#[test]
fn a_failed_step_clears_its_variables() {
    let rows = [
        (
            get("/a"),
            vec![answer(500, &[("x-token", "new")], "")],
            StepFailure::Status,
        ),
        (
            get("/a"),
            vec![fail(
                FailureKind::Timeout,
                FailureStage::Headers,
                Duration::ZERO,
            )],
            StepFailure::NoResponse,
        ),
        (header_step("${env.E}"), vec![], StepFailure::UnsetVariable),
        (get("/a"), vec![answer(200, &[], "")], StepFailure::Extract),
    ];
    for (step, replies, failure) in rows {
        let runner = runner(vec![optional(takes_t(step))]);
        let fake = Fake::new(replies);
        let mut user = user(&[("t", s("old"))]);
        let (end, reports) = run_first(&runner, &fake, &fake.timer(), &mut user);
        assert_eq!(failures(&reports), [Some(failure)]);
        assert_eq!(end, IterationEnd::Completed, "{failure}");
        assert_eq!(user.variables.get("t"), None, "{failure}");
    }

    let secs = Duration::from_secs;
    let runner = runner(vec![repeat(1, secs(10), vec![takes_t(get("/a"))])]);
    let fake = Fake::new(vec![fail(
        FailureKind::Timeout,
        FailureStage::Body,
        secs(10),
    )]);
    let mut user = user(&[("t", s("old"))]);
    let (end, reports) = run_first(&runner, &fake, &fake.timer(), &mut user);
    assert_eq!(failures(&reports), [Some(StepFailure::Deadline)]);
    assert_eq!(ending(end), Some((0, StepFailure::Deadline)));
    assert_eq!(user.variables.get("t"), None);
}

#[test]
fn a_step_that_never_started_changes_nothing() {
    let second = Duration::from_secs(1);
    let steps = vec![wait(second), takes_t(get("/a"))];
    let runner = runner(vec![repeat(1, second, steps)]);
    let fake = Fake::new(vec![]);
    let mut user = user(&[("t", s("old"))]);
    let (end, reports) = run_first(&runner, &fake, &fake.timer(), &mut user);
    assert!(reports.is_empty());
    assert_eq!(ending(end), Some((0, StepFailure::Deadline)));
    assert_eq!(user.variables.get("t"), Some(&s("old")));
}

#[test]
fn a_refresh_sends_the_old_token_and_keeps_the_new_one() {
    let runner = runner(vec![takes_t(header_step("${t}")), header_step("${t}")]);
    let fake = Fake::new(vec![token("new"), ok(200, Duration::ZERO)]);
    let (end, _) = run_first(&runner, &fake, &fake.timer(), &mut user(&[("t", s("old"))]));
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(authorizations(&fake), ["old", "new"]);
}

#[test]
fn only_the_last_attempt_is_read() {
    let runner = runner(vec![twice(takes_t(get("/a")), Duration::ZERO)]);
    let rows = [
        (
            "a token on the last attempt",
            token("second"),
            None,
            Some(s("second")),
        ),
        (
            "no token on the last attempt",
            answer(200, &[], ""),
            Some(StepFailure::Extract),
            None,
        ),
    ];
    for (label, last, failure, kept) in rows {
        let fake = Fake::new(vec![answer(503, &[("x-token", "first")], ""), last]);
        let mut user = user(&[("t", s("old"))]);
        let (_, reports) = run_first(&runner, &fake, &fake.timer(), &mut user);
        assert_eq!(outcomes(&reports[0]).len(), 2, "{label}");
        assert_eq!(failures(&reports), [failure], "{label}");
        assert_eq!(user.variables.get("t"), kept.as_ref(), "{label}");
    }
}

/// The step drops its accepted `503` for a retry, and its delay then wakes
/// past the loop's limit, so the step passes its status check with no
/// response left to read.
#[test]
fn a_dropped_response_has_nothing_to_extract() {
    let secs = Duration::from_secs;
    let step = with(twice(get("/a"), secs(1)), |r| {
        r.expect.status = StatusMatch::OneOf(vec![503]);
    });
    let rows = [
        (
            "a step that extracts",
            takes_t(step.clone()),
            Some(StepFailure::Deadline),
            None,
        ),
        ("a step that doesn't", step, None, Some(s("old"))),
    ];
    for (label, step, failure, kept) in rows {
        let runner = runner(vec![repeat(1, secs(3), vec![step])]);
        let fake = Fake::new(vec![ok(503, secs(1))]);
        let mut user = user(&[("t", s("old"))]);
        let (end, reports) = run_first(&runner, &fake, &fake.costly_timer(secs(5)), &mut user);
        assert_eq!(
            outcomes(&reports[0]),
            [Outcome::Response {
                status: 503,
                truncated: false,
            }],
            "{label}"
        );
        assert_eq!(failures(&reports), [failure], "{label}");
        assert_eq!(ending(end), Some((0, StepFailure::Deadline)), "{label}");
        assert_eq!(user.variables.get("t"), kept.as_ref(), "{label}");
    }
}

#[test]
fn a_variable_lasts_into_the_next_iteration() {
    let runner = runner(vec![header_step("${t}"), takes_t(get("/a"))]);
    let mut user = user(&[("t", s("old"))]);
    for (iteration, new, sent) in [(0, "one", "old"), (1, "two", "one")] {
        let fake = Fake::new(vec![ok(200, Duration::ZERO), token(new)]);
        let (end, _) = run_nth(&runner, &fake, &fake.timer(), &mut user, iteration);
        assert_eq!(end, IterationEnd::Completed);
        assert_eq!(authorizations(&fake), [sent]);
    }
    assert_eq!(user.variables.get("t"), Some(&s("two")));
}

#[test]
fn each_round_reads_the_newest_value() {
    let step = optional(takes_t(header_step("${t}")));
    let runner = runner(vec![repeat(3, Duration::from_secs(60), vec![step])]);
    let fake = Fake::new(vec![token("one"), ok(500, Duration::ZERO)]);
    let (end, reports) = run_first(&runner, &fake, &fake.timer(), &mut user(&[("t", s("old"))]));
    assert_eq!(authorizations(&fake), ["old", "one"]);
    assert_eq!(
        failures(&reports),
        [
            None,
            Some(StepFailure::Status),
            Some(StepFailure::UnsetVariable)
        ]
    );
    assert_eq!(end, IterationEnd::Completed);
}

#[test]
fn dropping_an_iteration_changes_no_variable() {
    let runner = runner(vec![get("/a"), takes_t(get("/b"))]);
    let fake = Fake::new(vec![ok(200, Duration::ZERO), Reply::Stall]);
    let timer = fake.timer();
    let mut user = user(&[("t", s("old"))]);
    let empty = Variables::new();
    let iteration = Iteration {
        vu: FIRST,
        user: &mut user,
        scopes: Scopes {
            env: &empty,
            global: &empty,
            scenario: &empty,
        },
    };
    let mut sink = |_: StepReport| {};
    let mut future = Box::pin(runner.run_iteration(&fake, &timer, iteration, &mut sink));
    let poll = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
    assert!(poll.is_pending());
    drop(future);
    assert_eq!(fake.paths(), ["/a", "/b"]);
    assert_eq!(user.variables.get("t"), Some(&s("old")));
}

#[test]
fn json_values_keep_their_type() {
    let names = ["s", "n", "b", "l", "o", "z"];
    let first = names.iter().fold(get("/a"), |step, name| {
        reads(step, name, &format!("$.{name}"))
    });
    let references = names.map(|name| format!("${{{name}}}"));
    let members: Vec<(&str, &str)> = names
        .into_iter()
        .zip(references.iter().map(String::as_str))
        .collect();
    let runner = runner(vec![first, post_json(&members), header_step("${z}")]);
    let body = r#"{"s":"a","n":7,"b":true,"l":[1],"o":{"k":1},"z":null}"#;
    let fake = Fake::new(vec![answer(200, &[], body), ok(200, Duration::ZERO)]);
    let (end, reports) = run_first(&runner, &fake, &fake.timer(), &mut user(&[("t", s("old"))]));

    let int = |value| JsonValue::Number(JsonNumber::Int(value));
    let sent = [
        ("s", s("a")),
        ("n", int(7)),
        ("b", JsonValue::Bool(true)),
        ("l", JsonValue::Array(vec![int(1)])),
        ("o", JsonValue::Object(vec![("k".to_owned(), int(1))])),
        ("z", JsonValue::Null),
    ];
    let sent = sent.map(|(key, value)| (key.to_owned(), value)).to_vec();
    let requests = fake.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].body,
        Some(HttpBody::Json(JsonValue::Object(sent)))
    );
    assert_eq!(
        failures(&reports),
        [None, None, Some(StepFailure::UnsetVariable)]
    );
    assert_eq!(ending(end), Some((2, StepFailure::UnsetVariable)));
}

#[test]
fn json_that_cant_be_extracted_fails_the_step() {
    let runner = runner(vec![reads(get("/a"), "t", "$.a")]);
    let rows: [(&str, &[u8]); 5] = [
        ("an empty body", b""),
        ("HTML", b"<html>"),
        ("a compressed body", &[0x1f, 0x8b]),
        ("a missing field", br#"{"b":1}"#),
        ("an integer over 64 bits", br#"{"a":18446744073709551616}"#),
    ];
    for (case, body) in rows {
        let reply = altered(answer(200, &[], ""), |r| r.body = body.to_vec());
        let fake = Fake::new(vec![reply]);
        let mut user = user(&[("t", s("old"))]);
        let (end, reports) = run_first(&runner, &fake, &fake.timer(), &mut user);
        assert_eq!(failures(&reports), [Some(StepFailure::Extract)], "{case}");
        assert!(reports[0].record.is_some(), "{case}");
        assert_eq!(ending(end), Some((0, StepFailure::Extract)), "{case}");
        assert_eq!(user.variables.get("t"), None, "{case}");
    }
}

#[test]
fn a_cut_body_is_truncated_for_json_only() {
    let json = |step| reads(step, "a", "$.a");
    let rows = [
        ("JSON", json(get("/a")), Some(StepFailure::Truncated)),
        ("a header", takes_t(get("/a")), None),
        (
            "a missing header, then JSON",
            json(takes(get("/a"), "x", "X-Missing")),
            Some(StepFailure::Extract),
        ),
        (
            "JSON, then a missing header",
            takes(json(get("/a")), "x", "X-Missing"),
            Some(StepFailure::Truncated),
        ),
    ];
    for (case, step, failure) in rows {
        let runner = runner(vec![step]);
        let reply = answer(200, &[("x-token", "new")], r#"{"a":1}"#);
        let fake = Fake::new(vec![altered(reply, |r| r.truncated = true)]);
        let (_, reports) = run_first(&runner, &fake, &fake.timer(), &mut user(&[("t", s("old"))]));
        assert_eq!(failures(&reports), [failure], "{case}");
    }
}

/// A body still in a content coding isn't JSON, even when its bytes parse
/// as JSON, so a JSON extraction from it fails as `extract` and clears its
/// variable. A header extraction doesn't care, and a cut body is still
/// `truncated` first.
#[test]
fn an_encoded_body_fails_json_extraction_only() {
    let json = |step| reads(step, "a", "$.a");
    let rows = [
        (
            "JSON",
            json(get("/a")),
            false,
            Some(StepFailure::Extract),
            None,
        ),
        (
            "a header",
            takes(get("/a"), "a", "X-Token"),
            false,
            None,
            Some(s("new")),
        ),
        (
            "JSON from a cut body",
            json(get("/a")),
            true,
            Some(StepFailure::Truncated),
            None,
        ),
    ];
    for (case, step, truncated, failure, kept) in rows {
        let runner = runner(vec![step]);
        let reply = answer(200, &[("x-token", "new")], r#"{"a":1}"#);
        let fake = Fake::new(vec![altered(reply, |r| {
            r.encoded = true;
            r.truncated = truncated;
        })]);
        let mut user = user(&[("a", s("old"))]);
        let (_, reports) = run_first(&runner, &fake, &fake.timer(), &mut user);
        assert_eq!(failures(&reports), [failure], "{case}");
        assert_eq!(user.variables.get("a"), kept.as_ref(), "{case}");
    }
}

#[test]
fn a_step_can_extract_from_both() {
    let first = reads(get("/a"), "a", "$.a");
    let first = reads(takes_t(first), "b", "$.b");
    let runner = runner(vec![first, header_step("${t} ${a} ${b}")]);
    let fake = Fake::new(vec![
        answer(
            200,
            &[("x-token", "header")],
            r#"{"b":"second","a":"first"}"#,
        ),
        ok(200, Duration::ZERO),
    ]);
    let (end, _) = run_first(&runner, &fake, &fake.timer(), &mut user(&[("t", s("old"))]));
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(authorizations(&fake), ["header first second"]);
}

#[test]
fn a_json_value_at_the_size_limit_is_kept() {
    let one = JsonValue::Object(vec![(
        "a".to_owned(),
        JsonValue::Number(JsonNumber::Int(1)),
    )]);
    // The scenario's limit is 8 bytes.
    let rows = [
        ("$", r#"{"a": 1}"#, None, Some(one)),
        ("$", r#"{"a": 10}"#, Some(StepFailure::Extract), None),
        ("$.s", r#"{"s": "abcdefgh"}"#, None, Some(s("abcdefgh"))),
        (
            "$.s",
            r#"{"s": "abcdefghi"}"#,
            Some(StepFailure::Extract),
            None,
        ),
    ];
    for (at, body, failure, kept) in rows {
        let mut found = scenario(vec![reads(get("/a"), "t", at)]);
        found.limits.max_variable_size = ByteSize(8);
        let runner = ScenarioRunner::new(plan(None, vec![found]), 0).unwrap();
        let fake = Fake::new(vec![answer(200, &[], body)]);
        let mut user = user(&[("t", s("old"))]);
        let (_, reports) = run_first(&runner, &fake, &fake.timer(), &mut user);
        assert_eq!(failures(&reports), [failure], "{body} at {at}");
        assert_eq!(user.variables.get("t"), kept.as_ref(), "{body} at {at}");
    }
}

#[test]
fn no_output_shows_a_response_value() {
    let body = r#"{"o":{"CANARY-key":"CANARY-value","on":true},"s":"CANARY-value","b":true}"#;
    let reply = || answer(200, &[("x-token", "CANARY-header")], body);
    let first = reads(takes_t(get("/a")), "o", "$.o");
    let first = reads(reads(first, "s", "$.s"), "b", "$.b");
    let second = with(post_json(&[("o", "${o}"), ("b", "${b}")]), |r| {
        r.target = RequestTarget::Url(tpl("http://127.0.0.1/${s}"));
        r.query = vec![("q".to_owned(), tpl("${o}"))];
        r.headers = vec![("X-All".to_owned(), tpl("${t} ${o} ${b}"))];
    });
    let last = reads(get("/a"), "x", "$.s.missing");
    let runner = runner(vec![first, second, last]);
    let fake = Fake::new(vec![reply(), reply(), reply()]);
    let mut user = user(&[("t", s("old"))]);
    let (end, reports) = run_first(&runner, &fake, &fake.timer(), &mut user);

    // The values were sent, so the output had them to show.
    assert_eq!(
        fake.requests()[1].headers[0].1,
        r#"CANARY-header {"CANARY-key":"CANARY-value","on":true} true"#
    );
    let text = format!(
        "{reports:?} {end:?} {:?} {:?}",
        user.variables,
        fake.requests()
    );
    assert!(!text.contains("CANARY"), "{text}");
    assert!(!text.contains("true"), "{text}");
    assert_eq!(ending(end), Some((2, StepFailure::Extract)));
}
