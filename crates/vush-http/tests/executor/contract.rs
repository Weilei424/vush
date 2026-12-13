//! The `HttpExecutor` contract's eight points against the real executor, in
//! order. A point already covered elsewhere has a pointer to its tests.

use std::future::Future;
use std::path::Path;
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use rustls::RootCertStore;
use vush_core::plan::{HttpSettings, HttpVersion, PoolScope, ResourceLimits};
use vush_core::protocol::http::{HttpBody, HttpExecutor, HttpHop};
use vush_core::protocol::{Failure, FailureKind, FailureStage, Outcome};
use vush_core::runner::{Timer, run_attempt};
use vush_http::Executor;

use crate::common::{
    BODY_DELAY, CountingListener, CountingServer, DropAt, Dropper, Echo, Frozen, HEAD_DELAY,
    LOCALHOST, MIB, NO_DIR, RealClock, TIMEOUT, TestCa, after_two_arrivals, bad_content_length,
    both_framings, close_after_head, early_hints_then_ok, echo, executor, expire, failure,
    garbage_status, get, h2_16_103s_then_200, h2_101_alone, h2_101_then_200, h2_103_then_200,
    h2_103s_split_by_the_upload, h2_1000_103s_then_200, h2_data_on_stream_zero,
    h2_goaway_before_response, http_reply_to_tls, method, pairs, poll_once, redirecting,
    refused_port, response, send, send_within, settings, short_body_then_close, spawn_h1,
    spawn_h1_dropper, spawn_h2_17_103s_then_an_ended_200, spawn_h2_101_on_an_open_stream,
    spawn_h2_103s_alone, spawn_h2_dropper, spawn_h2_mover, spawn_h2_mover_tls,
    spawn_h2_silent_on_stream_3, spawn_raw, spawn_silent_after_head, spawn_slow_reply, spawn_tls,
    spawn_upload_staller, switching_protocols, switching_protocols_bare, trusting,
    two_content_lengths, until, within,
};

// ---- Point 1: one hop per call ----
//
// See also `invalid_requests_send_nothing` in `failures.rs`.

#[tokio::test(flavor = "multi_thread")]
async fn one_send_reaches_the_server_once() {
    let server = CountingServer::spawn().await;
    let executor = executor(HttpVersion::Http1);

    let moved = send(&executor, &get(format!("http://{}/moved", server.addr))).await;
    assert_eq!(response(&moved).status, 302);
    assert_eq!(server.hits("/moved"), 1);
    assert_eq!(server.hits("/target"), 0);

    let busy = send(&executor, &get(format!("http://{}/busy", server.addr))).await;
    assert_eq!(response(&busy).status, 503);
    assert_eq!(server.hits("/busy"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_informational_response_is_not_the_hops_response() {
    let addr = spawn_raw(early_hints_then_ok).await;
    let hop = send(
        &executor(HttpVersion::Http1),
        &get(format!("http://{addr}/")),
    )
    .await;
    let got = response(&hop);
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b"ok");

    // Over HTTP/2, an interim response other than `101` is skipped too.
    let addr = spawn_raw(h2_103_then_200).await;
    let hop = send(
        &executor(HttpVersion::Http2),
        &get(format!("http://{addr}/")),
    )
    .await;
    let got = response(&hop);
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b"ok");
}

/// How a hop fails at one interim response past its cap.
fn too_many_interims() -> Failure {
    Failure {
        kind: FailureKind::Protocol,
        stage: FailureStage::Headers,
        message: "the server sent too many interim responses",
    }
}

/// Codex's case. Over HTTP/2, a hop skips up to 16 interim responses, and
/// the `200` after them is its response. One more fails it as `protocol` in
/// `headers`, with its own text, even with a final response behind it.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_hop_skips_at_most_16_interim_responses() {
    let addr = spawn_raw(h2_16_103s_then_200).await;
    let hop = send(
        &executor(HttpVersion::Http2),
        &get(format!("http://{addr}/")),
    )
    .await;
    let got = response(&hop);
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b"ok");

    let addr = spawn_raw(h2_1000_103s_then_200).await;
    let hop = send(
        &executor(HttpVersion::Http2),
        &get(format!("http://{addr}/")),
    )
    .await;
    assert_eq!(hop.outcome, Err(too_many_interims()));
}

/// The cap counts over the hop's whole exchange, not one poll. The server
/// sends 10 interim responses, and 7 more only once the upload shows the
/// hop has looked at the first 10, so the 17th reaches it in a later poll
/// and fails it all the same, though the server then sends a `200`. One
/// thread runs the hop, h2 and the server, so the 7 can't reach the hop
/// within the poll that sent the upload's bytes.
#[tokio::test(flavor = "current_thread")]
async fn the_http2_interim_cap_counts_across_polls() {
    let addr = spawn_raw(h2_103s_split_by_the_upload).await;
    let mut request = get(format!("http://{addr}/"));
    request.method = method("POST");
    request.body = Some(HttpBody::Text("x".repeat(66_535)));
    let hop = send(&executor(HttpVersion::Http2), &request).await;
    assert_eq!(hop.outcome, Err(too_many_interims()));
    assert!(hop.sizes.sent > 65_535, "the upload moved");
}

/// Codex's case. A server that sends interim responses without end, here
/// 1,000 and no final response, fails the hop at the 17th, long before its
/// 30 s timeout: a cap that didn't hold would end it as `timeout`. No final
/// response came, so the stream is still open, and the client resets it
/// with `ENHANCE_YOUR_CALM` (0xb). The connection still serves the next hop.
#[tokio::test(flavor = "multi_thread")]
async fn endless_http2_interim_responses_fail_the_hop_and_spare_the_connection() {
    let server = spawn_h2_103s_alone(1_000).await;
    let executor = executor(HttpVersion::Http2);
    let request = get(format!("http://{}/", server.addr));
    let first = send_within(&executor, &request, Duration::from_secs(30)).await;
    assert_eq!(first.outcome, Err(too_many_interims()));

    let second = send(&executor, &request).await;
    let got = response(&second);
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b"ok");
    assert!(first.connection.is_some());
    assert_eq!(first.connection, second.connection);
    // A guard against a hang, not a timing.
    let code = tokio::time::timeout(TIMEOUT, server.code())
        .await
        .expect("the server saw a reset or the close");
    assert_eq!(code, Some(0xb));
}

/// Codex's case. The reset at the 17th interim response goes out only while
/// the stream is still open. The server sends 17 `103`s, then a `200` that
/// ends the stream, then a `PING`, and the hop is left unpolled from the
/// moment its request is out until the client has acknowledged the `PING`:
/// h2 reads one connection's frames in order, so by then it has read the
/// `200`, and the stream has ended both ways. The hop then fails at the 17th
/// all the same, as `protocol` in `headers` with the cap's text, but h2
/// sends no reset for an ended stream: the next request reuses the
/// connection, and the server reads no `RST_STREAM` on stream 1 at any
/// point up to the connection's close, which the test brings about by
/// dropping the executor.
#[tokio::test(flavor = "multi_thread")]
async fn past_the_http2_interim_cap_an_ended_stream_gets_no_reset() {
    let mut server = spawn_h2_17_103s_then_an_ended_200().await;
    let executor = executor(HttpVersion::Http2);
    let request = get(format!("http://{}/", server.addr));
    let mut session = executor.new_session();
    let mut first = Box::pin(executor.send(&mut session, &request, within(TIMEOUT)));
    // Biased: a hop that has ended always wins, so it fails the test even
    // when the server's signal is ready too.
    tokio::select! {
        biased;
        _ = &mut first => panic!("the hop ended before any answer"),
        () = server.opened() => {}
    }
    server.answer();
    // A guard against a hang, not a timing.
    tokio::time::timeout(TIMEOUT, server.pinged())
        .await
        .expect("the client acknowledged the PING");
    let first = first.await;
    assert_eq!(first.outcome, Err(too_many_interims()));

    let second = send(&executor, &request).await;
    let got = response(&second);
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b"ok");
    assert!(first.connection.is_some());
    assert_eq!(first.connection, second.connection);
    // With the session and then the executor gone, h2 closes the
    // connection, which ends the server's read, so a reset sent at any point
    // before the close is counted.
    drop(session);
    drop(executor);
    // A guard against a hang, not a timing.
    let resets = tokio::time::timeout(TIMEOUT, server.resets())
        .await
        .expect("the connection closed");
    assert_eq!(resets, Vec::<u32>::new(), "a reset reached stream 1");
}

/// Codex's case. A server switches protocols only when the request asks,
/// with `Upgrade`, which `prepare` refuses (RFC 9110 §7.8 and §15.2.2). So
/// a `101` is never the hop's response: it fails as `protocol` in
/// `headers`, whether or not it names a protocol, and the jar keeps no
/// cookie from it. hyper takes a `101` as the end of HTTP/1.1 on its
/// connection, which is never handed out again: the next hop to the server
/// gets a new connection, and its answer.
#[tokio::test(flavor = "multi_thread")]
async fn an_unasked_switch_of_protocols_fails_in_headers() {
    let cookies = spawn_h1(echo).await;
    for version in [HttpVersion::Http1, HttpVersion::Auto] {
        for (name, fixture) in [
            ("named", switching_protocols as fn(_) -> _),
            ("bare", switching_protocols_bare),
        ] {
            let addr = spawn_raw(fixture).await;
            let executor = executor(version);
            let mut session = executor.new_session();
            let switched = executor
                .send(
                    &mut session,
                    &get(format!("http://{addr}/switch")),
                    within(TIMEOUT),
                )
                .await;
            assert_eq!(
                failed(&switched),
                &Failure {
                    kind: FailureKind::Protocol,
                    stage: FailureStage::Headers,
                    message: "the response broke HTTP rules",
                },
                "{version:?} {name}"
            );
            assert!(switched.connection.is_some(), "{version:?} {name}");

            let next = executor
                .send(
                    &mut session,
                    &get(format!("http://{addr}/")),
                    within(TIMEOUT),
                )
                .await;
            let got = response(&next);
            assert_eq!(got.status, 200, "{version:?} {name}");
            assert_eq!(got.body, b"ok", "{version:?} {name}");
            assert_ne!(next.connection, switched.connection, "{version:?} {name}");

            let seen = executor
                .send(
                    &mut session,
                    &get(format!("http://{cookies}/")),
                    within(TIMEOUT),
                )
                .await;
            assert_eq!(
                Echo::of(&seen).values("cookie"),
                Vec::<&str>::new(),
                "{version:?} {name}"
            );
        }
    }
}

/// Codex's case, over HTTP/2, which has no `101` (RFC 9113 §8.6). h2 would
/// skip one as an interim response, so the hop looks at each interim
/// response first: a `101` fails it as `protocol` in `headers`, whether a
/// final response follows or the `101` ends the stream. On a stream still
/// open, the client resets it with `PROTOCOL_ERROR` (0x1). A `101` is never
/// the hop's response.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_101_is_never_the_hops_response() {
    let switched = Failure {
        kind: FailureKind::Protocol,
        stage: FailureStage::Headers,
        message: "the response broke HTTP rules",
    };
    for (name, fixture) in [
        ("then 200", h2_101_then_200 as fn(_) -> _),
        ("alone", h2_101_alone),
    ] {
        let addr = spawn_raw(fixture).await;
        let hop = send(
            &executor(HttpVersion::Http2),
            &get(format!("http://{addr}/")),
        )
        .await;
        assert_eq!(failed(&hop), &switched, "{name}");
    }

    let server = spawn_h2_101_on_an_open_stream().await;
    let executor = executor(HttpVersion::Http2);
    let hop = send(&executor, &get(format!("http://{}/", server.addr))).await;
    assert_eq!(failed(&hop), &switched);
    // With the executor gone, h2 closes the connection, which ends the
    // server's read if no reset came first.
    drop(executor);
    // A guard against a hang, not a timing.
    let code = tokio::time::timeout(TIMEOUT, server.code())
        .await
        .expect("the server saw a reset or the close");
    assert_eq!(code, Some(0x1));
}

// ---- Point 2: finite time ----
//
// See also the stage timeouts in `failures.rs`.

/// `send` takes its deadline as it is given, on tokio's clock, and adds no
/// time of its own. The clock is frozen, and moves on between the caller's
/// reading of the deadline and its call to `send`, as a caller paused there
/// would see. A `send` called past its deadline fails as `timeout` in
/// `prepare`, and the server sees nothing. One called before its deadline
/// ends at it, however late it was called.
#[tokio::test(start_paused = true)]
async fn a_send_keeps_to_the_deadline_it_is_given() {
    let _frozen = Frozen::new();
    let server = CountingServer::spawn().await;
    let executor = executor(HttpVersion::Http1);
    let mut session = executor.new_session();
    let deadline = RealClock.now() + Duration::from_secs(1);
    tokio::time::advance(Duration::from_secs(2)).await;
    let late = get(format!("http://{}/late", server.addr));
    let hop = executor.send(&mut session, &late, Some(deadline)).await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Prepare));
    assert_eq!(hop.connection, None);
    assert_eq!(hop.sizes.sent, 0);
    assert_eq!(server.hits("/late"), 0);

    let mut silent = spawn_silent_after_head().await;
    let request = get(format!("http://{}/", silent.addr));
    let deadline = RealClock.now() + Duration::from_millis(300);
    tokio::time::advance(Duration::from_millis(100)).await;
    let mut hop = pin!(executor.send(&mut session, &request, Some(deadline)));
    until(&mut hop, silent.head_read()).await;
    let hop = expire(hop, Duration::from_millis(200)).await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Headers));
}

/// The server's two waits are on a frozen clock, and the test moves it past
/// each once the server has started it. The server starts its second wait
/// only once the client has read the head, and [`until`] polls the hop
/// before it gives the server's signal, so the hop takes the head before the
/// test moves the clock again: exactly [`HEAD_DELAY`] in, and it ends
/// exactly [`BODY_DELAY`] later.
#[tokio::test(start_paused = true)]
async fn a_slow_response_still_succeeds_and_times_its_parts() {
    let _frozen = Frozen::new();
    let mut server = spawn_slow_reply().await;
    let executor = executor(HttpVersion::Http2);
    let request = get(format!("http://{}/", server.addr));
    let mut hop = pin!(send(&executor, &request));
    until(&mut hop, server.waiting()).await;
    tokio::time::advance(HEAD_DELAY).await;
    until(&mut hop, server.waiting()).await;
    tokio::time::advance(BODY_DELAY).await;
    let hop = hop.await;
    assert_eq!(response(&hop).body, b"helloworld");
    assert_eq!(hop.timing.to_headers, Some(HEAD_DELAY), "{:?}", hop.timing);
    assert_eq!(
        hop.timing.total,
        HEAD_DELAY + BODY_DELAY,
        "{:?}",
        hop.timing
    );
}

/// An HTTP/2 hop whose server takes the request and never sends a head
/// fails as `timeout` in `headers`, no sooner than its deadline, and the
/// next hop reuses the connection and gets its response.
///
/// A warm-up hop sets the connection up first. The clock is frozen, and the
/// test moves it to the timed hop's deadline only once the server has read
/// that hop's request on stream 3, so the hop was in `headers` by then,
/// however slow the connect, the server or the test's thread.
#[tokio::test(start_paused = true)]
async fn an_http2_hop_with_no_head_times_out_in_headers_and_spares_the_connection() {
    let _frozen = Frozen::new();
    let mut server = spawn_h2_silent_on_stream_3().await;
    let executor = executor(HttpVersion::Http2);
    let request = get(format!("http://{}/", server.addr));
    let warm_up = send(&executor, &request).await;
    let got = response(&warm_up);
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b"ok");

    // On stream 3, which the server never answers.
    let timeout = Duration::from_millis(300);
    let mut short = pin!(send_within(&executor, &request, timeout));
    until(&mut short, server.opened()).await;
    let timed = expire(short, timeout).await;
    assert_eq!(
        failure(&timed),
        (FailureKind::Timeout, FailureStage::Headers)
    );
    assert!(timed.timing.total >= timeout, "{:?}", timed.timing);

    let next = send(&executor, &request).await;
    let got = response(&next);
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b"ok");
    assert!(warm_up.connection.is_some());
    assert_eq!(timed.connection, warm_up.connection);
    assert_eq!(next.connection, warm_up.connection);
}

/// The clock is frozen, and the test moves it to the hop's deadline only
/// once the server has read part of the declared body and stopped reading,
/// so the body was being sent. Loopback socket buffers hold far less than
/// the other 31 MiB, so the upload was still incomplete.
#[tokio::test(start_paused = true)]
async fn a_stalled_upload_times_out_in_headers() {
    let _frozen = Frozen::new();
    let mut staller = spawn_upload_staller().await;
    let mut request = get(format!("http://{}/", staller.addr));
    request.method = method("POST");
    request.body = Some(HttpBody::Text("x".repeat(32 << 20)));
    let timeout = Duration::from_millis(500);

    let executor = executor(HttpVersion::Http1);
    let mut hop = pin!(send_within(&executor, &request, timeout));
    let stopped = until(&mut hop, staller.stopped()).await;
    let hop = expire(hop, timeout).await;

    assert_eq!(stopped.declared, 32 << 20);
    assert!(stopped.read >= MIB, "{}", stopped.read);
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Headers));
    assert_eq!(hop.timing.to_headers, None);
    assert!(hop.timing.total >= timeout, "{:?}", hop.timing);
}

/// An HTTP/1.1 executor whose `http.timeout`, and so its stall limit, is
/// `limit`.
fn http1_executor_with_timeout(limit: Duration) -> Executor {
    let settings = HttpSettings {
        timeout: limit,
        ..settings(HttpVersion::Http1, MIB)
    };
    Executor::with_roots(
        &settings,
        &ResourceLimits::default(),
        Path::new(NO_DIR),
        RootCertStore::empty(),
    )
    .unwrap()
}

/// Advances a frozen clock by `limit` at a time until `future` ends, at most
/// `steps` times, and then waits for it to end. A connection's stall limit
/// counts from its write's first wait, which neither the server nor the hop
/// shows, so a test can't wait for that wait to begin and then advance once.
/// Each advance lets the connection's task run, so a write that waits by one
/// step has run out of time by the next.
async fn step<F: Future + Unpin>(mut future: F, limit: Duration, steps: u32) -> F::Output {
    for _ in 0..steps {
        tokio::time::advance(limit).await;
        if let Poll::Ready(output) = poll_once(&mut future).await {
            return output;
        }
    }
    future.await
}

/// The clock is frozen. Once the server has stopped reading, the test moves
/// it to the hop's deadline, which is also the limit, and then on two limits
/// more, a limit at a time (see [`step`]), before the server reads again:
/// it can't see the client close without reading.
#[tokio::test(start_paused = true)]
async fn a_stalled_upload_closes_its_connection() {
    let _frozen = Frozen::new();
    let mut staller = spawn_upload_staller().await;
    let mut request = get(format!("http://{}/", staller.addr));
    request.method = method("POST");
    request.body = Some(HttpBody::Text("x".repeat(32 << 20)));
    // The pool's longest timeout, so its writes may stall this long.
    let limit = Duration::from_millis(500);
    let executor = http1_executor_with_timeout(limit);

    let mut hop = pin!(send_within(&executor, &request, limit));
    until(&mut hop, staller.stopped()).await;
    let hop = expire(hop, limit).await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Headers));

    for _ in 0..2 {
        tokio::time::advance(limit).await;
    }
    let total = staller.rest().await;
    assert!(total < 32 << 20, "{total}");
}

/// The clock is frozen. Once the server has stopped reading, the test moves
/// it on a limit at a time (see [`step`]) until the hop ends. It ends by its
/// 5 s deadline, 17 steps, at the latest.
#[tokio::test(start_paused = true)]
async fn a_stalled_write_past_the_limit_is_a_timeout() {
    let _frozen = Frozen::new();
    // A lone executor whose `http.timeout`, and so its limit, is 300 ms,
    // sending with 5 s: only a caller outside a plan can do that.
    let mut staller = spawn_upload_staller().await;
    let mut request = get(format!("http://{}/", staller.addr));
    request.method = method("POST");
    request.body = Some(HttpBody::Text("x".repeat(32 << 20)));
    let limit = Duration::from_millis(300);
    let executor = http1_executor_with_timeout(limit);

    let mut hop = pin!(send_within(&executor, &request, Duration::from_secs(5)));
    until(&mut hop, staller.stopped()).await;
    let hop = step(hop, limit, 17).await;
    assert_eq!(
        hop.outcome.as_ref().expect_err("the write stalled"),
        &Failure {
            kind: FailureKind::Timeout,
            stage: FailureStage::Headers,
            message: "the connection took too long",
        },
    );
    assert!(
        hop.timing.total < Duration::from_secs(5),
        "{:?}",
        hop.timing
    );
}

// ---- Point 3: no panics ----
//
// See `invalid_requests_send_nothing` and
// `a_request_with_too_many_headers_fails_in_prepare` in `failures.rs`.

/// One catalogue row: checks that the cause gave `kind` with this stage and
/// text, and records `kind` as covered.
fn row(
    covered: &mut Vec<FailureKind>,
    kind: FailureKind,
    hop_failure: &Failure,
    stage: FailureStage,
    message: &'static str,
) {
    assert_eq!(hop_failure.kind, kind, "{kind:?}");
    assert_eq!(
        hop_failure,
        &Failure {
            kind,
            stage,
            message
        },
        "{kind:?}"
    );
    covered.push(kind);
}

fn failed(hop: &HttpHop) -> &Failure {
    hop.outcome.as_ref().expect_err("the hop should fail")
}

/// The clock is frozen, so the `timeout` row's hop runs out of time only
/// once the server has read its request.
#[tokio::test(start_paused = true)]
async fn every_failure_kind_has_a_real_cause() {
    let _frozen = Frozen::new();
    let mut covered = Vec::new();

    // `invalid_request`: a header value with a control character reaches
    // no server.
    let server = CountingServer::spawn().await;
    let mut bad = get(format!("http://{}/probe", server.addr));
    bad.headers = pairs(&[("x-bad", "a\r\nb")]);
    let hop = send(&executor(HttpVersion::Auto), &bad).await;
    row(
        &mut covered,
        FailureKind::InvalidRequest,
        failed(&hop),
        FailureStage::Prepare,
        "a header value holds a control character",
    );
    assert_eq!(server.hits("/probe"), 0);

    // `connect`: nothing listens on the port.
    let refused = refused_port();
    let hop = send(
        &executor(HttpVersion::Auto),
        &get(format!("http://{}/", refused.addr)),
    )
    .await;
    row(
        &mut covered,
        FailureKind::Connect,
        failed(&hop),
        FailureStage::Connect,
        "the connection was refused or unreachable",
    );

    // `tls`: the server's certificate is from a CA the client doesn't trust.
    let addr = spawn_tls(
        echo,
        &[b"h2", b"http/1.1"],
        None,
        TestCa::generate().leaf_for_ip(LOCALHOST),
    )
    .await;
    let hop = send(
        &trusting(&TestCa::generate(), HttpVersion::Auto),
        &get(format!("https://{addr}/")),
    )
    .await;
    row(
        &mut covered,
        FailureKind::Tls,
        failed(&hop),
        FailureStage::Connect,
        "the TLS handshake failed",
    );

    // `timeout`: the server reads the request and says nothing.
    let mut silent = spawn_silent_after_head().await;
    let auto = executor(HttpVersion::Auto);
    let request = get(format!("http://{}/", silent.addr));
    let timeout = Duration::from_millis(300);
    let mut hop = pin!(send_within(&auto, &request, timeout));
    until(&mut hop, silent.head_read()).await;
    let hop = expire(hop, timeout).await;
    row(
        &mut covered,
        FailureKind::Timeout,
        failed(&hop),
        FailureStage::Headers,
        "the hop ran out of time",
    );

    // `connection_closed`: the server closes after the request head.
    let addr = spawn_raw(close_after_head).await;
    let hop = send(
        &executor(HttpVersion::Auto),
        &get(format!("http://{addr}/")),
    )
    .await;
    row(
        &mut covered,
        FailureKind::ConnectionClosed,
        failed(&hop),
        FailureStage::Headers,
        "the connection closed before the response was complete",
    );

    // `protocol`: the status line isn't HTTP.
    let addr = spawn_raw(garbage_status).await;
    let hop = send(
        &executor(HttpVersion::Auto),
        &get(format!("http://{addr}/")),
    )
    .await;
    row(
        &mut covered,
        FailureKind::Protocol,
        failed(&hop),
        FailureStage::Headers,
        "the response broke HTTP rules",
    );

    // `invalid_redirect`: a `302` to an `ftp` URL.
    let addr = spawn_h1(redirecting(&[("/", 302, "ftp://h/")])).await;
    let executor = executor(HttpVersion::Auto);
    let hop = send(&executor, &get(format!("http://{addr}/"))).await;
    let moved = response(&hop);
    assert_eq!(moved.status, 302);
    let error = executor
        .follow(&get("http://127.0.0.1/".to_owned()), moved)
        .expect_err("an ftp redirect can't be followed");
    row(
        &mut covered,
        FailureKind::InvalidRedirect,
        &error,
        FailureStage::Prepare,
        "the redirect goes to an unsupported scheme",
    );

    // `too_many_redirects`: a path that redirects to itself, with 2 allowed.
    let addr = spawn_h1(redirecting(&[("/loop", 302, "/loop")])).await;
    let mut session = executor.new_session();
    let result = run_attempt(
        &executor,
        &RealClock,
        &mut session,
        &get(format!("http://{addr}/loop")),
        TIMEOUT,
        2,
    )
    .await;
    assert_eq!(
        result.record.outcome(),
        Outcome::Failed {
            kind: FailureKind::TooManyRedirects,
            stage: FailureStage::Prepare,
        }
    );
    covered.push(FailureKind::TooManyRedirects);

    // `dns` has no row. Its cause needs the private resolver hook, so
    // `a_failed_lookup_fails_the_hop_as_dns` in `src/executor.rs` takes it
    // through `send`. `other` is a kind no cause should reach.
    assert!(!covered.contains(&FailureKind::Other));
    for kind in FailureKind::ALL {
        if kind != FailureKind::Dns && kind != FailureKind::Other {
            assert!(covered.contains(&kind), "no row for {kind:?}");
        }
    }
}

/// A `Host` that isn't a host with an optional port, or a second `Host`,
/// fails as `invalid_request` in `prepare` on every version, with a fixed
/// text that never quotes the value, and no connection is made.
#[tokio::test(flavor = "multi_thread")]
async fn a_bad_or_repeated_host_fails_in_prepare_on_every_version() {
    const MARK: &str = "vush-host-mark";
    let listener = CountingListener::bind().await;
    let url = format!("http://{}/", listener.addr);
    let bad = format!("{MARK}@a.test");
    let cases = [
        (
            pairs(&[("Host", &bad)]),
            "the Host header isn't a host with an optional port",
        ),
        (
            pairs(&[("Host", "a.test"), ("host", MARK)]),
            "a request can hold only one Host header",
        ),
    ];
    for version in [HttpVersion::Http1, HttpVersion::Http2, HttpVersion::Auto] {
        for (headers, message) in &cases {
            let mut request = get(url.clone());
            request.headers = headers.clone();
            let hop = send(&executor(version), &request).await;
            assert_eq!(
                failed(&hop),
                &Failure {
                    kind: FailureKind::InvalidRequest,
                    stage: FailureStage::Prepare,
                    message,
                },
                "{version:?}"
            );
            assert_eq!(hop.connection, None, "{version:?}");
            assert!(!format!("{hop:?}").contains(MARK), "{version:?}");
        }
    }
    assert_eq!(listener.accepted().await, 0);
}

/// Codex's case. Under HTTP/2 a `Host` is the URI's authority, in place of
/// the URL's host and port, so on every version the URL is counted with the
/// `Host` there, and must still fit in 65,534 bytes. A URL of exactly that
/// with a `Host` one byte longer than its authority fails as
/// `invalid_request` in `prepare`, with the text an over-long URL gets, and
/// no connection is made.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_makes_the_url_too_long_fails_in_prepare_on_every_version() {
    let listener = CountingListener::bind().await;
    let origin = format!("http://{}/", listener.addr);
    let url = format!("{origin}{}", "p".repeat(65_534 - origin.len()));
    let host = "h".repeat(listener.addr.to_string().len() + 1);
    for version in [HttpVersion::Http1, HttpVersion::Http2, HttpVersion::Auto] {
        let mut request = get(url.clone());
        request.headers = pairs(&[("Host", &host)]);
        let hop = send(&executor(version), &request).await;
        assert_eq!(
            failed(&hop),
            &Failure {
                kind: FailureKind::InvalidRequest,
                stage: FailureStage::Prepare,
                message: "the URL can't be parsed",
            },
            "{version:?}"
        );
        assert_eq!(hop.connection, None, "{version:?}");
    }
    assert_eq!(listener.accepted().await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn hostile_responses_get_a_kind_that_fits() {
    const PROTOCOL: (FailureKind, FailureStage, &str) = (
        FailureKind::Protocol,
        FailureStage::Headers,
        "the response broke HTTP rules",
    );
    const CLOSED: (FailureKind, FailureStage, &str) = (
        FailureKind::ConnectionClosed,
        FailureStage::Headers,
        "the connection closed before the response was complete",
    );
    let plain = executor(HttpVersion::Auto);
    let h2 = executor(HttpVersion::Http2);

    let mut cases = Vec::new();
    for (name, fixture, executor, expected) in [
        (
            "two content-lengths",
            two_content_lengths as fn(_) -> _,
            &plain,
            PROTOCOL,
        ),
        ("a bad content-length", bad_content_length, &plain, PROTOCOL),
        (
            "a short body",
            short_body_then_close,
            &plain,
            (FailureKind::ConnectionClosed, FailureStage::Body, CLOSED.2),
        ),
        ("a goaway", h2_goaway_before_response, &h2, CLOSED),
        ("data on stream zero", h2_data_on_stream_zero, &h2, PROTOCOL),
    ] {
        let addr = spawn_raw(fixture).await;
        let hop = send(executor, &get(format!("http://{addr}/"))).await;
        cases.push((name, hop, expected));
    }

    let ca = TestCa::generate();
    let addr = spawn_raw(http_reply_to_tls).await;
    let hop = send(
        &trusting(&ca, HttpVersion::Auto),
        &get(format!("https://{addr}/")),
    )
    .await;
    cases.push((
        "an http reply to tls",
        hop,
        (
            FailureKind::Tls,
            FailureStage::Connect,
            "the TLS handshake failed",
        ),
    ));

    for (name, hop, (kind, stage, message)) in &cases {
        let got = failed(hop);
        assert_ne!(got.kind, FailureKind::Other, "{name}");
        assert_eq!(
            got,
            &Failure {
                kind: *kind,
                stage: *stage,
                message
            },
            "{name}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_response_with_both_framings_is_read_as_chunked() {
    // RFC 9112 section 6.3: `Transfer-Encoding` wins over `Content-Length`.
    let addr = spawn_raw(both_framings).await;
    let hop = send(
        &executor(HttpVersion::Auto),
        &get(format!("http://{addr}/")),
    )
    .await;
    let got = response(&hop);
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b"ok");
}

// ---- Point 4: cancel by drop ----

/// Sends one hop on `session` and drops it once `dropper` says it reached
/// its drop point. The hop must not finish first.
async fn drop_hop_when_reached(
    executor: &Executor,
    session: &mut vush_http::Session,
    url: &str,
    dropper: &mut Dropper,
) {
    let request = get(url.to_owned());
    let hop = executor.send(session, &request, within(TIMEOUT));
    // Biased: a hop that has finished always wins, so it fails the test
    // even when the dropper's signal is ready too.
    tokio::select! {
        biased;
        _ = hop => panic!("the hop finished before the server held it"),
        () = dropper.reached() => {}
    }
}

/// A lone HTTP/1.1 executor with the pool scope `pool`.
fn lone_http1(pool: PoolScope) -> Executor {
    let settings = HttpSettings {
        pool,
        ..settings(HttpVersion::Http1, MIB)
    };
    Executor::with_roots(
        &settings,
        &ResourceLimits::default(),
        Path::new(NO_DIR),
        RootCertStore::empty(),
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_an_http1_hop_closes_its_connection() {
    for at in [DropAt::BeforeHead, DropAt::InBody] {
        for pool in [PoolScope::Shared, PoolScope::Vu] {
            let label = format!("{at:?} under {pool:?}");
            let mut dropper = spawn_h1_dropper(at).await;
            let url = format!("http://{}/", dropper.addr);
            let executor = lone_http1(pool);
            let mut session = executor.new_session();

            drop_hop_when_reached(&executor, &mut session, &url, &mut dropper).await;

            tokio::time::timeout(TIMEOUT, dropper.closed())
                .await
                .unwrap_or_else(|_| panic!("the connection stayed open: {label}"));
            let next = executor
                .send(&mut session, &get(url), within(TIMEOUT))
                .await;
            assert_eq!(response(&next).status, 200, "{label}");
            assert!(next.timing.setup.is_some(), "{label}");
            assert_eq!(dropper.accepted(), 2, "{label}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_an_http2_hop_resets_only_its_stream() {
    for at in [DropAt::BeforeHead, DropAt::InBody] {
        let ca = TestCa::generate();
        let mut dropper = spawn_h2_dropper(at, &ca).await;
        let url = format!("https://{}/", dropper.addr);
        let executor = trusting(&ca, HttpVersion::Http2);
        let mut session = executor.new_session();

        drop_hop_when_reached(&executor, &mut session, &url, &mut dropper).await;

        // hyper's server drops the first request's handler, or its body, when
        // the client resets the stream. The connection stays open below, so
        // nothing else dropped it.
        tokio::time::timeout(TIMEOUT, dropper.reset())
            .await
            .unwrap_or_else(|_| panic!("the stream wasn't reset: {at:?}"));

        // The server answers one handshake, so a second connection can't
        // serve this hop: it ran on the same connection.
        let next = executor
            .send(&mut session, &get(url), within(TIMEOUT))
            .await;
        assert_eq!(response(&next).status, 200, "{at:?}");
        // The dropped hop took the setup of the connection it opened when it
        // got the connection, so the next hop that uses it has none.
        assert!(next.timing.setup.is_none(), "{at:?}");
        assert_eq!(dropper.accepted(), 1, "{at:?}");
    }
}

/// A hop that waits on the `http2` connect another hop started, and is
/// dropped, leaves the connect alone: the first hop gets its connection and
/// its setup, and a later hop reuses it. The test runs on one thread, so the
/// second hop is waiting on the connect before it can run.
#[tokio::test]
async fn dropping_a_waiting_http2_hop_leaves_the_shared_connect_alone() {
    let ca = TestCa::generate();
    let addr = spawn_tls(echo, &[b"h2"], Some(1), ca.leaf_for_ip(LOCALHOST)).await;
    let request = get(format!("https://{addr}/"));
    let executor = trusting(&ca, HttpVersion::Http2);
    let mut first = executor.new_session();
    let mut second = executor.new_session();

    let mut connecting = Box::pin(executor.send(&mut first, &request, within(TIMEOUT)));
    assert!(matches!(poll_once(&mut connecting).await, Poll::Pending));
    let mut waiting = Box::pin(executor.send(&mut second, &request, within(TIMEOUT)));
    assert!(matches!(poll_once(&mut waiting).await, Poll::Pending));
    drop(waiting);

    let connected = connecting.await;
    response(&connected);
    assert!(connected.timing.setup.is_some());
    let third = send(&executor, &request).await;
    response(&third);
    assert_eq!(third.connection, connected.connection);
    assert!(third.timing.setup.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_hop_takes_the_setup_of_the_connection_it_was_moved_to() {
    let mut mover = spawn_h2_mover().await;
    let request = get(format!("http://{}/", mover.addr));
    let executor = executor(HttpVersion::Http2);

    // The server's SETTINGS, one stream at a time, came before this response.
    let warm = send(&executor, &request).await;
    response(&warm);
    assert!(warm.timing.setup.is_some());

    // `holding` takes the connection's one stream, so `pending` and `moved`
    // wait at its gate. Cutting the connection moves `moved`, the one still
    // polled, to a new connection.
    let (mut one, mut two, mut three) = (
        executor.new_session(),
        executor.new_session(),
        executor.new_session(),
    );
    let mut holding = Box::pin(executor.send(&mut one, &request, within(TIMEOUT)));
    tokio::select! {
        biased;
        _ = &mut holding => panic!("the first hop finished before the server held it"),
        () = mover.held() => {}
    }
    let mut pending = Box::pin(executor.send(&mut two, &request, within(TIMEOUT)));
    assert!(matches!(poll_once(&mut pending).await, Poll::Pending));
    let mut moved = Box::pin(executor.send(&mut three, &request, within(TIMEOUT)));
    assert!(matches!(poll_once(&mut moved).await, Poll::Pending));
    mover.cut();
    tokio::select! {
        biased;
        _ = &mut moved => panic!("the moved hop finished before the server held it"),
        () = mover.held() => {}
    }
    assert_eq!(mover.accepted(), 2);
    drop((moved, pending, holding));

    // The dropped hop took the new connection's setup with it.
    let next = send(&executor, &request).await;
    response(&next);
    assert_eq!(mover.accepted(), 2);
    assert!(next.timing.setup.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_moved_hop_that_times_out_while_connecting_again_is_in_connect() {
    let _frozen = Frozen::new();
    let ca = TestCa::generate();
    let mut mover = spawn_h2_mover_tls(&ca).await;
    let request = get(format!("https://{}/", mover.addr));
    let executor = trusting(&ca, HttpVersion::Http2);

    // As in the test above: warm up, hold the one stream, queue `pending`
    // and `moved` at the gate, then cut the connection.
    let warm = send(&executor, &request).await;
    response(&warm);
    let (mut one, mut two, mut three) = (
        executor.new_session(),
        executor.new_session(),
        executor.new_session(),
    );
    let mut holding = Box::pin(executor.send(&mut one, &request, within(TIMEOUT)));
    tokio::select! {
        biased;
        _ = &mut holding => panic!("the first hop finished before the server held it"),
        () = mover.held() => {}
    }
    let mut pending = Box::pin(executor.send(&mut two, &request, within(TIMEOUT)));
    assert!(matches!(poll_once(&mut pending).await, Poll::Pending));
    let timeout = Duration::from_secs(1);
    let mut moved = Box::pin(executor.send(&mut three, &request, within(timeout)));
    assert!(matches!(poll_once(&mut moved).await, Poll::Pending));
    mover.cut();

    // `moved` goes to a new connection, whose handshake never ends, so it
    // runs out of time while connecting again. The clock is frozen, and
    // moves to its deadline once the new connection has reached the server.
    until(&mut moved, mover.reconnected()).await;
    let hop = expire(moved, timeout).await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Connect));
    assert_eq!(hop.connection, None);
    assert!(hop.timing.setup.is_none());
    assert_eq!(mover.accepted(), 2);
    drop((pending, holding));
}

/// The clock is frozen, and moves to the two hops' deadline once both wait
/// at the gate.
#[tokio::test(start_paused = true)]
async fn hops_waiting_for_a_free_stream_are_in_connect() {
    let _frozen = Frozen::new();
    let mut mover = spawn_h2_mover().await;
    let request = get(format!("http://{}/", mover.addr));
    let executor = executor(HttpVersion::Http2);

    let warm = send(&executor, &request).await;
    response(&warm);
    let (mut one, mut two, mut three) = (
        executor.new_session(),
        executor.new_session(),
        executor.new_session(),
    );
    let mut holding = Box::pin(executor.send(&mut one, &request, within(TIMEOUT)));
    tokio::select! {
        biased;
        _ = &mut holding => panic!("the first hop finished before the server held it"),
        () = mover.held() => {}
    }

    // Both wait at the connection's gate, so neither request was handed to
    // h2.
    let timeout = Duration::from_millis(500);
    let mut given = Box::pin(executor.send(&mut two, &request, within(timeout)));
    assert!(matches!(poll_once(&mut given).await, Poll::Pending));
    let mut queued = Box::pin(executor.send(&mut three, &request, within(timeout)));
    assert!(matches!(poll_once(&mut queued).await, Poll::Pending));
    let both = pin!(async { tokio::join!(given, queued) });
    let (given, queued) = expire(both, timeout).await;

    for hop in [&given, &queued] {
        assert_eq!(failure(hop), (FailureKind::Timeout, FailureStage::Connect));
        assert_eq!(hop.connection, None);
        assert!(hop.timing.setup.is_none());
    }
    drop(holding);
}

#[tokio::test(start_paused = true)]
async fn a_hop_handed_back_by_a_goaway_times_out_in_connect() {
    let _frozen = Frozen::new();
    let ca = TestCa::generate();
    let mut mover = spawn_h2_mover_tls(&ca).await;
    let request = get(format!("https://{}/", mover.addr));
    let executor = trusting(&ca, HttpVersion::Http2);

    // As in the tests above: warm up, hold the one stream, queue `pending`
    // and `moved` at the gate, then have the server send GOAWAY.
    let warm = send(&executor, &request).await;
    response(&warm);
    let (mut one, mut two, mut three) = (
        executor.new_session(),
        executor.new_session(),
        executor.new_session(),
    );
    let mut holding = Box::pin(executor.send(&mut one, &request, within(TIMEOUT)));
    tokio::select! {
        biased;
        _ = &mut holding => panic!("the first hop finished before the server held it"),
        () = mover.held() => {}
    }
    let mut pending = Box::pin(executor.send(&mut two, &request, within(TIMEOUT)));
    assert!(matches!(poll_once(&mut pending).await, Poll::Pending));
    let timeout = Duration::from_secs(1);
    let mut moved = Box::pin(executor.send(&mut three, &request, within(timeout)));
    assert!(matches!(poll_once(&mut moved).await, Poll::Pending));
    mover.goaway();

    // `moved` goes to a new connection, whose handshake never ends, while
    // the draining connection stays open for the held stream. The clock is
    // frozen, and moves to its deadline once the new connection has reached
    // the server.
    until(&mut moved, mover.reconnected()).await;
    let hop = expire(moved, timeout).await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Connect));
    assert_eq!(hop.connection, None);
    assert!(hop.timing.setup.is_none());
    assert_eq!(mover.accepted(), 2);
    assert!(
        matches!(poll_once(&mut holding).await, Poll::Pending),
        "the first connection stayed open"
    );
    drop((pending, holding));
}

#[tokio::test(start_paused = true)]
async fn a_late_replacement_failure_is_a_timeout_in_connect() {
    let _frozen = Frozen::new();
    let ca = TestCa::generate();
    let mut mover = spawn_h2_mover_tls(&ca).await;
    let request = get(format!("https://{}/", mover.addr));
    let executor = trusting(&ca, HttpVersion::Http2);

    let warm = send(&executor, &request).await;
    response(&warm);
    let (mut one, mut two, mut three) = (
        executor.new_session(),
        executor.new_session(),
        executor.new_session(),
    );
    let mut holding = Box::pin(executor.send(&mut one, &request, within(TIMEOUT)));
    tokio::select! {
        biased;
        _ = &mut holding => panic!("the first hop finished before the server held it"),
        () = mover.held() => {}
    }
    let mut pending = Box::pin(executor.send(&mut two, &request, within(TIMEOUT)));
    assert!(matches!(poll_once(&mut pending).await, Poll::Pending));
    let timeout = Duration::from_secs(1);
    let mut moved = Box::pin(executor.send(&mut three, &request, within(timeout)));
    assert!(matches!(poll_once(&mut moved).await, Poll::Pending));
    mover.cut();
    tokio::select! {
        biased;
        _ = &mut moved => panic!("the moved hop finished before it connected again"),
        () = mover.reconnected() => {}
    }

    // Stop polling `moved` until its deadline has passed, on the frozen
    // clock, then fail the new connection's handshake. The client closes
    // its side once its handshake has failed, in the same poll of the
    // connect's task, so the failure is ready by the time the server sees
    // the close.
    tokio::time::advance(timeout).await;
    mover.close_held();
    mover.held_closed().await;
    // The next poll finds the failed handshake ready, after the deadline.
    let hop = moved.await;

    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Connect));
    assert_eq!(hop.connection, None);
    assert!(hop.timing.setup.is_none());
    drop((pending, holding));
}

// ---- Point 5: no per-user state in the executor ----
//
// See `cookies.rs`.

// ---- Point 6: sessions ----
//
// See `a_copy_keeps_its_own_cookies` in `cookies.rs` and
// `a_session_from_another_executor_is_refused` in `pools.rs`.

// ---- Point 7: `follow` is pure ----
//
// See `follow`'s unit tests and `the_executor_follows_with_the_redirect_rules`
// in `send.rs`.

// ---- Point 8: safe text ----
//
// See `diagnostics.rs`.

// ---- Timing and reuse ----
//
// See also `connections_are_reused_without_a_race` in `send.rs`.

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_http1_hops_open_a_connection_each() {
    let addr = spawn_h1(after_two_arrivals()).await;
    let request = get(format!("http://{addr}/"));
    let executor = Arc::new(executor(HttpVersion::Http1));

    let hops = both_at_once(&executor, &request).await;

    for hop in &hops {
        response(hop);
        let setup = hop.timing.setup.expect("a new connection");
        assert!(setup.tls.is_none());
    }
    assert_ne!(hops[0].connection, hops[1].connection);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_http2_hops_share_one_connection() {
    let ca = TestCa::generate();
    let addr = spawn_tls(
        after_two_arrivals(),
        &[b"h2"],
        Some(1),
        ca.leaf_for_ip(LOCALHOST),
    )
    .await;
    let request = get(format!("https://{addr}/"));
    let executor = Arc::new(trusting(&ca, HttpVersion::Http2));

    let hops = both_at_once(&executor, &request).await;

    for hop in &hops {
        response(hop);
    }
    assert!(hops[0].connection.is_some());
    assert_eq!(hops[0].connection, hops[1].connection);
    let setups = hops.iter().filter(|hop| hop.timing.setup.is_some()).count();
    assert_eq!(setups, 1);
}

/// Sends `request` twice at once, each on a session of its own.
async fn both_at_once(
    executor: &Arc<Executor>,
    request: &vush_core::protocol::http::HttpRequest,
) -> [vush_core::protocol::http::HttpHop; 2] {
    let start = |executor: Arc<Executor>, request| {
        tokio::spawn(async move {
            let mut session = executor.new_session();
            executor.send(&mut session, &request, within(TIMEOUT)).await
        })
    };
    let one = start(executor.clone(), request.clone());
    let two = start(executor.clone(), request.clone());
    [one.await.unwrap(), two.await.unwrap()]
}
