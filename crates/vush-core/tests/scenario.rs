//! The scenario runner's public pieces.

use vush_core::runner::StepFailure;

#[test]
fn step_failure_labels_are_stable() {
    assert_eq!(
        StepFailure::ALL.map(StepFailure::label),
        [
            "unset_variable",
            "no_response",
            "status",
            "body_contains",
            "json",
            "truncated",
            "extract",
            "deadline",
        ]
    );
    for failure in StepFailure::ALL {
        assert_eq!(failure.to_string(), failure.label());
    }
}

use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::Duration;

use vush_core::plan::{
    Body, ClosedStop, ClosedVusLoad, Comparison, Condition, Expect, ExtractSource, Extraction,
    HttpSettings, IfStep, JsonAssertion, JsonTemplate, LoadModel, PlanDraft, RepeatStep,
    RequestStep, RequestTarget, ResourceLimits, Scenario, StatePolicy, Step, Template, VarRef,
    WorkloadPlan,
};
use vush_core::runner::{RunnerError, ScenarioRunner, Unsupported};

fn tpl(text: &str) -> Template {
    text.parse().unwrap()
}

fn request(url: &str) -> RequestStep {
    RequestStep {
        name: None,
        method: "GET".parse().unwrap(),
        target: RequestTarget::Url(tpl(url)),
        query: vec![],
        headers: vec![],
        body: None,
        timeout: Duration::from_secs(30),
        required: true,
        retry: None,
        expect: Expect::default(),
        extract: vec![],
    }
}

fn get(path: &str) -> Step {
    Step::Request(Box::new(request(&format!("http://127.0.0.1{path}"))))
}

fn wait(duration: Duration) -> Step {
    Step::Wait(duration)
}

fn repeat(count: u32, deadline: Duration, steps: Vec<Step>) -> Step {
    Step::Repeat(RepeatStep {
        count: NonZeroU32::new(count).unwrap(),
        deadline,
        steps,
    })
}

fn with(step: Step, change: impl FnOnce(&mut RequestStep)) -> Step {
    let Step::Request(mut request) = step else {
        panic!("not a request step");
    };
    change(&mut request);
    Step::Request(request)
}

fn scenario(steps: Vec<Step>) -> Scenario {
    Scenario {
        name: "s0".to_owned(),
        load: LoadModel::ClosedVus(ClosedVusLoad::Fixed {
            vus: NonZeroU32::MIN,
            stop: ClosedStop::IterationsPerVu(NonZeroU64::MIN),
        }),
        http: HttpSettings::default(),
        limits: ResourceLimits::default(),
        max_request_rate: None,
        state: StatePolicy::Persist,
        setup: vec![],
        teardown: vec![],
        vu_setup: vec![],
        vu_teardown: vec![],
        steps,
    }
}

fn plan(base_url: Option<&str>, scenarios: Vec<Scenario>) -> Arc<WorkloadPlan> {
    let draft = PlanDraft {
        name: "p".to_owned(),
        base_url: base_url.map(tpl),
        http: HttpSettings::default(),
        limits: ResourceLimits::default(),
        max_request_rate: None,
        setup: vec![],
        teardown: vec![],
        thresholds: vec![],
        scenarios,
    };
    Arc::new(WorkloadPlan::new(draft).unwrap())
}

fn runner(steps: Vec<Step>) -> ScenarioRunner {
    ScenarioRunner::new(plan(None, vec![scenario(steps)]), 0).unwrap()
}

fn refused(base_url: Option<&str>, steps: Vec<Step>) -> (Unsupported, String) {
    match ScenarioRunner::new(plan(base_url, vec![scenario(steps)]), 0) {
        Err(RunnerError::Unsupported { feature, path }) => (feature, path.to_string()),
        other => panic!("expected Unsupported, got {other:?}"),
    }
}

fn header_step(value: &str) -> Step {
    with(get("/a"), |r| {
        r.headers = vec![("Authorization".to_owned(), tpl(value))];
    })
}

fn if_step() -> Step {
    Step::If(IfStep {
        when: Condition::Compare {
            var: VarRef::VuId,
            op: Comparison::Exists(true),
        },
        then: vec![get("/a")],
        otherwise: vec![],
    })
}

#[test]
fn each_unsupported_feature_is_refused_at_its_path() {
    const S: &str = "scenarios[0].steps[0]";
    let json = JsonTemplate::Object(vec![(
        "user".to_owned(),
        JsonTemplate::Array(vec![
            JsonTemplate::String(tpl("a")),
            JsonTemplate::String(tpl("${env.USER}")),
        ]),
    )]);
    let rows: Vec<(Step, Option<&str>, Unsupported, String)> = vec![
        (
            with(get("/a"), |r| {
                r.target = RequestTarget::Url(tpl("http://127.0.0.1/${env.TOKEN}"));
            }),
            None,
            Unsupported::Reference,
            format!("{S}.request.url"),
        ),
        (
            with(get("/a"), |r| {
                r.target = RequestTarget::Path(tpl("/${env.TOKEN}"));
            }),
            Some("http://127.0.0.1"),
            Unsupported::Reference,
            format!("{S}.request.path"),
        ),
        (
            with(get("/a"), |r| {
                r.query = vec![("page".to_owned(), tpl("${env.PAGE}"))];
            }),
            None,
            Unsupported::Reference,
            format!("{S}.request.query.page"),
        ),
        (
            header_step("Bearer ${env.TOKEN}"),
            None,
            Unsupported::Reference,
            format!("{S}.request.headers.Authorization"),
        ),
        (
            with(get("/a"), |r| {
                r.body = Some(Body::Text(tpl("${env.TOKEN}")));
            }),
            None,
            Unsupported::Reference,
            format!("{S}.request.body"),
        ),
        (
            with(get("/a"), |r| {
                r.body = Some(Body::Form(vec![("user".to_owned(), tpl("${env.USER}"))]));
            }),
            None,
            Unsupported::Reference,
            format!("{S}.request.form.user"),
        ),
        (
            with(get("/a"), |r| r.body = Some(Body::Json(json))),
            None,
            Unsupported::Reference,
            format!("{S}.request.json.user[1]"),
        ),
        (
            with(get("/a"), |r| r.expect.body_contains = Some(tpl("ok"))),
            None,
            Unsupported::BodyContains,
            format!("{S}.request.expect.body_contains"),
        ),
        (
            with(get("/a"), |r| {
                r.expect.json = vec![JsonAssertion {
                    path: "$.a".parse().unwrap(),
                    op: Comparison::Exists(true),
                }];
            }),
            None,
            Unsupported::JsonChecks,
            format!("{S}.request.expect.json"),
        ),
        (
            with(get("/a"), |r| {
                r.extract = vec![Extraction {
                    var: "token".to_owned(),
                    source: ExtractSource::Header("X-Token".to_owned()),
                }];
            }),
            None,
            Unsupported::Extract,
            format!("{S}.request.extract"),
        ),
        (if_step(), None, Unsupported::If, format!("{S}.if")),
    ];
    for (step, base_url, feature, path) in rows {
        assert_eq!(refused(base_url, vec![step]), (feature, path));
    }
    assert_eq!(
        refused(
            None,
            vec![
                get("/a"),
                repeat(
                    1,
                    Duration::from_secs(60),
                    vec![header_step("Bearer ${env.TOKEN}")]
                ),
            ]
        ),
        (
            Unsupported::Reference,
            "scenarios[0].steps[1].repeat.steps[0].request.headers.Authorization".to_owned()
        )
    );
    assert_eq!(
        refused(Some("http://${env.HOST}"), vec![get_path("/a")]),
        (Unsupported::Reference, "base_url".to_owned())
    );
}

fn get_path(path: &str) -> Step {
    with(get("/a"), |r| r.target = RequestTarget::Path(tpl(path)))
}

#[test]
fn base_url_is_refused_only_when_a_step_uses_path() {
    let plan = plan(Some("http://${env.HOST}"), vec![scenario(vec![get("/a")])]);
    assert!(ScenarioRunner::new(plan, 0).is_ok());
}

#[test]
fn only_the_first_refusal_in_plan_order_is_reported() {
    const S: &str = "scenarios[0].steps[0]";
    let json_check = |r: &mut RequestStep| {
        r.expect.json = vec![JsonAssertion {
            path: "$.a".parse().unwrap(),
            op: Comparison::Exists(true),
        }];
    };
    let extract = |r: &mut RequestStep| {
        r.extract = vec![Extraction {
            var: "t".to_owned(),
            source: ExtractSource::Header("X".to_owned()),
        }];
    };
    let step = with(header_step("Bearer ${env.TOKEN}"), extract);
    assert_eq!(
        refused(None, vec![step]),
        (
            Unsupported::Reference,
            format!("{S}.request.headers.Authorization")
        )
    );
    let step = with(get("/a"), |r| {
        r.target = RequestTarget::Url(tpl("http://127.0.0.1/${env.TOKEN}"));
        json_check(r);
    });
    assert_eq!(
        refused(None, vec![step]),
        (Unsupported::Reference, format!("{S}.request.url"))
    );
    assert_eq!(
        refused(None, vec![if_step(), header_step("${env.TOKEN}")]),
        (Unsupported::If, format!("{S}.if"))
    );
    let nested = Step::If(IfStep {
        when: Condition::Compare {
            var: VarRef::VuId,
            op: Comparison::Exists(true),
        },
        then: vec![get_path("/a")],
        otherwise: vec![],
    });
    assert_eq!(
        refused(Some("http://${env.HOST}"), vec![nested]),
        (Unsupported::Reference, "base_url".to_owned())
    );
}

#[test]
fn a_missing_scenario_is_no_scenario() {
    let plan = plan(None, vec![scenario(vec![get("/a")])]);
    let error = ScenarioRunner::new(plan, 1).unwrap_err();
    assert_eq!(error, RunnerError::NoScenario);
    assert_eq!(error.to_string(), "the plan has no scenario at that index");
}

#[test]
fn refusals_show_their_path_and_no_value() {
    let path = "scenarios[0].steps[0].request.headers.Authorization";
    let parse = |text: &str| -> vush_core::plan::PlanPath {
        let mut segments = Vec::new();
        for (i, key) in text.split('.').enumerate() {
            match (i, key.split_once('[')) {
                (_, Some((name, rest))) => {
                    segments.push(vush_core::plan::PathSegment::Key(name.to_owned()));
                    let n: usize = rest.trim_end_matches(']').parse().unwrap();
                    segments.push(vush_core::plan::PathSegment::Index(n));
                }
                _ => segments.push(vush_core::plan::PathSegment::Key(key.to_owned())),
            }
        }
        vush_core::plan::PlanPath::new(segments)
    };
    let wants = [
        (Unsupported::Reference, "a `${...}` reference"),
        (Unsupported::Extract, "`extract`"),
        (Unsupported::BodyContains, "`expect.body_contains`"),
        (Unsupported::JsonChecks, "`expect.json`"),
        (Unsupported::If, "an `if` step"),
    ];
    for (feature, what) in wants {
        let error = RunnerError::Unsupported {
            feature,
            path: parse(path),
        };
        let text = error.to_string();
        assert_eq!(text, format!("{path}: {what} can't run yet"));
        assert!(!text.contains("TOKEN"));
    }
}

#[test]
fn a_scenario_with_nothing_unsupported_builds() {
    let minute = Duration::from_secs(60);
    let steps = vec![
        get("/a"),
        wait(Duration::from_secs(1)),
        repeat(
            2,
            minute,
            vec![get("/b"), repeat(1, minute, vec![wait(Duration::ZERO)])],
        ),
        get("/c"),
    ];
    assert_eq!(
        format!("{:?}", runner(steps.clone())),
        "ScenarioRunner { scenario: 0, steps: 7 }"
    );
    let mut second = scenario(vec![get("/a")]);
    second.name = "s1".to_owned();
    let plan = plan(None, vec![scenario(steps), second]);
    let runner = ScenarioRunner::new(Arc::clone(&plan), 1).unwrap();
    assert_eq!(runner.scenario().name, "s1");
    assert_eq!(
        format!("{runner:?}"),
        "ScenarioRunner { scenario: 1, steps: 1 }"
    );
    assert!(std::ptr::eq(runner.plan(), &*plan));
}

#[test]
fn the_runner_is_send_and_sync_and_its_debug_hides_the_plan() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ScenarioRunner>();
    let step = with(get("/CANARY"), |r| {
        r.headers = vec![("Authorization".to_owned(), tpl("Bearer CANARY-7f3a"))];
    });
    let text = format!("{:?}", runner(vec![step]));
    assert!(!text.contains("CANARY"), "{text}");
}
