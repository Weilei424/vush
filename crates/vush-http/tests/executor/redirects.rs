//! Redirects followed by core's `run_attempt` through the real executor.

use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Frame;
use hyper::header::{CONTENT_LENGTH, HOST, HeaderValue};

use vush_core::plan::HttpVersion;
use vush_core::protocol::http::{HttpExecutor, HttpRequest};
use vush_core::protocol::{FailureKind, FailureStage, Outcome};
use vush_core::runner::{AttemptResult, Timer, run_attempt};
use vush_http::Executor;

use crate::common::{
    BULK, BoxError, Echo, MIB, RealClock, ReplyFuture, TIMEOUT, TestCa, echo, executor, get,
    json_a_1, method, pairs, redirecting, reply, spawn_gated_h1, spawn_h1, trusting,
};

async fn attempt(executor: &Executor, request: HttpRequest, redirects: u32) -> AttemptResult {
    attempt_within(executor, request, redirects, TIMEOUT).await
}

/// [`attempt`], within `timeout` rather than [`TIMEOUT`].
async fn attempt_within(
    executor: &Executor,
    request: HttpRequest,
    redirects: u32,
    timeout: Duration,
) -> AttemptResult {
    let mut session = executor.new_session();
    run_attempt(
        executor,
        &RealClock,
        &mut session,
        &request,
        timeout,
        redirects,
    )
    .await
}

fn status(result: &AttemptResult) -> u16 {
    result.response.as_ref().expect("a response").status
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chain_is_followed_hop_by_hop() {
    let addr = spawn_h1(redirecting(&[
        ("/a", 302, "/b"),
        ("/b", 302, "/c"),
        ("/c", 200, ""),
    ]))
    .await;
    let executor = executor(HttpVersion::Auto);
    let result = attempt(&executor, get(format!("http://{addr}/a")), 5).await;
    assert_eq!(result.record.hops().len(), 3);
    assert_eq!(status(&result), 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn post_becomes_get_on_302() {
    let addr = spawn_h1(redirecting(&[("/form", 302, "/echo")])).await;
    let executor = executor(HttpVersion::Auto);
    let mut request = get(format!("http://{addr}/form"));
    request.method = method("POST");
    request.body = Some(json_a_1());
    let result = attempt(&executor, request, 5).await;
    let echo = Echo::of_response(result.response.as_ref().expect("a response"));
    assert_eq!(echo.method, "GET");
    assert!(echo.values("content-type").is_empty());
    assert!(echo.body.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_307_keeps_method_and_body() {
    let addr = spawn_h1(redirecting(&[("/form", 307, "/echo")])).await;
    let executor = executor(HttpVersion::Auto);
    let mut request = get(format!("http://{addr}/form"));
    request.method = method("POST");
    request.body = Some(json_a_1());
    let result = attempt(&executor, request, 5).await;
    let echo = Echo::of_response(result.response.as_ref().expect("a response"));
    assert_eq!(echo.method, "POST");
    assert_eq!(echo.body, br#"{"a":1}"#);
    assert_eq!(echo.values("content-type"), vec!["application/json"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_loop_ends_with_too_many_redirects() {
    let addr = spawn_h1(redirecting(&[("/loop", 302, "/loop")])).await;
    let executor = executor(HttpVersion::Auto);
    let result = attempt(&executor, get(format!("http://{addr}/loop")), 3).await;
    assert_eq!(result.record.hops().len(), 4);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::TooManyRedirects,
            stage: FailureStage::Prepare
        }
    );
}

/// The real clock, ahead by `ahead_secs`, which a test's server moves on.
/// It runs ahead of the executor's clock, tokio's, on purpose, against the
/// rule that the timer and the executor read one clock: core sees time run
/// out between hops while each hop still has time left. Its tests check
/// only core's checks.
struct Ahead {
    ahead_secs: Arc<AtomicU64>,
}

impl Timer for Ahead {
    async fn sleep(&self, _duration: Duration) {
        unreachable!("run_attempt never waits")
    }

    async fn sleep_until(&self, _deadline: Instant) {
        unreachable!("run_attempt never waits")
    }

    fn now(&self) -> Instant {
        Instant::now() + Duration::from_secs(self.ahead_secs.load(Ordering::SeqCst))
    }
}

/// The attempt's clock is the caller's: time that passes on it outside the
/// hops counts. Here the server moves the clock 20 s on with each request, so
/// after the third hop a 50 s attempt has no time left, and the fourth
/// request is never sent. No test time passes.
#[tokio::test(flavor = "multi_thread")]
async fn the_callers_clock_times_the_whole_chain() {
    let ahead_secs = Arc::new(AtomicU64::new(0));
    let received = Arc::new(AtomicUsize::new(0));
    let (moved, counted) = (ahead_secs.clone(), received.clone());
    let addr = spawn_h1(move |_request| {
        counted.fetch_add(1, Ordering::SeqCst);
        moved.fetch_add(20, Ordering::SeqCst);
        std::future::ready(reply(307, &[("location", "/loop")], ""))
    })
    .await;
    let executor = executor(HttpVersion::Auto);
    let mut session = executor.new_session();
    let clock = Ahead { ahead_secs };
    let request = get(format!("http://{addr}/loop"));
    let fifty = Duration::from_secs(50);
    let result = run_attempt(&executor, &clock, &mut session, &request, fifty, 5).await;
    assert_eq!(result.record.hops().len(), 3);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::Timeout,
            stage: FailureStage::Prepare
        }
    );
    assert!(result.response.is_none());
    assert_eq!(received.load(Ordering::SeqCst), 3);
}

/// The response that ends a chain is checked against the caller's clock
/// too. Two redirects lead to a `200`, but the server moves the clock 20 s on
/// with each request, so the `200` comes at 60 s, past the 50 s attempt, and
/// is a timeout. No test time passes.
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_that_ends_past_the_callers_deadline_is_a_timeout() {
    let ahead_secs = Arc::new(AtomicU64::new(0));
    let received = Arc::new(AtomicUsize::new(0));
    let (moved, counted) = (ahead_secs.clone(), received.clone());
    let routes = redirecting(&[("/a", 307, "/b"), ("/b", 307, "/c")]);
    let addr = spawn_h1(move |request| {
        counted.fetch_add(1, Ordering::SeqCst);
        moved.fetch_add(20, Ordering::SeqCst);
        routes(request)
    })
    .await;
    let executor = executor(HttpVersion::Auto);
    let mut session = executor.new_session();
    let clock = Ahead { ahead_secs };
    let request = get(format!("http://{addr}/a"));
    let fifty = Duration::from_secs(50);
    let result = run_attempt(&executor, &clock, &mut session, &request, fifty, 5).await;
    assert_eq!(result.record.hops().len(), 3);
    assert_eq!(
        result.record.hops()[2].outcome,
        Outcome::Response {
            status: 200,
            truncated: false
        }
    );
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::Timeout,
            stage: FailureStage::Prepare
        }
    );
    assert!(result.response.is_none());
    assert_eq!(received.load(Ordering::SeqCst), 3);
}

/// A body that sends a few bytes of the 100 its head promises and then
/// fails, so the server closes the connection mid-body. Between the two it
/// waits one poll, waking itself, so hyper writes the head and those bytes
/// out before it learns of the failure.
struct CutShort {
    polls: u8,
}

impl hyper::body::Body for CutShort {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        self.polls += 1;
        match self.polls {
            1 => Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"partial"))))),
            2 => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            _ => Poll::Ready(Some(Err("cut short".into()))),
        }
    }
}

/// A hop that fails once the caller's deadline has passed ends the attempt
/// as a timeout, in the stage the hop failed in. Here the server moves the
/// clock 20 s on, past the 10 s attempt, and then cuts the body short: the
/// hop fails as `connection_closed` in `body`, and the attempt as `timeout`
/// in `body`. No test time passes.
#[tokio::test(flavor = "multi_thread")]
async fn a_hop_that_fails_past_the_callers_deadline_is_a_timeout() {
    let ahead_secs = Arc::new(AtomicU64::new(0));
    let moved = ahead_secs.clone();
    let addr = spawn_h1(move |_request| {
        moved.fetch_add(20, Ordering::SeqCst);
        let mut response = hyper::Response::new(CutShort { polls: 0 }.boxed());
        response
            .headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from_static("100"));
        std::future::ready(response)
    })
    .await;
    let executor = executor(HttpVersion::Auto);
    let mut session = executor.new_session();
    let clock = Ahead { ahead_secs };
    let request = get(format!("http://{addr}/cut"));
    let ten = Duration::from_secs(10);
    let result = run_attempt(&executor, &clock, &mut session, &request, ten, 5).await;
    assert_eq!(result.record.hops().len(), 1);
    assert_eq!(
        result.record.hops()[0].outcome,
        Outcome::Failed {
            kind: FailureKind::ConnectionClosed,
            stage: FailureStage::Body
        }
    );
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::Timeout,
            stage: FailureStage::Body
        }
    );
    assert!(result.response.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn redirects_zero_returns_the_302() {
    let addr = spawn_h1(redirecting(&[("/a", 302, "/b")])).await;
    let executor = executor(HttpVersion::Auto);
    let result = attempt(&executor, get(format!("http://{addr}/a")), 0).await;
    assert_eq!(result.record.hops().len(), 1);
    assert_eq!(status(&result), 302);
}

#[tokio::test(flavor = "multi_thread")]
async fn credentials_stay_behind_on_another_origin() {
    let b = spawn_h1(echo).await;
    let location = format!("http://{b}/echo");
    let a = spawn_h1(redirecting(&[("/start", 302, location.as_str())])).await;
    let executor = executor(HttpVersion::Auto);
    let mut request = get(format!("http://{a}/start"));
    request.headers = pairs(&[
        ("Authorization", "Bearer t"),
        ("Cookie", "c=1"),
        ("X-Keep", "1"),
    ]);
    let result = attempt(&executor, request, 5).await;
    assert_eq!(result.record.hops().len(), 2);
    let echo = Echo::of_response(result.response.as_ref().expect("a response"));
    assert_eq!(echo.values("x-keep"), vec!["1"]);
    assert!(echo.values("authorization").is_empty());
    assert!(echo.values("cookie").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_location_ends_with_invalid_redirect() {
    let addr = spawn_h1(redirecting(&[("/a", 302, "ftp://h/")])).await;
    let executor = executor(HttpVersion::Auto);
    let result = attempt(&executor, get(format!("http://{addr}/a")), 5).await;
    assert_eq!(result.record.hops().len(), 1);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::InvalidRedirect,
            stage: FailureStage::Prepare
        }
    );
}

/// `http::Uri` holds at most 65,534 bytes, so this `Location` resolves to a
/// URL the next hop can't send.
#[tokio::test(flavor = "multi_thread")]
async fn a_location_too_long_to_send_ends_on_the_first_hop() {
    let received = Arc::new(AtomicUsize::new(0));
    let counted = received.clone();
    let location = format!("/{}", "a".repeat(70_000));
    let addr = spawn_h1(move |_request| {
        counted.fetch_add(1, Ordering::SeqCst);
        let location = location.clone();
        async move { reply(302, &[("location", &location)], "") }
    })
    .await;
    let executor = executor(HttpVersion::Auto);
    let result = attempt(&executor, get(format!("http://{addr}/a")), 5).await;
    assert_eq!(result.record.hops().len(), 1);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::InvalidRedirect,
            stage: FailureStage::Prepare
        }
    );
    assert!(result.response.is_none());
    assert_eq!(received.load(Ordering::SeqCst), 1);
}

/// Codex's fourth review of P3.2. The URL parser skips the empty authority
/// in `http:///127.0.0.1:<port>/next` and reads the next segment as the
/// host, so the redirect went back to the server. It now fails as
/// `invalid_redirect` on the first hop, and the server never sees `/next`.
#[tokio::test(flavor = "multi_thread")]
async fn a_location_with_an_empty_authority_ends_on_the_first_hop() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let addr = spawn_h1(move |request| {
        let path = request.uri().path().to_owned();
        log.lock().unwrap().push(path.clone());
        let host = request.headers()[HOST].to_str().unwrap().to_owned();
        async move {
            match path.as_str() {
                "/a" => reply(302, &[("location", &format!("http:///{host}/next"))], ""),
                _ => reply(200, &[], ""),
            }
        }
    })
    .await;
    let executor = executor(HttpVersion::Auto);
    let result = attempt(&executor, get(format!("http://{addr}/a")), 5).await;
    assert_eq!(result.record.hops().len(), 1);
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::InvalidRedirect,
            stage: FailureStage::Prepare
        }
    );
    assert!(result.response.is_none());
    assert_eq!(*seen.lock().unwrap(), ["/a"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_redirect_body_keeps_its_connection() {
    let ca = TestCa::generate();
    let addr = spawn_gated_h1(
        |request| -> ReplyFuture {
            if request.uri().path() == "/big" {
                Box::pin(async move {
                    reply(302, &[("location", "/echo")], vec![b'x'; 2 * MIB as usize])
                })
            } else {
                echo(request)
            }
        },
        &ca,
        1,
    )
    .await;
    let executor = trusting(&ca, HttpVersion::Http1);
    let result = attempt_within(&executor, get(format!("https://{addr}/big")), 5, BULK).await;
    let hops = result.record.hops();
    assert_eq!(hops.len(), 2);
    assert_eq!(hops[0].sizes.received, 2 * MIB);
    assert!(hops[0].connection.is_some());
    assert_eq!(hops[0].connection, hops[1].connection);
    assert_eq!(status(&result), 200);
}
