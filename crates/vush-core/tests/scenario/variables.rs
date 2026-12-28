//! `${…}` references: every place and every store, and a step whose
//! reference has no value.

use super::*;

/// A request that extracts `name`, so a plan may read it.
fn extracts(name: &str) -> Step {
    with(get("/hook"), |r| {
        r.extract = vec![Extraction {
            var: name.to_owned(),
            source: ExtractSource::Header("X".to_owned()),
        }];
    })
}

/// A runner of `steps` that may read `${u}`, `${scenario.s}` and
/// `${global.g}`. The plan checks that each name is set somewhere, so its
/// hooks extract them, and the runner runs none of those hooks.
fn reading(base_url: Option<&str>, steps: Vec<Step>) -> ScenarioRunner {
    let mut found = scenario(steps);
    found.setup = vec![extracts("s")];
    found.vu_setup = vec![extracts("u")];
    let mut draft = draft(base_url, vec![found]);
    draft.setup = vec![extracts("g")];
    ScenarioRunner::new(Arc::new(WorkloadPlan::new(draft).unwrap()), 0).unwrap()
}

fn named(name: &str, value: &str) -> Vec<(String, String)> {
    vec![(name.to_owned(), value.to_owned())]
}

#[test]
fn a_reference_works_in_every_place() {
    let post = |r: &mut RequestStep| r.method = "POST".parse().unwrap();
    let absolute = |r: &mut RequestStep| {
        post(r);
        r.target = RequestTarget::Url(tpl("http://${env.HOST}/${vu.id}"));
    };
    let steps = vec![
        with(get_path("/p/${u}"), |r| {
            post(r);
            r.query = vec![("q".to_owned(), tpl("${scenario.s}"))];
            r.headers = vec![
                ("X-G".to_owned(), tpl("${global.g}")),
                ("X-Vu".to_owned(), tpl("${vu.id}-${vu.iteration}")),
            ];
            r.body = Some(Body::Form(vec![("f".to_owned(), tpl("${u}"))]));
        }),
        with(get("/"), |r| {
            absolute(r);
            r.body = Some(Body::Text(tpl("u=${u}")));
        }),
        with(get("/"), |r| {
            absolute(r);
            r.body = Some(Body::Json(JsonTemplate::Object(vec![
                ("id".to_owned(), JsonTemplate::String(tpl("${vu.id}"))),
                ("n".to_owned(), JsonTemplate::String(tpl("${vu.iteration}"))),
            ])));
        }),
    ];
    let runner = reading(Some("http://${env.HOST}"), steps);
    let fake = Fake::new((0..3).map(|_| ok(200, Duration::ZERO)).collect());
    let (end, reports) = run_as(
        &runner,
        &fake,
        &fake.timer(),
        &mut user(&[("u", s("a b/c"))]),
        Vu {
            id: NonZeroU32::new(3).unwrap(),
            iteration: 5,
        },
        Scopes {
            env: &vars(&[("HOST", s("127.0.0.1:8080"))]),
            global: &vars(&[("g", s("from global"))]),
            scenario: &vars(&[("s", s("from&scenario"))]),
        },
    );
    assert_eq!(failures(&reports), [None, None, None]);
    assert_eq!(end, IterationEnd::Completed);

    let to_url = |body: HttpBody| HttpRequest {
        method: "POST".parse().unwrap(),
        url: RequestUrl::Absolute("http://127.0.0.1:8080/3".to_owned()),
        query: vec![],
        headers: vec![],
        body: Some(body),
    };
    let requests = fake.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0],
        HttpRequest {
            method: "POST".parse().unwrap(),
            url: RequestUrl::Joined {
                base: "http://127.0.0.1:8080".to_owned(),
                path: "/p/a%20b%2Fc".to_owned(),
            },
            query: named("q", "from&scenario"),
            headers: [named("X-G", "from global"), named("X-Vu", "3-5")].concat(),
            body: Some(HttpBody::Form(named("f", "a b/c"))),
        }
    );
    assert_eq!(requests[1], to_url(HttpBody::Text("u=a b/c".to_owned())));
    assert_eq!(
        requests[2],
        to_url(HttpBody::Json(
            JsonText::from_value(&JsonValue::Object(vec![
                ("id".to_owned(), JsonValue::Number(JsonNumber::Int(3))),
                ("n".to_owned(), JsonValue::Number(JsonNumber::Int(5))),
            ]))
            .unwrap()
        ))
    );
}

/// Runs the one required step of `runner` and checks that it fails as
/// `unset_variable` with nothing sent.
fn sends_nothing(
    runner: &ScenarioRunner,
    user: &mut UserState<()>,
    scopes: Scopes<'_>,
    case: &str,
) {
    let fake = Fake::new(vec![]);
    let (end, reports) = run_as(runner, &fake, &fake.timer(), user, FIRST, scopes);
    assert!(fake.requests().is_empty(), "{case}");
    assert_eq!(reports.len(), 1, "{case}");
    assert_eq!(reports[0].record, None, "{case}");
    assert_eq!(
        reports[0].failure,
        Some(StepFailure::UnsetVariable),
        "{case}"
    );
    assert_eq!(ending(end), Some((0, StepFailure::UnsetVariable)), "{case}");
}

/// Each place, with each store's name missing. The other stores all hold
/// that name, so a read of the wrong one would find a value.
#[test]
fn a_missing_value_sends_nothing() {
    type Put = fn(&mut RequestStep, Template);
    let places: [(&str, Put); 8] = [
        ("url", |r, value| r.target = RequestTarget::Url(value)),
        ("path", |r, value| r.target = RequestTarget::Path(value)),
        ("query", |r, value| r.query = vec![("q".to_owned(), value)]),
        ("header", |r, value| {
            r.headers = vec![("X-A".to_owned(), value)];
        }),
        ("form", |r, value| {
            r.body = Some(Body::Form(vec![("f".to_owned(), value)]));
        }),
        ("text body", |r, value| r.body = Some(Body::Text(value))),
        ("json, in part", |r, value| {
            r.body = Some(Body::Json(JsonTemplate::String(value)));
        }),
        ("json, whole", |r, value| {
            r.body = Some(Body::Json(JsonTemplate::Array(vec![JsonTemplate::String(
                value,
            )])));
        }),
    ];
    let full = vars(&[("u", s("1")), ("s", s("2")), ("g", s("3")), ("E", s("4"))]);
    let empty = Variables::new();
    for (place, put) in places {
        for reference in ["${u}", "${scenario.s}", "${global.g}", "${env.E}"] {
            let case = format!("{place}: {reference}");
            let value = match place {
                "url" => format!("http://127.0.0.1/{reference}"),
                "path" => format!("/{reference}"),
                "json, in part" => format!("n={reference}"),
                _ => reference.to_owned(),
            };
            let step = with(get("/a"), |r| put(r, tpl(&value)));
            let runner = reading(Some("http://127.0.0.1"), vec![step]);
            let held = |own: &str| if reference == own { &empty } else { &full };
            let mut user = UserState {
                session: (),
                variables: held("${u}").clone(),
            };
            let scopes = Scopes {
                env: held("${env.E}"),
                global: held("${global.g}"),
                scenario: held("${scenario.s}"),
            };
            sends_nothing(&runner, &mut user, scopes, &case);
        }
    }
    let scopes = Scopes {
        env: &empty,
        global: &empty,
        scenario: &empty,
    };
    sends_nothing(
        &reading(None, vec![header_step("Bearer ${u}")]),
        &mut user(&[("u", JsonValue::Null)]),
        scopes,
        "a null in a header",
    );
}

#[test]
fn an_optional_step_with_a_missing_value_lets_the_next_run() {
    let optional = with(header_step("Bearer ${u}"), |r| r.required = false);
    let runner = reading(None, vec![optional, get("/next")]);
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let (end, reports) = run(&runner, &fake, &fake.timer());
    assert_eq!(failures(&reports), [Some(StepFailure::UnsetVariable), None]);
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(fake.paths(), ["/next"]);
}

#[test]
fn a_missing_base_url_value_fails_only_steps_with_a_path() {
    let joined = with(get_path("/joined"), |r| r.required = false);
    let runner = reading(Some("http://${env.HOST}"), vec![joined, get("/absolute")]);
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let (end, reports) = run(&runner, &fake, &fake.timer());
    assert_eq!(failures(&reports), [Some(StepFailure::UnsetVariable), None]);
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(fake.paths(), ["/absolute"]);
}

#[test]
fn every_retry_sends_the_same_request() {
    let step = with(header_step("Bearer ${u}"), |r| {
        r.retry = Some(RetryPolicy {
            attempts: 2,
            backoff: Duration::ZERO,
            allow_non_idempotent: false,
        });
    });
    let runner = reading(None, vec![step]);
    let fake = Fake::new(vec![ok(503, Duration::ZERO), ok(200, Duration::ZERO)]);
    let empty = Variables::new();
    let (end, reports) = run_as(
        &runner,
        &fake,
        &fake.timer(),
        &mut user(&[("u", s("token"))]),
        FIRST,
        Scopes {
            env: &empty,
            global: &empty,
            scenario: &empty,
        },
    );
    assert_eq!(failures(&reports), [None]);
    assert_eq!(end, IterationEnd::Completed);
    let requests = fake.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].headers, named("Authorization", "Bearer token"));
    assert_eq!(requests[0], requests[1]);
}

/// A value is data: nothing in it is read as a template.
#[test]
fn a_value_that_looks_like_a_reference_is_sent_as_it_is() {
    let runner = reading(None, vec![header_step("${u}")]);
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let empty = Variables::new();
    let (end, _) = run_as(
        &runner,
        &fake,
        &fake.timer(),
        &mut user(&[("u", s("${env.SECRET}"))]),
        FIRST,
        Scopes {
            env: &vars(&[("SECRET", s("CANARY"))]),
            global: &empty,
            scenario: &empty,
        },
    );
    assert_eq!(end, IterationEnd::Completed);
    assert_eq!(
        fake.requests()[0].headers,
        named("Authorization", "${env.SECRET}")
    );
}

/// A `POST` of `path` whose body is `body`.
fn posting(path: &str, body: Body) -> Step {
    with(get(path), |r| {
        r.method = "POST".parse().unwrap();
        r.body = Some(body);
    })
}

/// `step`, which also extracts `items` from the JSON body's `$.items`.
fn extracts_items(step: Step) -> Step {
    let path = "$.items".parse().unwrap();
    extracting(step, "items", ExtractSource::JsonPath(path))
}

/// A list or object extracted from a response is sent in the server's
/// spelling: whitespace outside strings dropped, escapes and numbers as
/// sent, and only the last of each repeated key, where it stands.
#[test]
fn an_extracted_list_is_sent_in_the_servers_spelling() {
    let rows = [
        (
            "{\"items\": [ 1.0E+2 , \"\\u00e9\" ]}",
            r#"[1.0E+2,"\u00e9"]"#,
        ),
        (r#"{"items":{"a":1,"a":{"a":2,"a":3}}}"#, r#"{"a":{"a":3}}"#),
        (
            "{\"items\":{ \"s\" : \"a  b\\t\" , \"k e y\" :[ 1 ,2 ] }}",
            r#"{"s":"a  b\t","k e y":[1,2]}"#,
        ),
    ];
    let whole = JsonTemplate::Object(vec![(
        "items".to_owned(),
        JsonTemplate::String(tpl("${items}")),
    )]);
    let runner = runner(vec![
        extracts_items(get("/items")),
        posting("/json", Body::Json(whole)),
        posting("/text", Body::Text(tpl("${items}"))),
    ]);
    for (sent, stored) in rows {
        let fake = Fake::new(vec![
            answer(200, &[], sent),
            ok(200, Duration::ZERO),
            ok(200, Duration::ZERO),
        ]);
        let (end, reports) = run(&runner, &fake, &fake.timer());
        assert_eq!(failures(&reports), [None, None, None], "{sent}");
        assert_eq!(end, IterationEnd::Completed, "{sent}");
        let requests = fake.requests();
        let Some(HttpBody::Json(json)) = &requests[1].body else {
            panic!("{sent}: a json body is sent");
        };
        assert_eq!(json.as_str(), format!(r#"{{"items":{stored}}}"#), "{sent}");
        assert_eq!(
            requests[2].body,
            Some(HttpBody::Text(stored.to_owned())),
            "{sent}"
        );
    }
}

/// A stored list goes into a `query` value as its stored text, which the
/// executor percent-encodes, and is percent-encoded from that text in a
/// URL's path.
#[test]
fn a_stored_list_in_a_query_is_encoded_from_its_spelling() {
    let step = with(get("/items/${items}"), |r| {
        r.query = vec![("q".to_owned(), tpl("${items}"))];
    });
    let runner = runner(vec![extracts_items(get("/items")), step]);
    let fake = Fake::new(vec![
        answer(200, &[], r#"{"items":["\u00e9"]}"#),
        ok(200, Duration::ZERO),
    ]);
    let (end, reports) = run(&runner, &fake, &fake.timer());
    assert_eq!(failures(&reports), [None, None]);
    assert_eq!(end, IterationEnd::Completed);
    let requests = fake.requests();
    assert_eq!(requests[1].query, named("q", r#"["\u00e9"]"#));
    assert_eq!(fake.paths()[1], "/items/%5B%22%5Cu00e9%22%5D");
}

/// A stored list nested 127 levels fits a `json` body one level in, which
/// then nests 128, and is too deep two levels in: the step fails as
/// `unset_variable` and sends nothing.
#[test]
fn a_stored_list_at_the_depth_limit() {
    let mut deep = JsonValue::Number(JsonNumber::Int(1));
    for _ in 0..127 {
        deep = JsonValue::Array(vec![deep]);
    }
    let whole = || JsonTemplate::String(tpl("${u}"));
    let once = JsonTemplate::Array(vec![whole()]);
    let twice = JsonTemplate::Array(vec![JsonTemplate::Array(vec![whole()])]);
    let empty = Variables::new();
    let scopes = Scopes {
        env: &empty,
        global: &empty,
        scenario: &empty,
    };

    let runner = reading(None, vec![posting("/a", Body::Json(once))]);
    let fake = Fake::new(vec![ok(200, Duration::ZERO)]);
    let mut held = user(&[("u", deep.clone())]);
    let (end, reports) = run_as(&runner, &fake, &fake.timer(), &mut held, FIRST, scopes);
    assert_eq!(failures(&reports), [None]);
    assert_eq!(end, IterationEnd::Completed);
    let Some(HttpBody::Json(json)) = &fake.requests()[0].body else {
        panic!("a json body is sent");
    };
    let want = format!("{}1{}", "[".repeat(128), "]".repeat(128));
    assert_eq!((json.as_str(), json.depth()), (want.as_str(), 128));

    let runner = reading(None, vec![posting("/a", Body::Json(twice))]);
    let mut held = user(&[("u", deep)]);
    sends_nothing(&runner, &mut held, scopes, "two levels in");
}
