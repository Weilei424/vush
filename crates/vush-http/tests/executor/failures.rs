//! Hops that fail, each from a real cause, with the exact kind and stage.
//! None of them may land on `other`.

use std::net::SocketAddr;
use std::path::Path;
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use vush_core::plan::{
    HttpSettings, HttpVersion, JsonNumber, MAX_DURATION, MAX_REQUEST_HEADERS, ResourceLimits,
};
use vush_core::protocol::http::{HttpBody, HttpExecutor, HttpRequest};
use vush_core::protocol::{Failure, FailureKind, FailureStage, JsonValue};
use vush_http::{Executor, Session};

use crate::common::{
    CountingListener, Echo, Frozen, H2Answer, HEAD_BUFFER_BYTES, LOCALHOST, MIB, NO_DIR, TIMEOUT,
    TestCa, close_after_head, echo, executor, expire, failure, garbage_status, get,
    h2_200_then_trailers_with_a_pseudo_header, h2_200_with_a_path_and_a_cookie,
    h2_204_of_length_0_with_data, h2_204_then_trailers, h2_204_with_data,
    h2_204_with_two_data_frames, h2_304_of_length_80_then_data,
    h2_304_of_length_80_then_protocol_reset, h2_304_then_trailers, h2_304_with_data,
    h2_head_over_16_kib_with_a_protocol_in_one_frame, h2_head_with_a_path_then_16_kib,
    h2_head_with_a_protocol_then_16_kib, h2_head_with_te_gzip,
    h2_head_with_te_gzip_split_inside_the_next_field, h2_no_error_reset_after_one_frame,
    h2_reset_after_one_frame, head_of_1_mb, head_of_len, head_of_the_buffer, header_values,
    http10_to_close, hundred_and_one_headers, hundred_headers, limited, malformed_chunk, method,
    pairs, poll_once, refused_port, response, send, send_within, spawn_answer_on_cue, spawn_auto,
    spawn_body_stall, spawn_h2_204_then_trailers, spawn_h2_204_with_open_data, spawn_h2_answers,
    spawn_h2_head_with_te, spawn_raw, spawn_silent_after_head, spawn_tls, stalled_body, trusting,
    until, until_woken, within,
};

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_port_is_connect() {
    let refused = refused_port();
    let hop = send(
        &executor(HttpVersion::Auto),
        &get(format!("http://{}/", refused.addr)),
    )
    .await;
    assert_eq!(failure(&hop), (FailureKind::Connect, FailureStage::Connect));
    assert_eq!(hop.connection, None);
    assert_eq!(hop.timing.setup, None);
    assert_eq!(hop.timing.to_headers, None);
}

/// The clock is frozen, and moves to the hop's deadline once its connection
/// has reached the server, which never answers the handshake.
#[tokio::test(start_paused = true)]
async fn a_handshake_that_never_finishes_times_out_in_connect() {
    let _frozen = Frozen::new();
    let listener = CountingListener::bind().await;
    let executor = trusting(&TestCa::generate(), HttpVersion::Auto);
    let request = get(format!("https://{}/", listener.addr));
    let timeout = Duration::from_millis(500);
    let mut hop = pin!(send_within(&executor, &request, timeout));
    let _held = until(&mut hop, listener.arrival()).await;
    let hop = expire(hop, timeout).await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Connect));
    assert_eq!(hop.connection, None);
}

/// The lone executor's connect limit is `settings.timeout`, which is shorter
/// than the hop's time here, so the connect's own limit ends the hop. The
/// clock is frozen, and moves to the limit once the connection has reached
/// the server.
#[tokio::test(start_paused = true)]
async fn a_lone_executor_bounds_connects_by_its_timeout() {
    let _frozen = Frozen::new();
    let listener = CountingListener::bind().await;
    let settings = HttpSettings {
        timeout: Duration::from_millis(200),
        ..HttpSettings::default()
    };
    let executor = Executor::with_roots(
        &settings,
        &ResourceLimits::default(),
        Path::new(NO_DIR),
        TestCa::generate().roots(),
    )
    .unwrap();
    // The kernel completes the TCP connect and nobody answers the handshake.
    let request = get(format!("https://{}/", listener.addr));
    let mut hop = pin!(send_within(&executor, &request, Duration::from_secs(5)));
    let _held = until(&mut hop, listener.arrival()).await;
    let hop = expire(hop, settings.timeout).await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Connect));
    assert!(
        hop.timing.total < Duration::from_secs(5),
        "{:?}",
        hop.timing
    );
}

/// Under `http2`, the pool opens one connection per origin at a time. The
/// second hop starts once the first hop's connect has reached the server, so
/// it never runs the connector: it waits for that connect, which never
/// finishes. It runs out of time long before the first hop does, while it is
/// still waiting for a connection. The clock is frozen, and moves to the
/// second hop's deadline once it waits.
#[tokio::test(start_paused = true)]
async fn a_hop_waiting_for_a_shared_http2_connect_times_out_in_connect() {
    let _frozen = Frozen::new();
    let listener = CountingListener::bind().await;
    let url = format!("https://{}/", listener.addr);
    let executor = Arc::new(trusting(&TestCa::generate(), HttpVersion::Http2));
    let first = {
        let executor = executor.clone();
        let request = get(url.clone());
        tokio::spawn(async move { send(&executor, &request).await })
    };
    // The first hop opens the shared connect before it reaches the server.
    // Holding its connection keeps the handshake waiting.
    let _held = listener.arrival().await;
    let timeout = Duration::from_millis(300);
    let request = get(url);
    let mut hop = pin!(send_within(&executor, &request, timeout));
    assert!(poll_once(&mut hop).await.is_pending());
    let hop = expire(hop, timeout).await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Connect));
    assert_eq!(hop.connection, None);
    first.abort();
}

/// When the connect that hops share under `http2` fails, every hop waiting
/// for it fails as `tls`, never `other`. The five waiting hops get the
/// connect's own failure, and the hop sent after the failure that of its own
/// connect.
///
/// The hops are ordered by hand: the first holds the shared connect, and each
/// of the others is registered as a waiter before anything runs on, so each
/// started before the failure. The test runs on one thread, so the connect
/// can't run between the polls.
#[tokio::test]
async fn a_failed_shared_http2_connect_fails_every_waiter_as_tls() {
    let leaf = TestCa::generate().leaf_for_ip(LOCALHOST);
    let addr = spawn_tls(echo, &[b"h2"], None, leaf).await;
    let executor = trusting(&TestCa::generate(), HttpVersion::Http2);
    let request = get(format!("https://{addr}/"));
    let tls = Failure {
        kind: FailureKind::Tls,
        stage: FailureStage::Connect,
        message: "the TLS handshake failed",
    };

    let mut connecting = Box::pin(send(&executor, &request));
    assert!(poll_once(&mut connecting).await.is_pending());
    let mut waiting = [(); 5].map(|()| Box::pin(send(&executor, &request)));
    for hop in &mut waiting {
        assert!(poll_once(hop).await.is_pending());
    }
    let [w1, w2, w3, w4, w5] = waiting;
    let hops = tokio::join!(connecting, w1, w2, w3, w4, w5);
    let hops = [hops.0, hops.1, hops.2, hops.3, hops.4, hops.5];
    for hop in &hops {
        assert_eq!(hop.connection, None);
        assert_eq!(*hop.outcome.as_ref().unwrap_err(), tls);
    }

    let later = send(&executor, &request).await;
    assert_eq!(later.connection, None);
    assert_eq!(*later.outcome.as_ref().unwrap_err(), tls);
}

/// The connect that hops share under `http2` runs on a task of its own, so
/// dropping the hop that started it leaves it running, and the hop waiting
/// on it gets its connection. The test runs on one thread, so the second hop
/// is waiting on the connect before it can run.
#[tokio::test]
async fn a_dropped_hops_shared_connect_still_serves_its_waiter() {
    let ca = TestCa::generate();
    let addr = spawn_tls(echo, &[b"h2"], None, ca.leaf_for_ip(LOCALHOST)).await;
    let executor = trusting(&ca, HttpVersion::Http2);
    let request = get(format!("https://{addr}/"));

    let mut connecting = Box::pin(send(&executor, &request));
    assert!(poll_once(&mut connecting).await.is_pending());
    let mut waiting = Box::pin(send(&executor, &request));
    assert!(poll_once(&mut waiting).await.is_pending());
    drop(connecting);

    let hop = waiting.await;
    crate::common::response(&hop);
    assert!(hop.connection.is_some());
    assert!(hop.timing.setup.is_some());
}

/// The latest instant std's clock can hold, found by halving a step until
/// adding it fails at every size.
fn latest_instant() -> Instant {
    let mut latest = Instant::now();
    let mut step = Duration::MAX;
    while !step.is_zero() {
        match latest.checked_add(step) {
            Some(next) => latest = next,
            None => step /= 2,
        }
    }
    latest
}

/// A deadline at the latest instant the clock can hold doesn't panic: the
/// hop's timer is armed no later than `MAX_DURATION` after the hop starts,
/// so it acts as that cap. The clock is frozen, and moves on 30 days once
/// the server has read the request, and the hop times out in `headers`.
#[tokio::test(start_paused = true)]
async fn a_deadline_at_the_clocks_end_times_out_at_the_cap() {
    let _frozen = Frozen::new();
    let mut server = spawn_silent_after_head().await;
    let executor = executor(HttpVersion::Auto);
    let request = get(format!("http://{}/", server.addr));
    let mut session = executor.new_session();
    let mut hop = pin!(executor.send(&mut session, &request, latest_instant()));
    until(&mut hop, server.head_read()).await;
    let hop = expire(hop, MAX_DURATION).await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Headers));
    assert_eq!(hop.timing.total, MAX_DURATION);
}

/// Codex's case. The cap is the hop's deadline, not only its timer: a hop
/// whose outcome is ready only past `MAX_DURATION` after its start is a
/// `timeout`, even when the caller's deadline is later. Here the caller's
/// deadline is 60 days on. The clock is frozen. Once the server has read the
/// request, it answers a whole `200`, and the test waits until the response
/// wakes the hop, without polling the hop. Then the clock moves on 30 days
/// and a second, so the hop's outcome and its timer are ready in the same
/// poll.
#[tokio::test(start_paused = true)]
async fn an_answer_past_the_cap_is_a_timeout() {
    let _frozen = Frozen::new();
    let mut server = spawn_answer_on_cue().await;
    let executor = executor(HttpVersion::Auto);
    let request = get(format!("http://{}/", server.addr));
    let mut session = executor.new_session();
    let sixty_days = Duration::from_secs(60 * 24 * 60 * 60);
    let mut hop = pin!(executor.send(&mut session, &request, within(sixty_days)));
    until(&mut hop, server.head_read()).await;
    server.answer();
    until_woken(&mut hop).await;
    let past_the_cap = MAX_DURATION + Duration::from_secs(1);
    tokio::time::advance(past_the_cap).await;
    let hop = hop.await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Body));
    assert_eq!(hop.timing.total, past_the_cap);
}

/// The clock is frozen, and moves to the hop's deadline once the server has
/// read its request.
#[tokio::test(start_paused = true)]
async fn a_missing_head_times_out_in_headers() {
    let _frozen = Frozen::new();
    let mut server = spawn_silent_after_head().await;
    let executor = executor(HttpVersion::Auto);
    let request = get(format!("http://{}/", server.addr));
    let timeout = Duration::from_secs(1);
    let mut hop = pin!(send_within(&executor, &request, timeout));
    until(&mut hop, server.head_read()).await;
    let hop = expire(hop, timeout).await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Headers));
    assert!(hop.connection.is_some());
    assert!(hop.timing.setup.is_some());
    assert_eq!(hop.timing.to_headers, None);
}

/// The clock is frozen, and moves to the hop's deadline once the server has
/// sent all it sends, which it can only once the hop is reading the body.
#[tokio::test(start_paused = true)]
async fn a_stall_past_the_limit_times_out_in_body() {
    let _frozen = Frozen::new();
    let mut server = spawn_body_stall().await;
    let executor = limited(HttpVersion::Auto, 1024);
    let request = get(format!("http://{}/", server.addr));
    let timeout = Duration::from_millis(500);
    let mut hop = pin!(send_within(&executor, &request, timeout));
    until(&mut hop, server.sent()).await;
    let hop = expire(hop, timeout).await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Body));
    // More than the kept bytes: the body counts what was read, not what
    // was kept.
    assert!(hop.sizes.received > 1024, "{}", hop.sizes.received);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http10_body_past_the_limit_reads_to_close() {
    let addr = spawn_raw(http10_to_close).await;
    let hop = send(
        &limited(HttpVersion::Auto, 1024),
        &get(format!("http://{addr}/")),
    )
    .await;
    let got = crate::common::response(&hop);
    assert_eq!(got.body.len(), 1024);
    assert!(got.truncated);
    // All 64 writes of 4096 are read, up to the close.
    assert_eq!(hop.sizes.received, 64 * 4096);
}

/// It runs on the real clock: the server can't see the client read the head,
/// so there is nothing to wait for before a frozen clock could move. A thread
/// stalled longer than the deadline before the hop reaches `body` would fail
/// it in `headers`.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_body_times_out_in_body() {
    let addr = spawn_raw(stalled_body).await;
    let hop = send_within(
        &executor(HttpVersion::Auto),
        &get(format!("http://{addr}/")),
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Body));
    assert!(hop.timing.to_headers.is_some());
    assert!(hop.connection.is_some());
    assert_eq!(hop.sizes.received, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_garbage_status_line_is_protocol() {
    let addr = spawn_raw(garbage_status).await;
    let hop = send(
        &executor(HttpVersion::Auto),
        &get(format!("http://{addr}/")),
    )
    .await;
    assert_eq!(
        failure(&hop),
        (FailureKind::Protocol, FailureStage::Headers)
    );
    assert!(hop.connection.is_some());
}

/// hyper reads a bad chunk size line as an I/O error of the body.
#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_chunked_body_is_protocol() {
    let addr = spawn_raw(malformed_chunk).await;
    let hop = send(
        &executor(HttpVersion::Auto),
        &get(format!("http://{addr}/")),
    )
    .await;
    assert_eq!(failure(&hop), (FailureKind::Protocol, FailureStage::Body));
    assert!(hop.timing.to_headers.is_some());
    assert!(hop.connection.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_early_close_is_connection_closed() {
    let addr = spawn_raw(close_after_head).await;
    let hop = send(
        &executor(HttpVersion::Auto),
        &get(format!("http://{addr}/")),
    )
    .await;
    assert_eq!(
        failure(&hop),
        (FailureKind::ConnectionClosed, FailureStage::Headers)
    );
    assert!(hop.connection.is_some());
}

/// A hop to `addr`, whose server resets the stream after a head and 5 body
/// bytes, fails as `connection_closed` in `body`, with the head's time and
/// the 5 bytes it read.
async fn a_reset_mid_body_is_connection_closed(addr: SocketAddr) {
    let hop = send(
        &executor(HttpVersion::Http2),
        &get(format!("http://{addr}/")),
    )
    .await;
    assert_eq!(
        failure(&hop),
        (FailureKind::ConnectionClosed, FailureStage::Body)
    );
    assert!(hop.timing.to_headers.is_some());
    assert_eq!(hop.sizes.received, 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http2_reset_mid_body_is_connection_closed() {
    a_reset_mid_body_is_connection_closed(spawn_raw(h2_reset_after_one_frame).await).await;
}

/// Codex's case. A reset with `NO_ERROR` before the body's `END_STREAM` cuts
/// the body short as any other reset does, so the hop fails rather than
/// ending as a complete `200`.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_no_error_reset_mid_body_is_connection_closed() {
    a_reset_mid_body_is_connection_closed(spawn_raw(h2_no_error_reset_after_one_frame).await).await;
}

/// Codex's case. A `204` or `304` has no content (RFC 9110 §6.4.1), so a
/// `DATA` payload on one over HTTP/2 makes it malformed (RFC 9113 §8.1.1):
/// the hop fails as `protocol` in `body`, after its head, and keeps none of
/// the payload. Its five bytes still count as received, as every frame that
/// arrives does, on a failure too. The body fails at once, at the first
/// payload, so a second payload never counts, even when it arrived with the
/// first: `received` is the first frame's length. A `content-length: 0` that
/// the payload breaks fails the same way, but h2 resets the stream itself
/// before the reader sees the payload, so nothing counts.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_204_or_304_with_content_is_protocol() {
    for (name, fixture, received) in [
        ("204", h2_204_with_data as fn(_) -> _, 5),
        // `hello`, the first frame, alone: with `world` too it would be 10.
        ("204 of two frames", h2_204_with_two_data_frames, 5),
        ("304", h2_304_with_data, 5),
        ("204 of length 0", h2_204_of_length_0_with_data, 0),
    ] {
        let addr = spawn_raw(fixture).await;
        let hop = send(
            &executor(HttpVersion::Http2),
            &get(format!("http://{addr}/")),
        )
        .await;
        assert_eq!(
            hop.outcome,
            Err(Failure {
                kind: FailureKind::Protocol,
                stage: FailureStage::Body,
                message: "the response broke HTTP rules",
            }),
            "{name}"
        );
        assert!(hop.timing.to_headers.is_some(), "{name}");
        assert_eq!(hop.sizes.received, received, "{name}");
    }
}

/// Codex's case. RFC 9113 §8.1.1 makes a malformed response a stream error
/// of type `PROTOCOL_ERROR`. A `204` whose `DATA` payload leaves its stream
/// open fails the hop as `protocol` in `body`, and the client resets the
/// stream with `PROTOCOL_ERROR` (0x1), not `CANCEL` (0x8).
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_204_with_content_resets_its_stream_with_protocol_error() {
    let server = spawn_h2_204_with_open_data().await;
    let executor = executor(HttpVersion::Http2);
    let hop = send(&executor, &get(format!("http://{}/", server.addr))).await;
    assert_eq!(failure(&hop), (FailureKind::Protocol, FailureStage::Body));
    // With the executor gone, h2 closes the connection, which ends the
    // server's read if no reset came first.
    drop(executor);
    // A guard against a hang, not a timing.
    let code = tokio::time::timeout(TIMEOUT, server.code())
        .await
        .expect("the server saw a reset or the close");
    assert_eq!(code, Some(0x1));
}

/// Codex's case. A `204` or `304` ends at its header section, with no
/// trailers (RFC 9110 §15.3.5 and §15.4.5), so trailers on one over HTTP/2,
/// with no `DATA` before them, fail the hop as `protocol` in `body`, after
/// its head.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_204_or_304_with_trailers_is_protocol() {
    for (name, fixture) in [
        ("204", h2_204_then_trailers as fn(_) -> _),
        ("304", h2_304_then_trailers),
    ] {
        let addr = spawn_raw(fixture).await;
        let hop = send(
            &executor(HttpVersion::Http2),
            &get(format!("http://{addr}/")),
        )
        .await;
        assert_eq!(
            hop.outcome,
            Err(Failure {
                kind: FailureKind::Protocol,
                stage: FailureStage::Body,
                message: "the response broke HTTP rules",
            }),
            "{name}"
        );
        assert!(hop.timing.to_headers.is_some(), "{name}");
        assert_eq!(hop.sizes.received, 0, "{name}");
    }
}

/// Trailers end the stream, but a request body still going out keeps it
/// open, so trailers on a `204` then reset it with `PROTOCOL_ERROR` (0x1),
/// as a payload does, not `CANCEL` (0x8). The server never raises its
/// window, so the 1 MiB body is still going out.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_204_with_trailers_resets_an_upload_with_protocol_error() {
    let server = spawn_h2_204_then_trailers().await;
    let executor = executor(HttpVersion::Http2);
    let mut request = get(format!("http://{}/", server.addr));
    request.method = method("POST");
    request.body = Some(HttpBody::Text("x".repeat(MIB as usize)));
    let hop = send(&executor, &request).await;
    assert_eq!(failure(&hop), (FailureKind::Protocol, FailureStage::Body));
    assert!(hop.sizes.sent < MIB);
    drop(executor);
    // A guard against a hang, not a timing.
    let code = tokio::time::timeout(TIMEOUT, server.code())
        .await
        .expect("the server saw a reset or the close");
    assert_eq!(code, Some(0x1));
}

/// Codex's case. A `304` that declares `content-length: 80` and then sends
/// five bytes that end its stream breaks that length, and h2 resets the
/// stream itself before the reader sees them. That reset fails the hop as
/// `protocol` in `body`, after its head, as every error h2 gives on a `204`
/// or `304` does. Under `HEAD`, h2 lets the length go but refuses any
/// payload, and the hop fails the same way.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_304_with_a_length_and_content_is_protocol() {
    let addr = spawn_raw(h2_304_of_length_80_then_data).await;
    for name in ["GET", "HEAD"] {
        let mut request = get(format!("http://{addr}/"));
        request.method = method(name);
        let hop = send(&executor(HttpVersion::Http2), &request).await;
        assert_eq!(
            hop.outcome,
            Err(Failure {
                kind: FailureKind::Protocol,
                stage: FailureStage::Body,
                message: "the response broke HTTP rules",
            }),
            "{name}"
        );
        assert!(hop.timing.to_headers.is_some(), "{name}");
    }
}

/// The answers of the server the HTTP/2 field tests share. Each path but
/// the last sets a cookie on its final head, and `/seen` reports the
/// request's cookies, joined with `; `, in `x-seen-cookie`.
///
/// - `/trailing-space`, `/leading-tab` and `/te`: a final head with a value
///   that ends with a space, one that starts with a tab, or `te: trailers`.
/// - `/interim`: a `103` with a value that ends with a space, then a sound
///   final head.
/// - `/inner`: a `103` and a final head whose values hold spaces and tabs
///   only inside them, the control.
/// - `/trailers` and `/sound-trailers`: a sound head, a body, and trailers
///   with a value that ends with a space, or with spaces only inside it.
/// - `/trailers-of-16384` and `/trailers-of-16385`: a sound head, a body,
///   and trailers of one field whose value ends with a space, of 16,384 or
///   16,385 bytes as h2 counts it (RFC 9113 §6.5.2).
fn h2_fields(parts: &http::request::Parts) -> H2Answer {
    let cookie = || ("set-cookie", "a=1".to_owned());
    let value = |text: &str| ("x-v", text.to_owned());
    match parts.uri.path() {
        "/trailing-space" => H2Answer {
            head: vec![cookie(), value("v ")],
            ..H2Answer::default()
        },
        "/leading-tab" => H2Answer {
            head: vec![cookie(), value("\tv")],
            ..H2Answer::default()
        },
        "/te" => H2Answer {
            head: vec![cookie(), ("te", "trailers".to_owned())],
            ..H2Answer::default()
        },
        "/interim" => H2Answer {
            interim: Some(vec![("link", "</a> ".to_owned())]),
            head: vec![cookie()],
            ..H2Answer::default()
        },
        "/inner" => H2Answer {
            interim: Some(vec![("link", "</a>; rel=preload".to_owned())]),
            head: vec![cookie(), value("a b\tc")],
            ..H2Answer::default()
        },
        "/trailers" => H2Answer {
            head: vec![cookie()],
            trailers: Some(vec![value("t ")]),
            ..H2Answer::default()
        },
        "/sound-trailers" => H2Answer {
            head: vec![cookie()],
            trailers: Some(vec![value("a b")]),
            ..H2Answer::default()
        },
        "/trailers-of-16384" | "/trailers-of-16385" => {
            let size: usize = parts.uri.path()["/trailers-of-".len()..].parse().unwrap();
            // The value's own length, its space included.
            let length = size - 32 - "x-v".len();
            H2Answer {
                head: vec![cookie()],
                trailers: Some(vec![value(&format!("{} ", "t".repeat(length - 1)))]),
                ..H2Answer::default()
            }
        }
        _ => {
            let seen: Vec<&str> = parts
                .headers
                .get_all("cookie")
                .iter()
                .map(|value| value.to_str().unwrap())
                .collect();
            H2Answer {
                head: vec![("x-seen-cookie", seen.join("; "))],
                ..H2Answer::default()
            }
        }
    }
}

/// The cookies `session` sends to the [`h2_fields`] server at `addr`.
async fn seen_cookie(executor: &Executor, session: &mut Session, addr: SocketAddr) -> String {
    let hop = executor
        .send(
            session,
            &get(format!("http://{addr}/seen")),
            within(TIMEOUT),
        )
        .await;
    let values = header_values(response(&hop), "x-seen-cookie");
    String::from_utf8(values.concat()).unwrap()
}

/// How a hop fails at a response that breaks HTTP rules, in `stage`.
fn broke_rules(stage: FailureStage) -> Failure {
    Failure {
        kind: FailureKind::Protocol,
        stage,
        message: "the response broke HTTP rules",
    }
}

/// Ruling R95. Under HTTP/2, a field value that starts or ends with a space
/// or a tab (RFC 9113 §8.2.1), or a `te` field (§8.2.2), makes a response
/// malformed, and a client must not accept it (§8.1.1). h2 lets both
/// through, so the hop checks the head: each such head fails it as
/// `protocol` in `headers`, before its `Set-Cookie` reaches the jar, so the
/// next request to the same origin, on the same session, carries no cookie.
/// The control, a head from the same server with spaces and tabs only inside
/// a value, passes and stores its cookie.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_head_with_malformed_fields_fails_and_sets_no_cookie() {
    let addr = spawn_h2_answers(h2_fields).await;
    let executor = executor(HttpVersion::Http2);
    for path in ["/trailing-space", "/leading-tab", "/te"] {
        let mut session = executor.new_session();
        let url = format!("http://{addr}{path}");
        let hop = executor
            .send(&mut session, &get(url), within(TIMEOUT))
            .await;
        assert_eq!(
            hop.outcome.err(),
            Some(broke_rules(FailureStage::Headers)),
            "{path}"
        );
        assert!(hop.connection.is_some(), "{path}");
        assert_eq!(
            seen_cookie(&executor, &mut session, addr).await,
            "",
            "{path}"
        );
    }

    let mut session = executor.new_session();
    let url = format!("http://{addr}/inner");
    let hop = executor
        .send(&mut session, &get(url), within(TIMEOUT))
        .await;
    assert_eq!(header_values(response(&hop), "x-v"), [b"a b\tc"]);
    assert_eq!(seen_cookie(&executor, &mut session, addr).await, "a=1");
}

/// Ruling R95. A malformed head on a stream the server leaves open fails the
/// hop as `protocol` in `headers`, and the client resets the stream with
/// `PROTOCOL_ERROR` (0x1), as RFC 9113 §8.1.1 asks, not `CANCEL` (0x8).
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_head_with_te_resets_its_stream_with_protocol_error() {
    let server = spawn_h2_head_with_te().await;
    let executor = executor(HttpVersion::Http2);
    let hop = send(&executor, &get(format!("http://{}/", server.addr))).await;
    assert_eq!(hop.outcome.err(), Some(broke_rules(FailureStage::Headers)));
    // With the executor gone, h2 closes the connection, which ends the
    // server's read if no reset came first.
    drop(executor);
    // A guard against a hang, not a timing.
    let code = tokio::time::timeout(TIMEOUT, server.code())
        .await
        .expect("the server saw a reset or the close");
    assert_eq!(code, Some(0x1));
}

/// Ruling R95. An interim response is a field section too, so a `103` with a
/// value that ends with a space fails the hop as `protocol` in `headers`,
/// though a sound final head follows it, and the jar keeps none of that
/// head's cookies. The control's `103` holds spaces only inside a value, and
/// its hop passes (see
/// [`an_http2_head_with_malformed_fields_fails_and_sets_no_cookie`]).
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_interim_head_with_malformed_fields_fails_the_hop() {
    let addr = spawn_h2_answers(h2_fields).await;
    let executor = executor(HttpVersion::Http2);
    let mut session = executor.new_session();
    let url = format!("http://{addr}/interim");
    let hop = executor
        .send(&mut session, &get(url), within(TIMEOUT))
        .await;
    assert_eq!(hop.outcome.err(), Some(broke_rules(FailureStage::Headers)));
    assert_eq!(seen_cookie(&executor, &mut session, addr).await, "");
}

/// Ruling R95. Trailers are a field section too: a value in them that ends
/// with a space fails the hop's body as `protocol` in `body`, while trailers
/// with spaces only inside a value pass, and are dropped as ever. Ruling
/// R100: the sound head came first and its cookie was stored as it arrived,
/// so the cookie stays though the trailers fail: the next request on the
/// same session carries it.
#[tokio::test(flavor = "multi_thread")]
async fn http2_trailers_with_malformed_fields_fail_the_body() {
    let addr = spawn_h2_answers(h2_fields).await;
    let executor = executor(HttpVersion::Http2);
    let mut session = executor.new_session();
    let url = format!("http://{addr}/trailers");
    let hop = executor
        .send(&mut session, &get(url), within(TIMEOUT))
        .await;
    assert_eq!(hop.outcome.err(), Some(broke_rules(FailureStage::Body)));
    assert!(hop.timing.to_headers.is_some());
    assert_eq!(seen_cookie(&executor, &mut session, addr).await, "a=1");

    let hop = send(&executor, &get(format!("http://{addr}/sound-trailers"))).await;
    let got = response(&hop);
    assert_eq!(got.body, b"ok");
    assert!(header_values(got, "x-v").is_empty(), "trailers are dropped");
}

/// Rulings R98 and R102, a limit of h2 0.4.20 and not a choice. h2 keeps a
/// trailer section's fields while they fit in its 16 KiB limit and drops the
/// rest without a word, so Vush's own checks see only the fields it keeps.
/// One field whose value ends with a space, of 16,384 bytes as h2 counts it,
/// is kept and fails the hop's body; of 16,385 it is dropped, and the hop
/// passes. The one field is the whole section, so no order of fields comes
/// into it. Once h2 refuses such a section, this test fails, and the
/// schema's HTTP/2 rules and BACKLOG's deferred h2 list change with it.
#[tokio::test(flavor = "multi_thread")]
async fn http2_trailers_past_16_kib_are_checked_only_as_far_as_h2_keeps_them() {
    let addr = spawn_h2_answers(h2_fields).await;
    let executor = executor(HttpVersion::Http2);
    let hop = send(&executor, &get(format!("http://{addr}/trailers-of-16384"))).await;
    assert_eq!(hop.outcome.err(), Some(broke_rules(FailureStage::Body)));
    let hop = send(&executor, &get(format!("http://{addr}/trailers-of-16385"))).await;
    assert_eq!(response(&hop).body, b"ok");
}

/// Ruling R105, a limit of h2 0.4.20 and not a choice. A trailer section
/// must not carry a pseudo-header field (RFC 9113 §8.3), which makes the
/// response malformed (§8.1.1), but h2 takes one without a word and hands
/// over the trailers without it, so Vush never sees it and the hop passes.
/// Once h2 refuses such trailers, this test fails, and the schema's HTTP/2
/// rules and BACKLOG's deferred h2 list change with it.
#[tokio::test(flavor = "multi_thread")]
async fn http2_trailers_with_a_pseudo_header_pass_as_h2_drops_it() {
    let addr = spawn_raw(h2_200_then_trailers_with_a_pseudo_header).await;
    let hop = send(
        &executor(HttpVersion::Http2),
        &get(format!("http://{addr}/")),
    )
    .await;
    assert_eq!(response(&hop).body, b"ok");
}

/// Ruling R106, a limit of h2 0.4.20 and not a choice. h2 refuses a field
/// section with a `te` other than `trailers` (RFC 9113 §8.2.2), as it does
/// one with a connection-specific field or a misplaced or repeated
/// pseudo-header field, when the frame that holds the field ends on a field
/// boundary. When that frame ends inside a later field, h2 forgets the
/// refusal at the split and drops the field without a word, so the hop
/// passes and Vush never sees the field, while the later field arrives
/// whole. Once h2
/// refuses such a head, this test fails, and the schema's HTTP/2 rules and
/// BACKLOG's deferred h2 list change with it.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_te_field_split_from_the_next_field_passes_as_h2_drops_it() {
    let executor = executor(HttpVersion::Http2);
    let whole = spawn_raw(h2_head_with_te_gzip).await;
    let hop = send(&executor, &get(format!("http://{whole}/"))).await;
    assert_eq!(hop.outcome.err(), Some(broke_rules(FailureStage::Headers)));

    let split = spawn_raw(h2_head_with_te_gzip_split_inside_the_next_field).await;
    let hop = send(&executor, &get(format!("http://{split}/"))).await;
    let got = response(&hop);
    assert_eq!(got.status, 200);
    assert!(header_values(got, "te").is_empty(), "h2 dropped the field");
    assert_eq!(header_values(got, "x-v"), [b"v".to_vec()]);
}

/// Ruling R108, a limit of h2 0.4.20 and not a choice. A pseudo-header field
/// defined for requests, such as `:path`, must not appear in a response
/// (RFC 9113 §8.3), which makes it malformed, but h2 builds the head from
/// `:status` alone and drops the rest without a word. So Vush never sees
/// it: the hop passes, and the head's `Set-Cookie` reaches the session's
/// jar, as the next request to the same host, on another port, shows
/// (cookies ignore ports, RFC 6265 §8.5). Once h2 refuses such a head, this
/// test fails, and the schema's HTTP/2 rules, the architecture notes'
/// cookie rule and BACKLOG's deferred h2 list change with it.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_head_with_a_request_pseudo_header_passes_and_sets_its_cookie() {
    let executor = executor(HttpVersion::Http2);
    let mut session = executor.new_session();
    let raw = spawn_raw(h2_200_with_a_path_and_a_cookie).await;
    let url = format!("http://{raw}/");
    let hop = executor
        .send(&mut session, &get(url), within(TIMEOUT))
        .await;
    assert_eq!(response(&hop).status, 200);
    let fields = spawn_h2_answers(h2_fields).await;
    assert_eq!(seen_cookie(&executor, &mut session, fields).await, "a=1");
}

/// A reset the server sends on a `204` or `304` that declares a length
/// above 0 fails the hop as `connection_closed`, as one the server sends on
/// any other response does.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_304_the_server_resets_is_connection_closed() {
    let addr = spawn_raw(h2_304_of_length_80_then_protocol_reset).await;
    let hop = send(
        &executor(HttpVersion::Http2),
        &get(format!("http://{addr}/")),
    )
    .await;
    assert_eq!(
        failure(&hop),
        (FailureKind::ConnectionClosed, FailureStage::Body)
    );
    assert!(hop.timing.to_headers.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_requests_send_nothing() {
    let listener = CountingListener::bind().await;
    let addr = listener.addr;
    let ftp = get(format!("ftp://{addr}/"));
    let mut control = get(format!("http://{addr}/"));
    control.headers = pairs(&[("X-Bad", "a\r\nb")]);
    control.body = Some(HttpBody::Text("body".to_owned()));
    let mut forbidden = get(format!("http://{addr}/"));
    forbidden.headers = pairs(&[("Connection", "close")]);
    forbidden.body = Some(HttpBody::Text("body".to_owned()));

    let executor = executor(HttpVersion::Auto);
    for request in [ftp, control, forbidden] {
        let hop = send(&executor, &request).await;
        assert_eq!(
            failure(&hop),
            (FailureKind::InvalidRequest, FailureStage::Prepare),
            "{request:?}"
        );
        assert_eq!(hop.sizes.sent, 0);
        assert_eq!(hop.connection, None);
    }
    assert_eq!(listener.accepted().await, 0);
}

/// JSON has no NaN or infinity, so a body holding one fails before any
/// connection, wherever in the body it sits.
#[tokio::test(flavor = "multi_thread")]
async fn a_json_body_with_a_non_finite_number_sends_nothing() {
    let listener = CountingListener::bind().await;
    let executor = executor(HttpVersion::Auto);
    for n in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut request = get(format!("http://{}/", listener.addr));
        request.method = method("POST");
        request.body = Some(HttpBody::Json(JsonValue::Object(vec![(
            "n".to_owned(),
            JsonValue::Array(vec![JsonValue::Number(JsonNumber::Float(n))]),
        )])));
        let hop = send(&executor, &request).await;
        assert_eq!(
            failure(&hop),
            (FailureKind::InvalidRequest, FailureStage::Prepare),
            "{n}"
        );
        let message = hop.outcome.as_ref().err().map(|failure| failure.message);
        assert_eq!(
            message,
            Some("the JSON body holds a number that isn't finite")
        );
        assert_eq!(hop.sizes.sent, 0);
        assert_eq!(hop.connection, None);
    }
    assert_eq!(listener.accepted().await, 0);
}

/// `1` inside `levels` arrays, built with a loop.
fn nested(levels: usize) -> JsonValue {
    let mut value = JsonValue::Number(JsonNumber::Int(1));
    for _ in 0..levels {
        value = JsonValue::Array(vec![value]);
    }
    value
}

/// Drops the JSON body of `request`, which [`nested`] built, one level at a
/// time, with a loop, since dropping it whole recurses once per level.
fn take_apart(request: &mut HttpRequest) {
    let Some(HttpBody::Json(mut value)) = request.body.take() else {
        return;
    };
    while let JsonValue::Array(items) = &mut value {
        let Some(inner) = items.pop() else {
            return;
        };
        value = inner;
    }
}

/// Ruling R97. A JSON body nested 128 levels, the most an executor sends,
/// arrives whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_json_body_nested_128_levels_is_sent_whole() {
    let addr = spawn_auto(echo).await;
    let mut request = get(format!("http://{addr}/"));
    request.method = method("POST");
    request.body = Some(HttpBody::Json(nested(128)));
    let seen = Echo::of(&send(&executor(HttpVersion::Auto), &request).await);
    assert_eq!(
        seen.body,
        format!("{}1{}", "[".repeat(128), "]".repeat(128)).as_bytes()
    );
}

/// Ruling R97. A JSON body nested deeper than 128 levels fails as
/// `invalid_request` in `prepare`, with its own text, before any connection.
/// One 100,000 levels deep fails the same way: the executor stops at the
/// limit, so it never recurses through all its levels, and the stack holds.
/// The test builds it and takes it apart with loops, since its own drop would
/// recurse too.
#[tokio::test(flavor = "multi_thread")]
async fn a_json_body_nested_deeper_than_128_levels_sends_nothing() {
    let listener = CountingListener::bind().await;
    let executor = executor(HttpVersion::Auto);
    for levels in [129, 100_000] {
        let mut request = get(format!("http://{}/", listener.addr));
        request.method = method("POST");
        request.body = Some(HttpBody::Json(nested(levels)));
        let hop = send(&executor, &request).await;
        take_apart(&mut request);
        assert_eq!(
            hop.outcome.err(),
            Some(Failure {
                kind: FailureKind::InvalidRequest,
                stage: FailureStage::Prepare,
                message: "the JSON body is nested deeper than 128 levels",
            }),
            "{levels}"
        );
        assert_eq!(hop.sizes.sent, 0, "{levels}");
        assert_eq!(hop.connection, None, "{levels}");
    }
    assert_eq!(listener.accepted().await, 0);
}

/// RFC 9110 §9.3.8: a `TRACE` request carries no credentials, cookies or
/// content. On each transport, one that sets `Authorization`,
/// `Proxy-Authorization` or `Cookie`, in any letter case, or has a body of
/// any kind, fails as `invalid_request` in `prepare` with its fixed text,
/// and nothing reaches the server.
#[tokio::test(flavor = "multi_thread")]
async fn a_trace_with_credentials_or_a_body_sends_nothing() {
    const CREDENTIALS: &str = "a TRACE request can't send credentials or cookies";
    const BODY: &str = "a TRACE request can't have a body";
    let listener = CountingListener::bind().await;
    let url = format!("http://{}/", listener.addr);
    let trace = |headers: &[(&str, &str)], body: Option<HttpBody>| {
        let mut request = get(url.clone());
        request.method = method("TRACE");
        request.headers = pairs(headers);
        request.body = body;
        request
    };
    let cases = [
        (trace(&[("Authorization", "Bearer x")], None), CREDENTIALS),
        (
            trace(&[("proxy-authorization", "Basic x")], None),
            CREDENTIALS,
        ),
        (trace(&[("X-A", "v"), ("COOKIE", "a=1")], None), CREDENTIALS),
        (trace(&[], Some(HttpBody::Text("x".to_owned()))), BODY),
        (trace(&[], Some(HttpBody::Form(pairs(&[("a", "1")])))), BODY),
        (
            trace(&[], Some(HttpBody::Json(JsonValue::Bool(true)))),
            BODY,
        ),
    ];
    for version in [HttpVersion::Http1, HttpVersion::Http2] {
        let executor = executor(version);
        for (request, message) in &cases {
            let hop = send(&executor, request).await;
            assert_eq!(
                hop.outcome.as_ref().err(),
                Some(&Failure {
                    kind: FailureKind::InvalidRequest,
                    stage: FailureStage::Prepare,
                    message,
                }),
                "{version:?}: {request:?}"
            );
            assert_eq!(hop.sizes.sent, 0, "{version:?}");
            assert_eq!(hop.connection, None, "{version:?}");
        }
    }
    assert_eq!(listener.accepted().await, 0);
}

/// RFC 9110 §10.1.1: a request without content can't send a 100-continue
/// expectation. On each transport, an `Expect` that holds one, in any
/// letter case and anywhere in a list, with no body or an empty one, fails
/// as `invalid_request` in `prepare` with its fixed text, and nothing
/// reaches the server.
#[tokio::test(flavor = "multi_thread")]
async fn an_expect_without_content_sends_nothing() {
    let listener = CountingListener::bind().await;
    let mut cases = Vec::new();
    for (name, value) in [
        ("Expect", "100-continue"),
        ("expect", "100-Continue"),
        ("EXPECT", "foo, 100-Continue"),
    ] {
        for body in [None, Some(HttpBody::Text(String::new()))] {
            let mut request = get(format!("http://{}/", listener.addr));
            request.method = method("POST");
            request.headers = pairs(&[("X-A", "v"), (name, value)]);
            request.body = body;
            cases.push(request);
        }
    }
    for version in [HttpVersion::Http1, HttpVersion::Http2] {
        let executor = executor(version);
        for request in &cases {
            let hop = send(&executor, request).await;
            assert_eq!(
                hop.outcome.as_ref().err(),
                Some(&Failure {
                    kind: FailureKind::InvalidRequest,
                    stage: FailureStage::Prepare,
                    message: "a request without a body can't expect 100-continue",
                }),
                "{version:?}: {request:?}"
            );
            assert_eq!(hop.sizes.sent, 0, "{version:?}");
            assert_eq!(hop.connection, None, "{version:?}");
        }
    }
    assert_eq!(listener.accepted().await, 0);
}

/// The control for [`an_expect_without_content_sends_nothing`]: with
/// content, the request goes out on each transport, and the server sees
/// its `Expect` and its body.
#[tokio::test(flavor = "multi_thread")]
async fn an_expect_with_content_is_sent() {
    let addr = spawn_auto(echo).await;
    for version in [HttpVersion::Http1, HttpVersion::Http2] {
        let mut request = get(format!("http://{addr}/"));
        request.method = method("POST");
        request.headers = pairs(&[("Expect", "foo, 100-Continue")]);
        request.body = Some(HttpBody::Text("x".to_owned()));
        let seen = Echo::of(&send(&executor(version), &request).await);
        assert_eq!(seen.values("expect"), ["foo, 100-Continue"], "{version:?}");
        assert_eq!(seen.body, b"x", "{version:?}");
    }
}

fn with_distinct_headers(url: String, count: usize) -> HttpRequest {
    let mut request = get(url);
    request.headers = (0..count).map(|n| (format!("x-{n}"), "v".into())).collect();
    request
}

/// A request holds at most `MAX_REQUEST_HEADERS` header names of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_with_too_many_headers_fails_in_prepare() {
    let most = MAX_REQUEST_HEADERS;
    let listener = CountingListener::bind().await;
    let request = with_distinct_headers(format!("http://{}/", listener.addr), most + 1);
    let hop = send(&executor(HttpVersion::Auto), &request).await;
    assert_eq!(
        failure(&hop),
        (FailureKind::InvalidRequest, FailureStage::Prepare)
    );
    assert_eq!(hop.connection, None);
    assert_eq!(listener.accepted().await, 0);

    // The most a request can hold reaches hyper, which adds its own headers
    // without a panic. HTTP/1.1 servers refuse more than 100 headers: the
    // answer is `431`, or a reset while the headers are still being written.
    // The HTTP/2 server takes them, since they fit its header list.
    let addr = spawn_auto(echo).await;
    let request = with_distinct_headers(format!("http://{addr}/"), most);
    let hop = send(&executor(HttpVersion::Http1), &request).await;
    assert!(hop.connection.is_some());
    match &hop.outcome {
        Ok(response) => assert_eq!(response.status, 431),
        Err(error) => assert_eq!(error.kind, FailureKind::ConnectionClosed),
    }
    let hop = send(&executor(HttpVersion::Http2), &request).await;
    assert!(hop.connection.is_some());
    match &hop.outcome {
        Ok(response) => assert_eq!(response.status, 200),
        Err(error) => panic!("HTTP/2 should accept {most} headers: {error:?}"),
    }
}

/// `prepare` can't be cut short, so its time is charged once it is done.
/// Copying a 4 MiB body takes far longer than the microsecond allowed. The
/// microsecond counts from before `send` starts, so it may be up by then,
/// and the hop fails the same way, before preparing. A request that fails
/// its checks says so even when its deadline passed while it was prepared;
/// the in-crate test
/// `a_failed_check_wins_over_a_deadline_that_passed_in_prepare` pins that
/// with a deadline already up, as no timing through `send` can. Here those
/// requests get the usual timeout.
#[tokio::test(flavor = "multi_thread")]
async fn a_prepare_that_uses_up_the_timeout_fails_in_prepare() {
    let listener = CountingListener::bind().await;
    let mut request = get(format!("http://{}/", listener.addr));
    request.body = Some(HttpBody::Text("x".repeat(4 * MIB as usize)));
    let executor = executor(HttpVersion::Auto);
    let hop = send_within(&executor, &request, Duration::from_micros(1)).await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Prepare));
    assert_eq!(hop.sizes.sent, 0);
    assert_eq!(hop.connection, None);

    // A request that fails its checks says so and sends nothing. The JSON
    // body's NaN is found only after its 4 MiB string is encoded.
    let mut late = get(format!("http://{}/", listener.addr));
    late.method = method("POST");
    late.body = Some(HttpBody::Json(JsonValue::Array(vec![
        JsonValue::String("x".repeat(4 * MIB as usize)),
        JsonValue::Number(JsonNumber::Float(f64::NAN)),
    ])));
    let hop = send_within(&executor, &late, TIMEOUT).await;
    assert_eq!(
        failure(&hop),
        (FailureKind::InvalidRequest, FailureStage::Prepare)
    );
    let message = hop.outcome.as_ref().err().map(|failure| failure.message);
    assert_eq!(
        message,
        Some("the JSON body holds a number that isn't finite")
    );
    assert_eq!(hop.sizes.sent, 0);

    // So does one whose checks fail at once.
    let ftp = get(format!("ftp://{}/", listener.addr));
    let hop = send_within(&executor, &ftp, TIMEOUT).await;
    assert_eq!(
        failure(&hop),
        (FailureKind::InvalidRequest, FailureStage::Prepare)
    );
    assert_eq!(hop.sizes.sent, 0);
    assert_eq!(listener.accepted().await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_zero_timeout_fails_in_prepare() {
    let listener = CountingListener::bind().await;
    let hop = send_within(
        &executor(HttpVersion::Auto),
        &get(format!("http://{}/", listener.addr)),
        Duration::ZERO,
    )
    .await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Prepare));
    assert_eq!(hop.connection, None);
    assert_eq!(listener.accepted().await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_never_show_the_url() {
    let refused = refused_port();
    let ca = TestCa::generate();
    let untrusted = spawn_tls(echo, &[b"http/1.1"], None, ca.leaf_for_ip(LOCALHOST)).await;
    let executor = trusting(&TestCa::generate(), HttpVersion::Auto);
    for (addr, kind) in [
        (refused.addr, FailureKind::Connect),
        (untrusted, FailureKind::Tls),
    ] {
        let url = format!("https://{addr}/secret-path?token=hunter2");
        let hop = send(&executor, &get(url)).await;
        assert_eq!(failure(&hop), (kind, FailureStage::Connect));
        let error = hop.outcome.as_ref().unwrap_err();
        let shown = format!("{error} {error:?} {hop:?}");
        for secret in ["hunter2", "secret-path", "127.0.0.1"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }
}

/// hyper's default of 100 response headers is pinned here: the 101st makes
/// the head too large.
#[tokio::test(flavor = "multi_thread")]
async fn a_head_of_100_headers_passes_and_101_is_too_large() {
    let executor = executor(HttpVersion::Http1);
    let addr = spawn_raw(hundred_headers).await;
    let hop = send(&executor, &get(format!("http://{addr}/"))).await;
    let Ok(response) = &hop.outcome else {
        panic!("100 headers should pass: {:?}", hop.outcome)
    };
    assert_eq!(response.status, 200);

    let addr = spawn_raw(hundred_and_one_headers).await;
    let hop = send(&executor, &get(format!("http://{addr}/"))).await;
    assert_eq!(
        failure(&hop),
        (FailureKind::Protocol, FailureStage::Headers)
    );
    let Err(failed) = &hop.outcome else {
        unreachable!()
    };
    assert_eq!(failed.message, "the response head is too large");
}

/// The head buffer is 417,792 bytes, 408 KiB. hyper parses what it has
/// before it checks the size, and a head is too large only when it is still
/// incomplete with at least that much buffered. So a head of up to 417,792
/// bytes always passes, within the 100-header cap. One read fills all of the
/// buffer's spare capacity, which can be more than the limit leaves, so a
/// longer head can pass when one read carries it past the limit: measured
/// here, 600 KB passed, and 840 KB and 1 MB failed. Memory stays bounded by
/// hyper's read buffer either way.
#[tokio::test(flavor = "multi_thread")]
async fn a_head_that_fills_the_buffer_passes_and_1_mb_is_too_large() {
    let head = head_of_len(HEAD_BUFFER_BYTES);
    assert_eq!(head.len(), 417_792);
    assert!(head.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(head.ends_with(b"\r\ncontent-length: 0\r\n\r\n"));
    let executor = executor(HttpVersion::Http1);
    let addr = spawn_raw(head_of_the_buffer).await;
    let hop = send(&executor, &get(format!("http://{addr}/"))).await;
    let Ok(response) = &hop.outcome else {
        panic!(
            "a head that fills the buffer should pass: {:?}",
            hop.outcome
        )
    };
    assert_eq!(response.status, 200);

    let addr = spawn_raw(head_of_1_mb).await;
    let hop = send(&executor, &get(format!("http://{addr}/"))).await;
    assert_eq!(
        failure(&hop),
        (FailureKind::Protocol, FailureStage::Headers)
    );
    let Err(failed) = &hop.outcome else {
        unreachable!()
    };
    assert_eq!(failed.message, "the response head is too large");
}

/// Ruling R96. An HTTP/2 head may hold 16 KiB, counted as RFC 9113 §6.5.2
/// counts it: each field's name and value plus 32 bytes, `:status`
/// included. h2's own server sends only the fields it is given, so the count
/// is exact: `:status: 200` is 42 bytes, and `x-big` with a value of `n`
/// bytes is 37 + `n`. A head of 16,384 bytes passes whole, and one of 16,385
/// is a protocol failure in `headers`, not a reset or a hang.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_head_of_16_kib_passes_and_one_byte_more_fails() {
    let addr = spawn_h2_answers(|parts| {
        let size: usize = parts.uri.path()[1..].parse().unwrap();
        H2Answer {
            head: vec![("x-big", "a".repeat(size - 42 - 37))],
            ..H2Answer::default()
        }
    })
    .await;
    let executor = executor(HttpVersion::Http2);

    let hop = send(&executor, &get(format!("http://{addr}/16384"))).await;
    let got = response(&hop);
    assert_eq!(got.status, 200);
    assert_eq!(header_values(got, "x-big"), [b"a".repeat(16_305)]);

    let hop = send(&executor, &get(format!("http://{addr}/16385"))).await;
    assert_eq!(
        hop.outcome,
        Err(Failure {
            kind: FailureKind::Protocol,
            stage: FailureStage::Headers,
            message: "the response broke HTTP rules",
        })
    );
}

/// Rulings R111 and R112. h2 0.4.20 counts a head's size anew at each frame
/// from the fields it has stored so far, `:path` included, but leaves
/// `:protocol` out, so `:protocol` counts toward the 16 KiB only in its own
/// frame. The first two servers send `:status: 200` and a pseudo-header field
/// counted as 8,192 bytes in a `HEADERS` frame, then `x-big` in a
/// `CONTINUATION`, so that `:status` and `x-big` count 16,384. With
/// `:protocol`, the head of 24 KiB in full passes, as h2 drops `:protocol`
/// (R108). With `:path`, which h2 counts in every frame, it fails as `protocol`
/// in `headers`, as the 16 KiB test's `/16385` does. In one `HEADERS` frame,
/// `:protocol` counts: a head of `:status`, the same `:protocol` and an `x-big`
/// that count 16,385 fails the same way, though it counts 8,193 without
/// `:protocol`. An h2 that counts `:protocol` throughout, or not at all, fails
/// this test.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_head_counts_its_protocol_field_only_in_its_own_frame() {
    let executor = executor(HttpVersion::Http2);

    let addr = spawn_raw(h2_head_with_a_protocol_then_16_kib).await;
    let hop = send(&executor, &get(format!("http://{addr}/"))).await;
    let got = response(&hop);
    assert_eq!(got.status, 200);
    assert_eq!(header_values(got, "x-big"), [b"a".repeat(16_305)]);

    let addr = spawn_raw(h2_head_with_a_path_then_16_kib).await;
    let hop = send(&executor, &get(format!("http://{addr}/"))).await;
    assert_eq!(hop.outcome.err(), Some(broke_rules(FailureStage::Headers)));

    let addr = spawn_raw(h2_head_over_16_kib_with_a_protocol_in_one_frame).await;
    let hop = send(&executor, &get(format!("http://{addr}/"))).await;
    assert_eq!(hop.outcome.err(), Some(broke_rules(FailureStage::Headers)));
}
