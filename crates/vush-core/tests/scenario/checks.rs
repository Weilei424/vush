//! `expect.body_contains` and `expect.json`: how a step's body is judged
//! after its status, and the values its checks expect, filled in before the
//! request is sent.

use vush_core::plan::Scalar;

use super::*;

/// `step`, which also checks that its body contains `text`.
fn contains(step: Step, text: &str) -> Step {
    with(step, |r| r.expect.body_contains = Some(tpl(text)))
}

/// A `GET /a` that checks that its body contains `text`.
fn looks_for(text: &str) -> Step {
    contains(get("/a"), text)
}

/// A runner of `steps` whose `vu_setup` extracts each of `names`, so a step
/// may read them. The runner runs no hook.
fn reading(names: &[&str], steps: Vec<Step>) -> ScenarioRunner {
    reading_within(names, ResourceLimits::default().max_variable_size, steps)
}

/// The same, with the scenario's `max_variable_size` at `limit`.
fn reading_within(names: &[&str], limit: ByteSize, steps: Vec<Step>) -> ScenarioRunner {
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
    found.limits.max_variable_size = limit;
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

/// The body most JSON checks here read.
const BODY: &str = r#"{"n":5,"s":"5","b":true,"z":null,"o":{"a":1,"b":2}}"#;

/// A `200` whose body is `body`.
fn body(body: &str) -> Reply {
    answer(200, &[], body)
}

/// `step`, which also checks the value at `path` in its JSON body with `op`.
fn checking(step: Step, path: &str, op: Comparison) -> Step {
    with(step, |r| {
        r.expect.json.push(JsonAssertion {
            path: path.parse().unwrap(),
            op,
        });
    })
}

/// A `GET /a` that checks the value at `path` in its JSON body with `op`.
fn json_check(path: &str, op: Comparison) -> Step {
    checking(get("/a"), path, op)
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

/// `equals: number`.
fn equals_number(number: JsonNumber) -> Comparison {
    Comparison::Equals(Scalar::Number(number))
}

fn int(n: i64) -> JsonValue {
    JsonValue::Number(JsonNumber::Int(n))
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
        assert_eq!(
            user.variables.get("t"),
            after.as_ref().map(Stored::Scalar),
            "{body}"
        );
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

#[test]
fn json_checks_judge_each_body_state() {
    let there = || json_check("$.n", Comparison::Exists(true));
    let absent = || json_check("$.x", Comparison::Exists(false));
    assert_eq!(judged(there(), body(BODY)), None);
    assert_eq!(judged(absent(), body(BODY)), None);
    // `$.n`'s value came before the cut.
    let kept = &BODY.as_bytes()[..10];
    assert_eq!(kept, br#"{"n":5,"s""#);
    let rows = [
        ("a cut body", kept, true, false, StepFailure::Truncated),
        (
            "a compressed body",
            BODY.as_bytes(),
            false,
            true,
            StepFailure::Json,
        ),
        (
            "a compressed, cut body",
            kept,
            true,
            true,
            StepFailure::Truncated,
        ),
    ];
    for (case, bytes, truncated, encoded, failure) in rows {
        for step in [there(), absent()] {
            let reply = shaped(200, bytes, truncated, encoded);
            assert_eq!(judged(step, reply), Some(failure), "{case}");
        }
    }
    let nested = format!("{}{}", "[".repeat(129), "]".repeat(129));
    let rows = [
        ("HTML", "<html>"),
        ("an empty body", ""),
        ("129 nested lists", nested.as_str()),
    ];
    for (case, text) in rows {
        for step in [there(), absent()] {
            assert_eq!(judged(step, body(text)), Some(StepFailure::Json), "{case}");
        }
    }
}

#[test]
fn a_byte_order_mark_is_skipped() {
    let step = json_check("$.n", equals_number(JsonNumber::Int(5)));
    assert_eq!(judged(step, body("\u{feff}{\"n\":5}")), None);
}

#[test]
fn fractions_are_read_as_the_nearest_f64() {
    let reply = || body(r#"{"f":0.1,"g":1e-400}"#);
    let rows = [
        ("$.f", equals_number(JsonNumber::Float(0.1)), None),
        ("$.g", equals_number(JsonNumber::Int(0)), None),
        (
            "$.g",
            Comparison::Gt(JsonNumber::Int(0)),
            Some(StepFailure::Json),
        ),
    ];
    for (row, (path, op, failure)) in rows.into_iter().enumerate() {
        assert_eq!(judged(json_check(path, op), reply()), failure, "row {row}");
    }
}

/// Codex's first review of P3.3. Rust's parser misreads an exponent past
/// about 655,360, so `0.`, 699,999 zeros and `1e700000`, which is exactly
/// 1, read as 0: `equals: 1` failed and `equals: 0` passed. It is read as
/// the nearest `f64` now, however many digits it has.
#[test]
fn a_long_number_is_read_as_its_nearest_f64() {
    let text = format!(r#"{{"n":0.{}1e700000}}"#, "0".repeat(699_999));
    let rows = [
        (JsonNumber::Int(1), None),
        (JsonNumber::Int(0), Some(StepFailure::Json)),
    ];
    for (number, failure) in rows {
        let step = json_check("$.n", equals_number(number));
        assert_eq!(judged(step, body(&text)), failure, "{number:?}");
    }
}

#[test]
fn a_string_is_compared_after_its_escapes_are_read() {
    let reply = || body(r#"{"e":"\u0041\/"}"#);
    assert_eq!(judged(json_check("$.e", equals("A/")), reply()), None);
    assert_eq!(
        judged(json_check("$.e", equals("a/")), reply()),
        Some(StepFailure::Json)
    );
}

#[test]
fn json_checks_run_in_order_after_body_contains() {
    let step = checking(looks_for("nope"), "$.n", equals_number(JsonNumber::Int(6)));
    assert_eq!(judged(step, body(BODY)), Some(StepFailure::BodyContains));

    let first = json_check("$.n", equals_number(JsonNumber::Int(5)));
    let step = checking(first, "$.s", equals_number(JsonNumber::Int(5)));
    let step = takes(step, "etag", "ETag");
    let rows = [
        (BODY, Some(StepFailure::Json), None),
        (r#"{"n":5,"s":5}"#, None, Some(s("new"))),
    ];
    for (text, failure, after) in rows {
        let mut user = user(&[("etag", s("old"))]);
        let reply = answer(200, &[("etag", "new")], text);
        let found = judged_as(&runner(vec![step.clone()]), reply, &mut user);
        assert_eq!(found, failure, "{text}");
        assert_eq!(
            user.variables.get("etag"),
            after.as_ref().map(Stored::Scalar),
            "{text}"
        );
    }
}

#[test]
fn a_whole_reference_keeps_its_type() {
    let json = Some(StepFailure::Json);
    let rows = [
        ("$.n", equals("${n}"), None),
        ("$.n", not_equals("${n}"), json),
        ("$.s", equals("${n}"), json),
        ("$.s", not_equals("${n}"), None),
        ("$.s", equals("${t}"), None),
        ("$.n", equals("${t}"), json),
        ("$.b", equals("${b}"), None),
        ("$.b", not_equals("${b}"), json),
        ("$.z", equals("${z}"), None),
        ("$.z", not_equals("${z}"), json),
        ("$.s", equals("${z}"), json),
        ("$.s", has("${n}"), None),
        ("$.s", equals("x${n}"), json),
        ("$.s", not_equals("x${n}"), None),
    ];
    let names = ["n", "t", "b", "z"];
    for (row, (path, op, failure)) in rows.into_iter().enumerate() {
        let runner = reading(&names, vec![json_check(path, op)]);
        let mut user = user(&[
            ("n", int(5)),
            ("t", s("5")),
            ("b", JsonValue::Bool(true)),
            ("z", JsonValue::Null),
        ]);
        assert_eq!(
            judged_as(&runner, body(BODY), &mut user),
            failure,
            "row {row}"
        );
    }
}

#[test]
fn an_unset_name_in_a_comparison_sends_nothing() {
    let rows = [
        ("$.n", equals("${missing}")),
        ("$.n", not_equals("${missing}")),
        ("$.s", has("${missing}")),
        ("$.s", has("${z}")),
        ("$.s", equals("x${z}")),
    ];
    for (row, (path, op)) in rows.into_iter().enumerate() {
        // A first check whose value is set doesn't send it either.
        let step = checking(json_check("$.n", Comparison::Exists(true)), path, op);
        let step = takes(step, "etag", "ETag");
        let runner = reading(&["missing", "z"], vec![step]);
        let mut user = user(&[("z", JsonValue::Null), ("etag", s("old"))]);
        let (fake, end, reports) = run_user(&runner, vec![], &mut user);
        assert!(fake.requests().is_empty(), "row {row}");
        assert_eq!(reports.len(), 1, "row {row}");
        assert_eq!(reports[0].record, None, "row {row}");
        assert_eq!(
            reports[0].failure,
            Some(StepFailure::UnsetVariable),
            "row {row}"
        );
        assert_eq!(
            ending(end),
            Some((0, StepFailure::UnsetVariable)),
            "row {row}"
        );
        assert_eq!(user.variables.get("etag"), None, "row {row}");
    }
}

#[test]
fn a_value_that_cant_be_held_only_exists() {
    let reply = || body(r#"{"big":1e999,"half":"\ud800"}"#);
    for path in ["$.big", "$.half"] {
        let there = json_check(path, Comparison::Exists(true));
        assert_eq!(judged(there, reply()), None, "{path}");
        let absent = json_check(path, Comparison::Exists(false));
        assert_eq!(judged(absent, reply()), Some(StepFailure::Json), "{path}");
    }
    let one = JsonNumber::Int(1);
    let rows = [
        ("$.big", equals_number(one)),
        ("$.big", Comparison::NotEquals(Scalar::Number(one))),
        ("$.big", Comparison::Gt(one)),
        ("$.half", equals("x")),
        ("$.half", not_equals("x")),
        ("$.half", has("")),
    ];
    for (row, (path, op)) in rows.into_iter().enumerate() {
        assert_eq!(
            judged(json_check(path, op), reply()),
            Some(StepFailure::Json),
            "row {row}"
        );
    }
}

#[test]
fn a_list_or_object_variable_compares_in_full() {
    let o = JsonValue::Object(vec![("b".to_owned(), int(2)), ("a".to_owned(), int(1))]);
    let l = JsonValue::Array(vec![JsonValue::Number(JsonNumber::Float(1.0)), s("a")]);
    let json = Some(StepFailure::Json);
    let repeated = r#"{"o":{"a":1,"a":2,"b":2}}"#;
    let repeated_last = r#"{"o":{"a":2,"a":1,"b":2}}"#;
    let unheld = r#"{"o":{"a":1e999,"a":1,"b":2}}"#;
    let rows = [
        (BODY, "$.o", equals("${o}"), None),
        (BODY, "$.o", not_equals("${o}"), json),
        (repeated, "$.o", equals("${o}"), json),
        (repeated, "$.o", not_equals("${o}"), None),
        (repeated_last, "$.o", equals("${o}"), None),
        (unheld, "$.o", equals("${o}"), json),
        (unheld, "$.o", not_equals("${o}"), json),
        (r#"{"l":[1,"a"]}"#, "$.l", equals("${l}"), None),
        (r#"{"l":["a",1]}"#, "$.l", equals("${l}"), json),
        (r#"{"l":["a",1]}"#, "$.l", not_equals("${l}"), None),
        // A list or object never equals a scalar, either way round.
        (BODY, "$.n", equals("${o}"), json),
        (BODY, "$.n", not_equals("${o}"), None),
        (BODY, "$.o", equals("${n}"), json),
        (BODY, "$.o", not_equals("${n}"), None),
    ];
    for (row, (text, path, op, failure)) in rows.into_iter().enumerate() {
        let runner = reading(&["o", "l", "n"], vec![json_check(path, op)]);
        let mut user = user(&[("o", o.clone()), ("l", l.clone()), ("n", int(5))]);
        assert_eq!(
            judged_as(&runner, body(text), &mut user),
            failure,
            "row {row}"
        );
    }
}

/// A stored list or object, held as text, compares as its tree did: in
/// full, with keys in any order and `1` equal to `1.0`. It is the same
/// whether a library caller set it or a response gave it, in the server's
/// spelling.
#[test]
fn comparing_stored_lists_gives_todays_answers() {
    let x = JsonValue::Object(vec![
        ("b".to_owned(), JsonValue::Array(vec![int(1), int(2)])),
        ("a".to_owned(), JsonValue::Number(JsonNumber::Float(1.0))),
    ]);
    let json = Some(StepFailure::Json);
    let rows = [
        (r#"{"a":1,"b":[1,2]}"#, equals("${x}"), None),
        (r#"{"a":1,"b":[1,2]}"#, not_equals("${x}"), json),
        (r#"{"a":1,"b":[2,1]}"#, equals("${x}"), json),
        (r#"{"a":1,"b":[2,1]}"#, not_equals("${x}"), None),
    ];
    let extract = ExtractSource::JsonPath("$.x".parse().unwrap());
    for (row, (text, op, failure)) in rows.into_iter().enumerate() {
        let set = reading(&["x"], vec![json_check("$", op.clone())]);
        let mut held = user(&[("x", x.clone())]);
        let judged = judged_as(&set, body(text), &mut held);
        assert_eq!(judged, failure, "row {row}, set");

        let steps = vec![
            extracting(get("/x"), "x", extract.clone()),
            json_check("$", op),
        ];
        let replies = vec![body(r#"{"x": {"b": [ 1, 2 ], "a": 1.0}}"#), body(text)];
        let (_, end, reports) = run_user(&runner(steps), replies, &mut user(&[]));
        assert_eq!(failures(&reports), [None, failure], "row {row}, extracted");
        assert_eq!(ending(end), failure.map(|f| (1, f)), "row {row}, extracted");
    }
}

/// A check's text that embeds a stored list or object uses its stored text,
/// in the server's spelling, as a request does (decided after Codex's review
/// of P4.5). So `[ 1.0 , 2E1 ]`, extracted, is found as `[1.0,2E1]`, and no
/// longer as `[1,20]`, Vush's own spelling of it, in `body_contains` and in
/// an `equals` with more text around it.
#[test]
fn a_checks_text_embeds_a_stored_list_in_its_spelling() {
    let extract = ExtractSource::JsonPath("$.x".parse().unwrap());
    let cart = || json_check("$.c", equals("cart=${x}"));
    let rows = [
        (looks_for("${x}"), "a=[1.0,2E1]", None),
        (
            looks_for("${x}"),
            "a=[1,20]",
            Some(StepFailure::BodyContains),
        ),
        (cart(), r#"{"c":"cart=[1.0,2E1]"}"#, None),
        (cart(), r#"{"c":"cart=[1,20]"}"#, Some(StepFailure::Json)),
    ];
    for (row, (check, text, failure)) in rows.into_iter().enumerate() {
        let steps = vec![extracting(get("/x"), "x", extract.clone()), check];
        let replies = vec![body(r#"{"x": [ 1.0 , 2E1 ]}"#), body(text)];
        let (_, end, reports) = run_user(&runner(steps), replies, &mut user(&[]));
        assert_eq!(failures(&reports), [None, failure], "row {row}");
        assert_eq!(ending(end), failure.map(|f| (1, f)), "row {row}");
    }
}

/// Codex's first review of P3.3. Each `equals: "${l}"` copied `l` before
/// the request was sent, and every copy lived through it, even when the
/// status then failed. Each now holds the stored list itself. 64 checks of
/// one list of 4,096 numbers pass on a body with that list, and a `500`
/// fails at its status.
#[test]
fn many_checks_can_name_one_large_variable() {
    let numbers: Vec<String> = (0..4_096).map(|n| n.to_string()).collect();
    let text = format!(r#"{{"l":[{}]}}"#, numbers.join(","));
    let mut step = get("/a");
    for _ in 0..64 {
        step = checking(step, "$.l", equals("${l}"));
    }
    let runner = reading(&["l"], vec![step]);
    let l = JsonValue::Array((0..4_096).map(int).collect());
    for (status, failure) in [(200, None), (500, Some(StepFailure::Status))] {
        let mut user = user(&[("l", l.clone())]);
        let reply = answer(status, &[], &text);
        assert_eq!(judged_as(&runner, reply, &mut user), failure, "{status}");
    }
}

/// A body value nested 128 levels, the most the reader takes, against a
/// variable nested as deep: equal, and unequal only at the innermost level,
/// so a full comparison goes as deep as it ever can.
#[test]
fn a_full_comparison_goes_128_levels_deep() {
    let lists = |inner: &str| format!(r#"{}"{inner}"{}"#, "[".repeat(128), "]".repeat(128));
    let objects =
        |inner: &str| format!(r#"{}"{inner}"{}"#, r#"{"a":"#.repeat(128), "}".repeat(128));
    let mut list = s("x");
    let mut object = s("x");
    for _ in 0..128 {
        list = JsonValue::Array(vec![list]);
        object = JsonValue::Object(vec![("a".to_owned(), object)]);
    }
    let json = Some(StepFailure::Json);
    let rows = [
        ("lists, equal", lists("x"), &list, None, json),
        ("lists, unequal", lists("y"), &list, json, None),
        ("objects, equal", objects("x"), &object, None, json),
        ("objects, unequal", objects("y"), &object, json, None),
    ];
    for (case, text, x, equal, unequal) in rows {
        for (op, failure) in [(equals("${x}"), equal), (not_equals("${x}"), unequal)] {
            let runner = reading(&["x"], vec![json_check("$", op)]);
            let mut user = user(&[("x", x.clone())]);
            assert_eq!(
                judged_as(&runner, body(&text), &mut user),
                failure,
                "{case}"
            );
        }
    }
}

/// A list or object compared in full is copied only when its text, as the
/// body sent it, fits the scenario's `max_variable_size`. A check that
/// doesn't compare one in full has no size limit.
#[test]
fn a_full_comparison_keeps_to_max_variable_size() {
    let text = r#"{"o":{"a":1},"s":"abcdef"}"#;
    // `{"a":1}` is 7 bytes.
    let o = JsonValue::Object(vec![("a".to_owned(), int(1))]);
    let json = Some(StepFailure::Json);
    let rows = [
        (7, "$.o", equals("${o}"), None),
        (7, "$.o", not_equals("${o}"), json),
        (6, "$.o", equals("${o}"), json),
        (6, "$.o", not_equals("${o}"), json),
        (1, "$.o", Comparison::Exists(true), None),
        (1, "$.s", equals("abcdef"), None),
    ];
    for (row, (size, path, op, failure)) in rows.into_iter().enumerate() {
        let runner = reading_within(&["o"], ByteSize(size), vec![json_check(path, op)]);
        let mut user = user(&[("o", o.clone())]);
        assert_eq!(
            judged_as(&runner, body(text), &mut user),
            failure,
            "row {row}"
        );
    }
}

/// A response list or object against a scalar is not equal, and is never
/// read in full, so neither a value in it that can't be held nor its size
/// matters.
#[test]
fn a_list_or_object_against_a_scalar_is_never_read_in_full() {
    let one = JsonNumber::Int(1);
    let unheld = r#"{"o":{"a":1e999}}"#;
    let half = r#"{"l":["\ud800"]}"#;
    let json = Some(StepFailure::Json);
    let rows = [
        (
            unheld,
            "$.o",
            Comparison::NotEquals(Scalar::Number(one)),
            None,
        ),
        (unheld, "$.o", equals_number(one), json),
        (unheld, "$.o", Comparison::Exists(true), None),
        (unheld, "$.o", Comparison::Exists(false), json),
        (half, "$.l", not_equals("x"), None),
        (half, "$.l", equals("x"), json),
        (
            r#"{"o":{"a":"abcdef"}}"#,
            "$.o",
            Comparison::NotEquals(Scalar::Number(one)),
            None,
        ),
    ];
    for (row, (text, path, op, failure)) in rows.into_iter().enumerate() {
        let runner = reading_within(&[], ByteSize(1), vec![json_check(path, op)]);
        assert_eq!(
            judged_as(&runner, body(text), &mut user(&[])),
            failure,
            "row {row}"
        );
    }
}

/// Checks and extractions on the same paths, and check paths that overlap,
/// each get their own answer from the step's one read of the body.
#[test]
fn a_check_and_an_extraction_can_share_a_path() {
    let step = json_check("$", Comparison::Exists(true));
    let step = checking(step, "$.a.b", equals_number(JsonNumber::Int(7)));
    let step = checking(step, "$.a", Comparison::NotEquals(Scalar::Null));
    let step = extracting(step, "b", ExtractSource::JsonPath("$.a.b".parse().unwrap()));
    let step = takes(step, "etag", "ETag");
    let step = extracting(step, "a", ExtractSource::JsonPath("$.a".parse().unwrap()));
    let a = JsonText::from_value(&JsonValue::Object(vec![("b".to_owned(), int(7))])).unwrap();
    let (seven, new) = (int(7), s("new"));
    // `{"b":7}` is 7 bytes.
    let rows = [
        (
            7,
            None,
            [
                Some(Stored::Scalar(&seven)),
                Some(Stored::Scalar(&new)),
                Some(Stored::Text(&a)),
            ],
        ),
        (6, Some(StepFailure::Extract), [None, None, None]),
    ];
    for (size, failure, after) in rows {
        let runner = reading_within(&[], ByteSize(size), vec![step.clone()]);
        let mut user = user(&[("etag", s("old"))]);
        let reply = answer(200, &[("etag", "new")], r#"{"a":{"b":7}}"#);
        assert_eq!(judged_as(&runner, reply, &mut user), failure, "{size}");
        let kept = ["b", "etag", "a"].map(|name| user.variables.get(name));
        assert_eq!(kept, after, "{size}");
    }
}

/// Task 1's `a_dropped_response_fails_body_contains_as_deadline`, with a
/// JSON check: the step drops its `503` for a retry and finds no time left,
/// so it has no body to check.
#[test]
fn a_json_check_on_a_dropped_response_fails_as_deadline() {
    let secs = Duration::from_secs;
    let step = json_check("$.n", Comparison::Exists(true));
    let step = with(twice(step, secs(1)), |r| {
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
        }]
    );
    assert_eq!(failures(&reports), [Some(StepFailure::Deadline)]);
    assert_eq!(ending(end), Some((0, StepFailure::Deadline)));
}

#[test]
fn no_check_shows_a_secret() {
    let text = r#"{"s":"CANARY-body CANARY-var","t":"CANARY-expected"}"#;
    let passing = contains(json_check("$.s", has("${v}")), "${v}");
    let passing = checking(passing, "$.t", equals("CANARY-expected"));
    // One fails on an expected value, and the last on a variable.
    let failing = with(json_check("$.s", equals("CANARY-expected")), |r| {
        r.required = false;
    });
    let failing_on_var = json_check("$.t", has("${v}"));
    let runner = reading(&["v"], vec![passing, failing, failing_on_var]);
    let mut user = user(&[("v", s("CANARY-var"))]);
    let replies = vec![body(text), body(text), body(text)];
    let (fake, end, reports) = run_user(&runner, replies, &mut user);
    let json = Some(StepFailure::Json);
    assert_eq!(failures(&reports), [None, json, json]);
    assert_eq!(ending(end.clone()), Some((2, StepFailure::Json)));
    let shown = format!(
        "{reports:?} {end:?} {:?} {:?} {runner:?}",
        user.variables,
        fake.requests()
    );
    assert!(!shown.contains("CANARY"), "{shown}");

    let step = Step::If(IfStep {
        when: Condition::Compare {
            var: VarRef::VuId,
            op: equals("CANARY-if"),
        },
        then: vec![get("/a")],
        otherwise: vec![],
    });
    // `vu.id` is 1, which isn't the text, so the `if` moves on.
    let branching = ScenarioRunner::new(plan(None, vec![scenario(vec![step])]), 0).unwrap();
    let (fake, end, reports) = run_user(&branching, vec![], &mut UserState::new(()));
    assert!(fake.paths().is_empty());
    assert_eq!(end, IterationEnd::Completed);
    let shown = format!("{reports:?} {end:?} {branching:?}");
    assert!(!shown.contains("CANARY"), "{shown}");
}
