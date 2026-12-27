//! The protocol boundary, used the way an outside crate uses it.

use std::collections::{HashSet, VecDeque};
use std::pin::pin;
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use vush_core::plan::{
    Expect, HttpMethod, HttpSettings, JsonNumber, RequestStep, RequestTarget, ResourceLimits,
    TlsSettings,
};
use vush_core::protocol::http::{
    HttpBody, HttpExecutor, HttpHop, HttpRequest, HttpResponse, RequestUrl, WireVersion,
};
use vush_core::protocol::{
    AttemptRecord, BodySizes, ConnectionId, ConnectionSetup, Failure, FailureKind, FailureStage,
    HopRecord, HopTiming, JsonText, JsonValue, Outcome, StepRecord,
};

const _: () = {
    const fn assert_shareable<T: Send + Sync + 'static>() {}
    assert_shareable::<FailureKind>();
    assert_shareable::<FailureStage>();
    assert_shareable::<Failure>();
    assert_shareable::<HopTiming>();
    assert_shareable::<ConnectionSetup>();
    assert_shareable::<ConnectionId>();
    assert_shareable::<BodySizes>();
    assert_shareable::<Outcome>();
    assert_shareable::<HopRecord>();
    assert_shareable::<AttemptRecord>();
    assert_shareable::<StepRecord>();
    assert_shareable::<JsonValue>();
    assert_shareable::<HttpRequest>();
    assert_shareable::<RequestUrl>();
    assert_shareable::<HttpBody>();
    assert_shareable::<HttpResponse>();
    assert_shareable::<WireVersion>();
    assert_shareable::<HttpHop>();
};

/// Each kind's place in `FailureKind::ALL`. The match has no wildcard, so a
/// new kind won't compile until it is placed here and in `ALL`.
fn kind_position(kind: FailureKind) -> usize {
    match kind {
        FailureKind::InvalidRequest => 0,
        FailureKind::Dns => 1,
        FailureKind::Connect => 2,
        FailureKind::Tls => 3,
        FailureKind::Timeout => 4,
        FailureKind::ConnectionClosed => 5,
        FailureKind::Protocol => 6,
        FailureKind::InvalidRedirect => 7,
        FailureKind::TooManyRedirects => 8,
        FailureKind::Other => 9,
    }
}

fn stage_position(stage: FailureStage) -> usize {
    match stage {
        FailureStage::Prepare => 0,
        FailureStage::Connect => 1,
        FailureStage::Headers => 2,
        FailureStage::Body => 3,
    }
}

#[test]
fn failure_kind_labels_are_pinned() {
    let labels: Vec<&str> = FailureKind::ALL.iter().map(|kind| kind.label()).collect();
    assert_eq!(
        labels,
        [
            "invalid_request",
            "dns",
            "connect",
            "tls",
            "timeout",
            "connection_closed",
            "protocol",
            "invalid_redirect",
            "too_many_redirects",
            "other",
        ]
    );
    for (position, kind) in FailureKind::ALL.into_iter().enumerate() {
        assert_eq!(kind_position(kind), position, "{kind:?}");
    }
}

#[test]
fn failure_stage_labels_are_pinned() {
    let labels: Vec<&str> = FailureStage::ALL
        .iter()
        .map(|stage| stage.label())
        .collect();
    assert_eq!(labels, ["prepare", "connect", "headers", "body"]);
    for (position, stage) in FailureStage::ALL.into_iter().enumerate() {
        assert_eq!(stage_position(stage), position, "{stage:?}");
    }
}

fn assert_snake_case(label: &str) {
    assert!(!label.is_empty(), "{label}");
    assert!(
        !label.starts_with('_') && !label.ends_with('_') && !label.contains("__"),
        "{label}"
    );
    assert!(
        label.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
        "{label}"
    );
}

#[test]
fn labels_are_unique_snake_case_and_match_display() {
    let kinds: Vec<(&str, String)> = FailureKind::ALL
        .iter()
        .map(|k| (k.label(), k.to_string()))
        .collect();
    let stages: Vec<(&str, String)> = FailureStage::ALL
        .iter()
        .map(|s| (s.label(), s.to_string()))
        .collect();
    for list in [&kinds, &stages] {
        for (label, shown) in list {
            assert_eq!(label, shown);
            assert_snake_case(label);
        }
        let unique: HashSet<&str> = list.iter().map(|(label, _)| *label).collect();
        assert_eq!(unique.len(), list.len());
    }
}

#[test]
fn a_failure_displays_as_one_line() {
    let failure = Failure {
        kind: FailureKind::Timeout,
        stage: FailureStage::Body,
        message: "no data in time",
    };
    assert_eq!(failure.to_string(), "timeout in body: no data in time");
    let error: &dyn std::error::Error = &failure;
    assert!(error.source().is_none());
}

fn hop_record(outcome: Outcome) -> HopRecord {
    HopRecord {
        timing: HopTiming {
            to_headers: Some(Duration::from_millis(3)),
            total: Duration::from_millis(5),
            setup: Some(ConnectionSetup {
                dns: None,
                connect: Duration::from_millis(1),
                tls: None,
            }),
        },
        connection: Some(ConnectionId(1)),
        sizes: BodySizes::default(),
        outcome,
    }
}

fn answered(status: u16) -> Outcome {
    Outcome::Response {
        status,
        truncated: false,
    }
}

#[test]
fn records_count_hops_attempts_and_steps_separately() {
    let mut first = AttemptRecord::new(hop_record(answered(302)));
    first.push(hop_record(answered(503)));
    let mut second = AttemptRecord::new(hop_record(answered(302)));
    second.push(hop_record(answered(200)));
    let mut step = StepRecord::new(first);
    step.push(second);

    assert_eq!(step.attempts().len(), 2);
    let hops: usize = step
        .attempts()
        .iter()
        .map(|attempt| attempt.hops().len())
        .sum();
    assert_eq!(hops, 4);
    let outcomes: Vec<Outcome> = step.attempts().iter().map(AttemptRecord::outcome).collect();
    assert_eq!(outcomes, [answered(503), answered(200)]);
}

#[test]
fn new_records_are_never_empty() {
    let attempt = AttemptRecord::new(hop_record(answered(200)));
    assert_eq!(attempt.hops().len(), 1);
    assert_eq!(StepRecord::new(attempt).attempts().len(), 1);
}

#[test]
fn an_ending_after_the_last_hop_is_the_attempts_outcome() {
    for kind in [FailureKind::InvalidRedirect, FailureKind::TooManyRedirects] {
        let mut attempt = AttemptRecord::new(hop_record(answered(302)));
        attempt.end_with(kind, FailureStage::Prepare);
        assert_eq!(attempt.hops().len(), 1);
        assert_eq!(
            attempt.outcome(),
            Outcome::Failed {
                kind,
                stage: FailureStage::Prepare
            }
        );
    }
}

#[test]
fn without_an_ending_an_attempt_reports_its_last_hop() {
    let refused = Outcome::Failed {
        kind: FailureKind::Connect,
        stage: FailureStage::Connect,
    };
    let mut attempt = AttemptRecord::new(hop_record(answered(302)));
    attempt.push(hop_record(refused));
    assert_eq!(attempt.outcome(), refused);
}

#[test]
#[cfg(debug_assertions)]
#[should_panic]
fn pushing_after_an_ending_is_a_bug() {
    let mut attempt = AttemptRecord::new(hop_record(answered(302)));
    attempt.end_with(FailureKind::TooManyRedirects, FailureStage::Prepare);
    attempt.push(hop_record(answered(200)));
}

#[test]
#[cfg(debug_assertions)]
#[should_panic]
fn ending_twice_is_a_bug() {
    let mut attempt = AttemptRecord::new(hop_record(answered(302)));
    attempt.end_with(FailureKind::InvalidRedirect, FailureStage::Prepare);
    attempt.end_with(FailureKind::TooManyRedirects, FailureStage::Prepare);
}

const SECRET: &str = "hunter2";

fn get() -> HttpMethod {
    "GET".parse().expect("GET is a method")
}

/// No planted secret or planted number shows in `debug`, as text or as the
/// decimal byte list that a derived `Debug` prints for a `Vec<u8>`.
fn assert_hidden(debug: &str) {
    for planted in [SECRET, "271828"] {
        assert!(!debug.contains(planted), "{debug}");
        let bytes = format!("{:?}", planted.as_bytes());
        let list = bytes.trim_matches(['[', ']']);
        assert!(!debug.contains(list), "{debug}");
    }
}

fn secret_json() -> JsonValue {
    JsonValue::Object(vec![
        (
            "user".to_string(),
            JsonValue::Array(vec![JsonValue::String(SECRET.to_string())]),
        ),
        (
            "pin".to_string(),
            JsonValue::Number(JsonNumber::Int(271_828)),
        ),
        ("ok".to_string(), JsonValue::Bool(true)),
    ])
}

fn secret_request(url: RequestUrl, body: HttpBody) -> HttpRequest {
    HttpRequest {
        method: get(),
        url,
        query: vec![("page".to_string(), SECRET.to_string())],
        headers: vec![("authorization".to_string(), format!("Bearer {SECRET}"))],
        body: Some(body),
    }
}

#[test]
fn request_debug_hides_every_value() {
    let urls = [
        RequestUrl::Absolute(format!(
            "https://user:{SECRET}@example.test/a?token={SECRET}"
        )),
        RequestUrl::Joined {
            base: format!("https://{SECRET}.example.test"),
            path: format!("/{SECRET}"),
        },
    ];
    let bodies = [
        HttpBody::Json(JsonText::from_value(&secret_json()).unwrap()),
        HttpBody::Text(SECRET.to_string()),
        HttpBody::Form(vec![("password".to_string(), SECRET.to_string())]),
    ];
    for url in &urls {
        for body in &bodies {
            let debug = format!("{:?}", secret_request(url.clone(), body.clone()));
            assert_hidden(&debug);
            for shown in ["GET", "authorization", "page"] {
                assert!(debug.contains(shown), "{debug}");
            }
        }
    }
    let json = format!("{:?}", secret_json());
    assert_hidden(&json);
    assert_eq!(json, "<object of 3>");
    let form = format!("{:?}", bodies[2]);
    assert_hidden(&form);
    assert!(form.contains("password"), "{form}");
}

#[test]
fn json_debug_shows_kinds_and_counts_only() {
    let rows = [
        (JsonValue::Null, "null"),
        (JsonValue::Bool(true), "<boolean>"),
        (JsonValue::Number(JsonNumber::Int(7)), "<number>"),
        (JsonValue::String(SECRET.to_string()), "<string>"),
        (JsonValue::Array(vec![secret_json()]), "<list of 1>"),
        (secret_json(), "<object of 3>"),
    ];
    for (value, want) in rows {
        assert_eq!(format!("{value:?}"), want);
    }
}

#[test]
fn debug_escapes_control_characters_in_names() {
    let name = "x-a\r\nInjected: yes".to_string();
    let request = HttpRequest {
        method: get(),
        url: RequestUrl::Absolute("http://example.test/".to_string()),
        query: vec![(name.clone(), String::new())],
        headers: vec![(name.clone(), String::new())],
        body: Some(HttpBody::Form(vec![(name.clone(), String::new())])),
    };
    let response = HttpResponse {
        status: 200,
        version: WireVersion::Http11,
        headers: vec![(name.clone(), Vec::new())],
        body: Vec::new(),
        truncated: false,
        encoded: false,
    };
    for debug in [format!("{request:?}"), format!("{response:?}")] {
        assert!(!debug.chars().any(char::is_control), "{debug}");
        assert!(debug.contains(r"\r\n"), "{debug}");
    }
}

#[test]
fn debug_counts_multibyte_text_without_slicing() {
    let request = HttpRequest {
        method: get(),
        url: RequestUrl::Joined {
            base: "http://日本.test".to_string(),
            path: "/é".to_string(),
        },
        query: Vec::new(),
        headers: Vec::new(),
        body: Some(HttpBody::Text("héllo".to_string())),
    };
    let debug = format!("{request:?}");
    assert!(
        !debug.contains("héllo") && !debug.contains("日本"),
        "{debug}"
    );
    // "héllo" is 6 bytes. The URL's parts are 18 and 3 bytes.
    assert!(debug.contains('6'), "{debug}");
    assert!(debug.contains("18"), "{debug}");
}

/// The nesting `WorkloadPlan::new` documents as tested on a 2 MiB stack.
const TESTED_NESTING: usize = 1_000;

#[test]
fn json_nested_to_the_tested_bound_works_on_a_small_stack() {
    let debug = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let mut value = JsonValue::String(SECRET.to_string());
            for _ in 0..TESTED_NESTING {
                value = JsonValue::Array(vec![value]);
            }
            let copy = value.clone();
            assert_eq!(copy, value);
            let debug = format!("{value:?}");
            debug
        })
        .expect("the thread starts")
        .join()
        .expect("no stack overflow");
    // `Debug` no longer walks the levels: it shows the outermost list only.
    assert_eq!(debug, "<list of 1>");
}

#[test]
fn every_plan_field_has_an_owner() {
    let step = RequestStep {
        name: None,
        method: get(),
        target: RequestTarget::Url("http://example.test/".parse().expect("a template")),
        query: Vec::new(),
        headers: Vec::new(),
        body: None,
        timeout: Duration::from_secs(1),
        required: true,
        retry: None,
        expect: Expect::default(),
        extract: Vec::new(),
    };
    // No `..` below: a new plan field won't compile until it has an owner here.
    let RequestStep {
        name: _,     // runner and metrics (Phases 3, 6): stays in core as a label
        method: _,   // request: HttpRequest.method
        target: _,   // request: `path` is RequestUrl::Joined, `url` is RequestUrl::Absolute
        query: _,    // request: HttpRequest.query, resolved
        headers: _,  // request: HttpRequest.headers, resolved
        body: _,     // request: HttpBody::Json, Text or Form
        timeout: _,  // driver (P2.2, P2.3): the attempt's limit; each hop gets its deadline
        required: _, // runner (Phase 3)
        retry: _,    // driver (P2.3): the attempt loop
        expect: _,   // runner (Phase 3): checked on the last hop's response
        extract: _,  // runner (Phase 3): read from the last hop's response
    } = step;
    let HttpSettings {
        version: _,           // executor construction (P2.3)
        pool: _,              // executor construction (P2.3); `vu` puts a pool in each session
        timeout: _,           // vush-config: already copied into each request step's `timeout`
        redirects: _,         // driver (P2.2): the hop loop's limit
        cookies: _,           // session (P2.4): false gives no jar
        max_response_size: _, // executor construction (P2.5): caps the body, sets `truncated`
        decompress: _,        // executor construction (P2.5): decoding gzip and br
        tls:
            TlsSettings {
                ca_file: _,  // executor construction (P2.3)
                insecure: _, // executor construction (P2.3)
            },
    } = HttpSettings::default();
    let ResourceLimits {
        max_variables: _,     // runner (Phase 3)
        max_variable_size: _, // runner (Phase 3)
        max_cookies: _,       // session (P2.4): the jar's size
        hook_timeout: _,      // runner (Phase 3)
    } = ResourceLimits::default();
}

fn http_response(status: u16) -> HttpResponse {
    HttpResponse {
        status,
        version: WireVersion::Http11,
        headers: vec![("content-type".to_string(), b"text/plain".to_vec())],
        body: b"ok".to_vec(),
        truncated: false,
        encoded: false,
    }
}

fn hop_ok(status: u16) -> HttpHop {
    HttpHop {
        timing: HopTiming {
            to_headers: Some(Duration::from_millis(4)),
            total: Duration::from_millis(9),
            setup: None,
        },
        connection: Some(ConnectionId(7)),
        sizes: BodySizes {
            sent: 0,
            received: 2,
        },
        outcome: Ok(http_response(status)),
    }
}

fn hop_failed(kind: FailureKind, stage: FailureStage, message: &'static str) -> HttpHop {
    HttpHop {
        timing: HopTiming {
            to_headers: None,
            total: Duration::from_millis(9),
            setup: None,
        },
        connection: None,
        sizes: BodySizes::default(),
        outcome: Err(Failure {
            kind,
            stage,
            message,
        }),
    }
}

#[test]
fn a_5xx_is_a_response_and_a_refused_connection_is_a_failure() {
    let refused = hop_failed(
        FailureKind::Connect,
        FailureStage::Connect,
        "connection refused",
    );
    let cases = [
        (hop_ok(200), answered(200)),
        (hop_ok(503), answered(503)),
        (
            refused,
            Outcome::Failed {
                kind: FailureKind::Connect,
                stage: FailureStage::Connect,
            },
        ),
    ];
    for (hop, outcome) in cases {
        let want = HopRecord {
            timing: hop.timing,
            connection: hop.connection,
            sizes: hop.sizes,
            outcome,
        };
        assert_eq!(hop.record(), want);
    }
}

#[test]
fn a_failed_hop_keeps_its_timing_connection_and_sizes() {
    let failed = hop_failed(FailureKind::Timeout, FailureStage::Body, "no data in time");
    let hop = HttpHop {
        timing: HopTiming {
            to_headers: Some(Duration::from_millis(4)),
            ..failed.timing
        },
        connection: Some(ConnectionId(3)),
        sizes: BodySizes {
            sent: 5,
            received: 3,
        },
        ..failed
    };
    assert_eq!(
        hop.record(),
        HopRecord {
            timing: hop.timing,
            connection: hop.connection,
            sizes: hop.sizes,
            outcome: Outcome::Failed {
                kind: FailureKind::Timeout,
                stage: FailureStage::Body,
            },
        }
    );
}

#[test]
fn a_truncated_body_is_still_a_response() {
    let mut hop = hop_ok(200);
    if let Ok(response) = &mut hop.outcome {
        response.truncated = true;
    }
    assert_eq!(
        hop.record().outcome,
        Outcome::Response {
            status: 200,
            truncated: true
        }
    );
}

#[test]
fn response_and_hop_debug_hide_every_value() {
    let body = format!("{{\"token\": \"{SECRET}\", \"n\": 271828}}").into_bytes();
    let length = body.len().to_string();
    let response = HttpResponse {
        status: 207,
        version: WireVersion::Http2,
        headers: vec![(
            "set-cookie".to_string(),
            format!("sid={SECRET}").into_bytes(),
        )],
        body,
        truncated: false,
        encoded: false,
    };
    let debug = format!("{response:?}");
    assert_hidden(&debug);
    for shown in ["207", "set-cookie", length.as_str()] {
        assert!(debug.contains(shown), "{debug}");
    }
    let hop = HttpHop {
        outcome: Ok(response),
        ..hop_ok(207)
    };
    assert_hidden(&format!("{hop:?}"));
    let failed = hop_failed(
        FailureKind::Tls,
        FailureStage::Connect,
        "certificate not trusted",
    );
    assert_hidden(&format!("{failed:?}"));
    if let Err(failure) = &failed.outcome {
        assert_hidden(&failure.to_string());
    }
}

#[test]
fn response_debug_handles_raw_header_bytes_and_empty_bodies() {
    let response = HttpResponse {
        status: 204,
        version: WireVersion::Http10,
        headers: vec![("x-bin".to_string(), vec![0xff, 0xfe])],
        body: Vec::new(),
        truncated: false,
        encoded: false,
    };
    let debug = format!("{response:?}");
    assert!(debug.contains("x-bin") && debug.contains("204"), "{debug}");
    assert!(!debug.contains("255, 254"), "{debug}");
}

/// Polls a future to completion on this thread. The fake's futures finish
/// on their first poll, so a waker that does nothing is enough.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        std::thread::yield_now();
    }
}

/// What reached a session: one count per `send`.
#[derive(Debug, Clone, Default, PartialEq)]
struct FakeSession {
    sends: u32,
}

/// Answers each `send` with the next scripted hop. `send` is an `async fn`,
/// so its work happens when the future is polled, and a future that is
/// never polled changes nothing. An `async fn` in the impl satisfies the
/// trait's `impl Future + Send` signature, and clippy's `manual_async_fn`
/// rejects the `fn … { async move { … } }` form.
struct ScriptedExecutor {
    script: Mutex<VecDeque<HttpHop>>,
}

impl ScriptedExecutor {
    fn new(hops: Vec<HttpHop>) -> Self {
        Self {
            script: Mutex::new(hops.into()),
        }
    }
}

impl HttpExecutor for ScriptedExecutor {
    type Session = FakeSession;

    fn new_session(&self) -> FakeSession {
        FakeSession::default()
    }

    async fn send(
        &self,
        session: &mut FakeSession,
        _request: &HttpRequest,
        _deadline: Instant,
    ) -> HttpHop {
        session.sends += 1;
        let mut script = self.script.lock().expect("the script lock is not poisoned");
        script.pop_front().expect("a scripted hop for every send")
    }

    /// A 3xx whose `location` is `/next` goes to `http://fake.test/next`. A
    /// 3xx with any other `location` can't be followed. Anything else isn't
    /// a redirect.
    fn follow(
        &self,
        request: &HttpRequest,
        response: &HttpResponse,
    ) -> Result<Option<HttpRequest>, Failure> {
        if !(300..400).contains(&response.status) {
            return Ok(None);
        }
        let location = response.headers.iter().find(|(name, _)| name == "location");
        match location {
            None => Ok(None),
            Some((_, value)) if value.as_slice() == b"/next" => Ok(Some(HttpRequest {
                method: get(),
                url: RequestUrl::Absolute("http://fake.test/next".to_string()),
                query: Vec::new(),
                headers: request.headers.clone(),
                body: None,
            })),
            Some(_) => Err(Failure {
                kind: FailureKind::InvalidRedirect,
                stage: FailureStage::Prepare,
                message: "location is not a URL",
            }),
        }
    }
}

/// Sends `request` once through any executor, using only the trait, with a
/// deadline an hour off, which a conforming executor never refuses as
/// already reached.
fn send_once<E: HttpExecutor>(
    executor: &E,
    session: &mut E::Session,
    request: &HttpRequest,
) -> HttpHop {
    let deadline = Instant::now() + Duration::from_secs(3600);
    block_on(executor.send(session, request, deadline))
}

fn plain_request() -> HttpRequest {
    HttpRequest {
        method: get(),
        url: RequestUrl::Absolute("http://fake.test/".to_string()),
        query: Vec::new(),
        headers: Vec::new(),
        body: None,
    }
}

fn redirect_to(location: &[u8]) -> HttpResponse {
    HttpResponse {
        headers: vec![("location".to_string(), location.to_vec())],
        ..http_response(302)
    }
}

#[test]
fn three_outcomes_come_back_through_the_trait() {
    let executor = ScriptedExecutor::new(vec![
        hop_ok(200),
        hop_ok(503),
        hop_failed(
            FailureKind::Connect,
            FailureStage::Connect,
            "connection refused",
        ),
    ]);
    let mut session = executor.new_session();
    let hops: Vec<HttpHop> = (0..3)
        .map(|_| send_once(&executor, &mut session, &plain_request()))
        .collect();
    assert!(matches!(&hops[1].outcome, Ok(response) if response.status == 503));
    let outcomes: Vec<Outcome> = hops.iter().map(|hop| hop.record().outcome).collect();
    assert_eq!(
        outcomes,
        [
            answered(200),
            answered(503),
            Outcome::Failed {
                kind: FailureKind::Connect,
                stage: FailureStage::Connect,
            },
        ]
    );
    assert_eq!(session, FakeSession { sends: 3 });
}

#[test]
fn follow_gives_the_next_request_nothing_or_a_failure() {
    let executor = ScriptedExecutor::new(Vec::new());
    let request = plain_request();
    let next = executor
        .follow(&request, &redirect_to(b"/next"))
        .expect("the redirect can be followed")
        .expect("a 302 is a redirect");
    assert_eq!(
        next.url,
        RequestUrl::Absolute("http://fake.test/next".to_string())
    );
    assert!(next.query.is_empty());
    assert_eq!(executor.follow(&request, &http_response(200)), Ok(None));
    let failure = executor
        .follow(&request, &redirect_to(b"\xff"))
        .expect_err("a bad location can't be followed");
    assert_eq!(
        (failure.kind, failure.stage),
        (FailureKind::InvalidRedirect, FailureStage::Prepare)
    );
}

#[test]
fn a_rejected_redirect_ends_the_attempt_after_one_hop() {
    let executor = ScriptedExecutor::new(vec![HttpHop {
        outcome: Ok(redirect_to(b"\xff")),
        ..hop_ok(302)
    }]);
    let mut session = executor.new_session();
    let request = plain_request();
    let hop = send_once(&executor, &mut session, &request);
    let mut attempt = AttemptRecord::new(hop.record());
    let response = hop.outcome.as_ref().expect("the hop has a response");
    let failure = executor
        .follow(&request, response)
        .expect_err("the redirect is rejected");
    attempt.end_with(failure.kind, failure.stage);
    assert_eq!(attempt.hops().len(), 1);
    assert_eq!(
        attempt.outcome(),
        Outcome::Failed {
            kind: FailureKind::InvalidRedirect,
            stage: FailureStage::Prepare,
        }
    );
}

/// Copies a session the way core will for `reset_each_iteration`, relying
/// only on the trait's `Clone` bound.
fn snapshot<E: HttpExecutor>(session: &E::Session) -> E::Session {
    session.clone()
}

#[test]
fn a_session_copy_keeps_its_own_state() {
    let executor = ScriptedExecutor::new(vec![hop_ok(200)]);
    let mut session = executor.new_session();
    let copy = snapshot::<ScriptedExecutor>(&session);
    send_once(&executor, &mut session, &plain_request());
    assert_eq!(copy, FakeSession { sends: 0 });
    assert_eq!(session, FakeSession { sends: 1 });
}

fn assert_send<T: Send>(_: &T) {}

/// Compiles only if every executor's `send` future is `Send`.
fn send_future_is_send<E: HttpExecutor>(
    executor: &E,
    session: &mut E::Session,
    request: &HttpRequest,
) {
    let future = executor.send(session, request, Instant::now());
    assert_send(&future);
}

#[test]
fn send_futures_are_send() {
    let executor = ScriptedExecutor::new(Vec::new());
    let mut session = executor.new_session();
    send_future_is_send(&executor, &mut session, &plain_request());
    // The future was dropped without being polled, so nothing was sent.
    assert_eq!(session, FakeSession { sends: 0 });
}
