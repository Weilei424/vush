//! `run_step`'s retry loop over the real executor: a `5xx` answer is tried
//! again on the same session, and so are a status from 600 to 999 and a
//! refused connection.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use vush_core::plan::{HttpVersion, RetryPolicy};
use vush_core::protocol::http::{HttpExecutor, WireVersion};
use vush_core::protocol::{FailureKind, FailureStage, Outcome};
use vush_core::runner::{StepPolicy, StepResult, run_step};

use crate::common::{
    Echo, RealClock, ReplyFuture, TIMEOUT, TestCa, echo, executor, get, refused_port, reply,
    spawn_auto, spawn_gated_h1, spawn_h1, trusting,
};

fn policy(backoff: Duration) -> StepPolicy {
    StepPolicy {
        timeout: TIMEOUT,
        redirects: 0,
        retry: Some(RetryPolicy {
            attempts: 2,
            backoff,
            allow_non_idempotent: false,
        }),
        deadline: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_503_then_a_200_takes_two_attempts_on_one_session() {
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = seen.clone();
    let ca = TestCa::generate();
    let addr = spawn_gated_h1(
        move |_request| {
            let status = if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                503
            } else {
                200
            };
            std::future::ready(reply(status, &[], "x"))
        },
        &ca,
        1,
    )
    .await;
    let executor = trusting(&ca, HttpVersion::Auto);
    let mut session = executor.new_session();

    let result = run_step(
        &executor,
        &RealClock,
        &mut session,
        get(format!("https://{addr}/")),
        &policy(Duration::from_millis(10)),
    )
    .await;

    let attempts = result.record.attempts();
    assert_eq!(attempts.len(), 2);
    let statuses: Vec<u16> = attempts
        .iter()
        .map(|attempt| match attempt.outcome() {
            Outcome::Response { status, .. } => status,
            other => panic!("expected a response, got {other:?}"),
        })
        .collect();
    assert_eq!(statuses, [503, 200]);
    assert_eq!(result.response.unwrap().status, 200);
    let first = attempts[0].hops()[0].connection;
    assert!(first.is_some());
    assert_eq!(first, attempts[1].hops()[0].connection);
    assert_eq!(seen.load(Ordering::SeqCst), 2);
}

/// Each attempt's status, for a step whose attempts all ended in a response.
fn statuses(result: &StepResult) -> Vec<u16> {
    result
        .record
        .attempts()
        .iter()
        .map(|attempt| match attempt.outcome() {
            Outcome::Response { status, .. } => status,
            other => panic!("expected a response, got {other:?}"),
        })
        .collect()
}

/// Runs a step of up to two attempts over each transport, against a
/// plaintext server that answers its first request `first` and every later
/// one `later`. Gives each transport's version, its result and the requests
/// that reached its server.
async fn two_attempts_on_each_transport(
    first: u16,
    later: u16,
) -> Vec<(HttpVersion, StepResult, usize)> {
    let mut results = Vec::new();
    for (version, wire) in [
        (HttpVersion::Http1, WireVersion::Http11),
        (HttpVersion::Http2, WireVersion::Http2),
    ] {
        let seen = Arc::new(AtomicUsize::new(0));
        let counter = seen.clone();
        let addr = spawn_auto(move |_request| {
            let status = if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                first
            } else {
                later
            };
            std::future::ready(reply(status, &[], "x"))
        })
        .await;
        let executor = executor(version);
        let mut session = executor.new_session();

        let result = run_step(
            &executor,
            &RealClock,
            &mut session,
            get(format!("http://{addr}/")),
            &policy(Duration::ZERO),
        )
        .await;

        let response = result.response.as_ref().expect("a response");
        assert_eq!(response.version, wire, "{version:?}");
        results.push((version, result, seen.load(Ordering::SeqCst)));
    }
    results
}

/// RFC 9110 §15: a client should treat a status outside 100 to 599 as a
/// `5xx`. hyper and h2 hand over any status from 100 to 999, so a `600` is
/// retried on either transport.
#[tokio::test(flavor = "multi_thread")]
async fn a_600_then_a_200_takes_two_attempts() {
    for (version, result, seen) in two_attempts_on_each_transport(600, 200).await {
        assert_eq!(statuses(&result), [600, 200], "{version:?}");
        assert_eq!(result.response.unwrap().status, 200, "{version:?}");
        assert_eq!(seen, 2, "{version:?}");
    }
}

/// A `600` keeps its status: the last attempt's is the step's response.
#[tokio::test(flavor = "multi_thread")]
async fn a_600_on_both_attempts_is_the_response() {
    for (version, result, seen) in two_attempts_on_each_transport(600, 600).await {
        assert_eq!(statuses(&result), [600, 600], "{version:?}");
        assert_eq!(result.response.unwrap().status, 600, "{version:?}");
        assert_eq!(seen, 2, "{version:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_port_is_tried_twice() {
    let refused = refused_port();
    let executor = executor(HttpVersion::Auto);
    let mut session = executor.new_session();

    let result = run_step(
        &executor,
        &RealClock,
        &mut session,
        get(format!("http://{}/", refused.addr)),
        &policy(Duration::ZERO),
    )
    .await;

    let attempts = result.record.attempts();
    assert_eq!(attempts.len(), 2);
    for attempt in attempts {
        assert_eq!(
            attempt.outcome(),
            Outcome::Failed {
                kind: FailureKind::Connect,
                stage: FailureStage::Connect,
            }
        );
    }
    assert!(result.response.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_sees_cookies_from_the_failed_attempt() {
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = seen.clone();
    let addr = spawn_h1(move |request| -> ReplyFuture {
        if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            Box::pin(std::future::ready(reply(
                503,
                &[("set-cookie", "tried=1")],
                "",
            )))
        } else {
            echo(request)
        }
    })
    .await;
    let executor = executor(HttpVersion::Auto);
    let mut session = executor.new_session();

    let result = run_step(
        &executor,
        &RealClock,
        &mut session,
        get(format!("http://{addr}/")),
        &policy(Duration::ZERO),
    )
    .await;

    assert_eq!(result.record.attempts().len(), 2);
    let echoed = Echo::of_response(result.response.as_ref().expect("a response"));
    assert_eq!(echoed.values("cookie"), ["tried=1"]);
}
