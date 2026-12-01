//! The HTTP/2 stream gate under `version: http2`, and under `auto` when ALPN
//! picks HTTP/2. A hop waits in Vush's own queue, in `connect`, until its
//! connection has a free stream, so a hop that ends there never sends its
//! request. Hops take streams in the order they asked, up to the server's
//! limit as it changes. A `GOAWAY` moves the hops still waiting, and a dead
//! connection moves them or fails them in `connect`. Under `auto`, an origin
//! keeps one HTTP/2 connection, however many hops' connects ALPN makes
//! HTTP/2.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;
use vush_core::plan::HttpVersion;
use vush_core::protocol::http::{HttpBody, HttpHop, HttpRequest};
use vush_core::protocol::{FailureKind, FailureStage};
use vush_http::Executor;

use crate::common::{
    LOCALHOST, MIB, RawScript, StreamServer, TIMEOUT, TestCa, echo, executor, failure, get, method,
    poll_once, response, send, send_within, spawn_counted_tls, spawn_h2_ids, spawn_h2_streams,
    spawn_raw_h2, spawn_refusing_h2, trusting,
};

/// A hop on a session of its own, as a future that owns what it needs, so a
/// test can poll it and then spawn it.
fn owned(
    executor: &Arc<Executor>,
    request: HttpRequest,
    timeout: Duration,
) -> Pin<Box<impl Future<Output = HttpHop> + Send + 'static>> {
    let executor = executor.clone();
    Box::pin(async move { send_within(&executor, &request, timeout).await })
}

/// Sends `request` on a session of its own, on a task of its own.
fn spawned(executor: &Arc<Executor>, request: HttpRequest) -> JoinHandle<HttpHop> {
    tokio::spawn(owned(executor, request, TIMEOUT))
}

/// A `POST` of 32 MiB to `url`.
fn upload(url: String) -> HttpRequest {
    let mut request = get(url);
    request.method = method("POST");
    request.body = Some(HttpBody::Text("x".repeat(32 << 20)));
    request
}

/// Codex's scenario. The server's one stream is held, and a second hop runs
/// out of time waiting for it, in `connect`. Its request never reaches the
/// server, even once the stream is released, and the control hop after it
/// goes on the same connection.
async fn an_expired_hop_never_reaches_the_server(version: HttpVersion) {
    let ca = TestCa::generate();
    let mut server = spawn_h2_streams(Some(1), Some(&ca)).await;
    let addr = server.addr;
    let executor = Arc::new(trusting(&ca, version));

    let a = spawned(&executor, get(format!("https://{addr}/hold-first")));
    assert_eq!(server.arrival().await, "/hold-first");
    let b = send_within(
        &executor,
        &get(format!("https://{addr}/expired")),
        Duration::from_millis(300),
    )
    .await;
    assert_eq!(failure(&b), (FailureKind::Timeout, FailureStage::Connect));
    assert_eq!(b.connection, None);
    assert!(b.timing.setup.is_none());

    server.release("/hold-first");
    let a = a.await.unwrap();
    response(&a);
    let c = send(&executor, &get(format!("https://{addr}/control"))).await;
    response(&c);
    assert_eq!(c.connection, a.connection);
    assert!(c.timing.setup.is_none());
    assert_eq!(server.received(), ["/hold-first", "/control"]);
    assert_eq!(server.most_open(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_hop_never_reaches_the_server_over_http2() {
    an_expired_hop_never_reaches_the_server(HttpVersion::Http2).await;
}

/// ALPN picks `h2`, so the same holds under `auto`.
#[tokio::test(flavor = "multi_thread")]
async fn an_expired_hop_never_reaches_the_server_over_auto() {
    an_expired_hop_never_reaches_the_server(HttpVersion::Auto).await;
}

/// Codex's second scenario (ruling R14). A hop waits at the gate behind the
/// connection's one stream, and its deadline passes before the stream frees.
/// The freed stream goes to it, and its next poll takes the slot before its
/// timer can fire. It hands h2 nothing: it fails as `timeout` in `connect`,
/// naming no connection, and its request never reaches the server.
///
/// The held hop is driven on the test's own task, so its slot frees, and the
/// waiting hop's place is granted, in a poll the test makes.
async fn an_expired_hop_granted_a_stream_never_sends(version: HttpVersion) {
    let ca = TestCa::generate();
    let mut server = spawn_h2_streams(Some(1), Some(&ca)).await;
    let addr = server.addr;
    let executor = Arc::new(trusting(&ca, version));

    let mut a = owned(
        &executor,
        get(format!("https://{addr}/hold-first")),
        TIMEOUT,
    );
    tokio::select! {
        biased;
        _ = &mut a => panic!("the held hop ended"),
        path = server.arrival() => assert_eq!(path, "/hold-first"),
    }
    let timeout = Duration::from_millis(300);
    let mut b = owned(&executor, get(format!("https://{addr}/expired")), timeout);
    assert!(poll_once(&mut b).await.is_pending(), "b waits at the gate");
    // b's deadline is at most `timeout` after its first poll. This waits
    // until it has passed, and 10 ms more, past the timer's 1 ms tick, so
    // b's timer is due too, as in Codex's scenario: the hop must not need
    // it. It waits for a condition, and times nothing.
    let passed = Instant::now() + timeout + Duration::from_millis(10);
    while Instant::now() < passed {
        tokio::task::yield_now().await;
    }

    server.release("/hold-first");
    let a = a.await;
    response(&a);
    let Poll::Ready(b) = poll_once(&mut b).await else {
        panic!("b still waits, though a's stream went to it");
    };
    assert_eq!(failure(&b), (FailureKind::Timeout, FailureStage::Connect));
    assert_eq!(b.connection, None);
    assert!(b.timing.setup.is_none());

    let c = send(&executor, &get(format!("https://{addr}/control"))).await;
    response(&c);
    assert_eq!(c.connection, a.connection);
    assert_eq!(server.received(), ["/hold-first", "/control"]);
    assert_eq!(server.most_open(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_hop_granted_a_stream_never_sends_over_http2() {
    an_expired_hop_granted_a_stream_never_sends(HttpVersion::Http2).await;
}

/// ALPN picks `h2`, so the same holds under `auto`.
#[tokio::test(flavor = "multi_thread")]
async fn an_expired_hop_granted_a_stream_never_sends_over_auto() {
    an_expired_hop_granted_a_stream_never_sends(HttpVersion::Auto).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_waiting_hop_never_reaches_the_server() {
    let ca = TestCa::generate();
    let mut server = spawn_h2_streams(Some(1), Some(&ca)).await;
    let addr = server.addr;
    let executor = Arc::new(trusting(&ca, HttpVersion::Http2));

    let a = spawned(&executor, get(format!("https://{addr}/hold-first")));
    assert_eq!(server.arrival().await, "/hold-first");
    let mut b = owned(&executor, get(format!("https://{addr}/expired")), TIMEOUT);
    assert!(poll_once(&mut b).await.is_pending());
    drop(b);

    server.release("/hold-first");
    let a = a.await.unwrap();
    response(&a);
    let c = send(&executor, &get(format!("https://{addr}/control"))).await;
    response(&c);
    assert_eq!(c.connection, a.connection);
    assert!(c.timing.setup.is_none());
    assert_eq!(server.received(), ["/hold-first", "/control"]);
    assert_eq!(server.most_open(), 1);
}

/// Two hops are polled before any connection exists. The connection both go
/// on takes no stream until the server's first `SETTINGS`, which allow one.
/// The first hop, which asked first, takes it, and its request reaches the
/// server while the second still waits, so the second runs out of time at
/// the connection's gate, behind it, in `connect`, without sending its
/// request. Its 2 s deadline leaves the connection time to come up first,
/// and the test fails if it doesn't. Its callers run on one thread, so no
/// connect runs, and ends, between the two polls: under `http2` the server
/// accepts one connection, and under `auto` two, one for each hop's
/// connect.
async fn two_hops_at_once_send_one_request(version: HttpVersion) {
    assert_eq!(
        tokio::runtime::Handle::current().runtime_flavor(),
        tokio::runtime::RuntimeFlavor::CurrentThread,
        "two_hops_at_once_send_one_request needs a one-thread runtime"
    );
    let ca = TestCa::generate();
    let mut server = spawn_h2_streams(Some(1), Some(&ca)).await;
    let addr = server.addr;
    let executor = Arc::new(trusting(&ca, version));

    let mut a = owned(
        &executor,
        get(format!("https://{addr}/hold-first")),
        TIMEOUT,
    );
    let mut b = owned(
        &executor,
        get(format!("https://{addr}/expired")),
        Duration::from_secs(2),
    );
    assert!(poll_once(&mut a).await.is_pending());
    assert!(poll_once(&mut b).await.is_pending());
    let a = tokio::spawn(a);
    tokio::select! {
        biased;
        b = &mut b => panic!("{version:?}: b ended first: {:?}", failure(&b)),
        path = server.arrival() => assert_eq!(path, "/hold-first", "{version:?}"),
    }
    let b = b.await;
    assert_eq!(failure(&b), (FailureKind::Timeout, FailureStage::Connect));
    assert_eq!(b.connection, None);
    assert!(b.timing.setup.is_none());

    server.release("/hold-first");
    let a = a.await.unwrap();
    response(&a);
    let c = send(&executor, &get(format!("https://{addr}/control"))).await;
    response(&c);
    assert_eq!(c.connection, a.connection);
    assert_eq!(server.received(), ["/hold-first", "/control"]);
    assert_eq!(server.most_open(), 1);

    // Under `auto`, the connect that lost may still be on its way.
    let connects = if version == HttpVersion::Auto { 2 } else { 1 };
    tokio::time::timeout(TIMEOUT, async {
        while server.accepted() < connects {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{version:?}: every connect reached the server"));
    assert_eq!(server.accepted(), connects, "{version:?}");
}

/// Under `http2`, both hops wait on the one connect that makes the
/// connection.
#[tokio::test]
async fn two_hops_at_once_on_a_new_connection_send_one_request() {
    two_hops_at_once_send_one_request(HttpVersion::Http2).await;
}

/// Under `auto`, each hop starts a connect of its own. The first that ALPN
/// makes HTTP/2 becomes the origin's connection, and both hops take their
/// places at its gate in the order they asked.
#[tokio::test]
async fn two_hops_at_once_on_a_new_auto_connection_send_one_request() {
    two_hops_at_once_send_one_request(HttpVersion::Auto).await;
}

/// Under `auto`, two hops polled before any connection exists each start a
/// connect, and ALPN makes both HTTP/2. The first becomes the origin's
/// connection, and both hops go on it. The second closes without serving a
/// stream. The server answers only two handshakes, so a hop sent to a third
/// connection would never be answered. The test runs on one thread, so no
/// connect runs before both hops have started theirs.
#[tokio::test]
async fn auto_keeps_one_http2_connection_per_origin() {
    let ca = TestCa::generate();
    let accepted = Arc::new(AtomicUsize::new(0));
    let addr = spawn_counted_tls(
        echo,
        &[b"h2"],
        Some(2),
        ca.leaf_for_ip(LOCALHOST),
        accepted.clone(),
    )
    .await;
    let executor = Arc::new(trusting(&ca, HttpVersion::Auto));

    let mut a = owned(&executor, get(format!("https://{addr}/a")), TIMEOUT);
    let mut b = owned(&executor, get(format!("https://{addr}/b")), TIMEOUT);
    assert!(poll_once(&mut a).await.is_pending());
    assert!(poll_once(&mut b).await.is_pending());
    let (a, b) = tokio::join!(a, b);
    response(&a);
    response(&b);
    assert!(a.connection.is_some());
    assert_eq!(a.connection, b.connection);
    let setups = [&a, &b]
        .iter()
        .filter(|hop| hop.timing.setup.is_some())
        .count();
    assert_eq!(setups, 1);

    // The second connect may still be on its way to the server.
    tokio::time::timeout(TIMEOUT, async {
        while accepted.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both connects reached the server");
    assert_eq!(accepted.load(Ordering::SeqCst), 2);
}

/// Five hops queue in order on one connection whose server allows two
/// streams. Each freed stream goes to the hop that has waited longest.
#[tokio::test(flavor = "multi_thread")]
async fn the_gate_admits_in_order_and_never_past_the_limit() {
    let ca = TestCa::generate();
    let mut server = spawn_h2_streams(Some(2), Some(&ca)).await;
    let addr = server.addr;
    let executor = Arc::new(trusting(&ca, HttpVersion::Http2));

    let mut hops = Vec::new();
    for n in 1..=5 {
        let mut hop = owned(&executor, get(format!("https://{addr}/hold-{n}")), TIMEOUT);
        assert!(poll_once(&mut hop).await.is_pending());
        hops.push(hop);
    }
    let hops: Vec<_> = hops.into_iter().map(tokio::spawn).collect();

    // The first two take the two streams, in either order.
    let mut first = [server.arrival().await, server.arrival().await];
    first.sort();
    assert_eq!(first, ["/hold-1", "/hold-2"]);
    for (released, next) in [
        ("/hold-1", "/hold-3"),
        ("/hold-2", "/hold-4"),
        ("/hold-3", "/hold-5"),
    ] {
        server.release(released);
        assert_eq!(server.arrival().await, next, "after {released}");
    }
    server.release("/hold-4");
    server.release("/hold-5");
    for hop in hops {
        response(&hop.await.unwrap());
    }
    assert_eq!(server.most_open(), 2);
}

/// The server starts at one stream, and raises it to two while a hop waits
/// at the gate. The waiting hop then takes a stream while the first is still
/// open.
#[tokio::test(flavor = "multi_thread")]
async fn a_raised_limit_admits_a_queued_hop() {
    let mut server = spawn_raw_h2(RawScript::RaiseToTwo).await;
    let url = format!("http://{}/", server.addr);
    let executor = Arc::new(executor(HttpVersion::Http2));

    let a = spawned(&executor, get(url.clone()));
    assert_eq!(server.stream_opened().await, 1);
    let mut b = owned(&executor, get(url), TIMEOUT);
    assert!(poll_once(&mut b).await.is_pending());
    server.raise();
    let b = tokio::spawn(b);
    // Stream 1 is still held: the server answers only once it has two.
    assert_eq!(server.stream_opened().await, 3);

    let (a, b) = (a.await.unwrap(), b.await.unwrap());
    assert_eq!(response(&a).status, 200);
    assert_eq!(response(&b).status, 200);
    assert_eq!(a.connection, b.connection);
}

/// Waits until `timeout` has passed since `polled`, the end of a hop's
/// first poll, and 10 ms more, past the timer's 1 ms tick, so the hop's
/// deadline, at most `timeout` after that poll, has passed and its timer is
/// due. It waits for a condition, and times nothing.
async fn past_deadline(polled: Instant, timeout: Duration) {
    let passed = polled + timeout + Duration::from_millis(10);
    while Instant::now() < passed {
        tokio::task::yield_now().await;
    }
}

/// Codex's scenario for a new connection. The server's first `SETTINGS`
/// allow zero streams, which RFC 9113 §6.5.2 allows. A hop on the new
/// connection waits at its gate and runs out of time in `connect`, naming no
/// connection. Once the server raises its limit to one, a control hop takes
/// the stream, as the connection's first request, and its request is the
/// only one that ever reaches the server.
///
/// The hop is driven by hand, so it can run out of time only once the
/// client has acknowledged the zero limit, and the raise comes after that.
/// So the server's first `SETTINGS` are always the zero ones, even when the
/// server is slow to send them.
#[tokio::test(flavor = "multi_thread")]
async fn a_hop_that_runs_out_of_time_before_a_zero_limit_rises_never_sends() {
    let mut server = spawn_raw_h2(RawScript::ZeroThenOne).await;
    let url = format!("http://{}/", server.addr);
    let executor = Arc::new(executor(HttpVersion::Http2));

    let timeout = Duration::from_millis(300);
    let mut expired = owned(&executor, get(url.clone()), timeout);
    assert!(poll_once(&mut expired).await.is_pending());
    let polled = Instant::now();
    tokio::time::timeout(TIMEOUT, server.zero_acked())
        .await
        .expect("the client acknowledged the server's zero limit");
    assert_eq!(server.advertised(), [0], "the server's first SETTINGS");
    past_deadline(polled, timeout).await;
    let expired = expired.await;
    assert_eq!(
        failure(&expired),
        (FailureKind::Timeout, FailureStage::Connect)
    );
    assert_eq!(expired.connection, None);
    assert!(expired.timing.setup.is_none());

    server.raise();
    let control = send(&executor, &get(url)).await;
    assert_eq!(response(&control).status, 200);
    assert!(
        control.timing.setup.is_some(),
        "the connection's first request"
    );
    // h2 opens streams in the order it takes requests, so a request handed
    // over before the control hop's would have arrived on an earlier stream.
    assert_eq!(server.opened_now(), [1], "only the control hop's request");
    assert_eq!(server.accepted(), 1);
    assert_eq!(server.advertised(), [0, 1]);
}

/// A server that holds back its first `SETTINGS`. Two hops on the new
/// connection wait at its gate, in `connect`, and the second runs out of
/// time there, naming no connection. No request reaches the server before
/// its `SETTINGS`. Once they arrive, the first hop takes the stream and
/// succeeds, as the connection's first request.
///
/// The second hop is driven by hand, so it can run out of time only once
/// the server has read the client's `SETTINGS`: the connection is up, and
/// the first hop, which runs on a task of its own, could have sent its
/// request by then had the gate let it.
#[tokio::test(flavor = "multi_thread")]
async fn hops_wait_in_connect_for_the_servers_first_settings() {
    let mut server = spawn_raw_h2(RawScript::LateSettings).await;
    let url = format!("http://{}/", server.addr);
    let executor = Arc::new(executor(HttpVersion::Http2));

    let mut first = owned(&executor, get(url.clone()), TIMEOUT);
    assert!(poll_once(&mut first).await.is_pending());
    let first = tokio::spawn(first);
    let timeout = Duration::from_millis(300);
    let mut second = owned(&executor, get(url), timeout);
    assert!(poll_once(&mut second).await.is_pending());
    let polled = Instant::now();
    tokio::time::timeout(TIMEOUT, server.client_settings())
        .await
        .expect("the server read the client's SETTINGS");
    past_deadline(polled, timeout).await;
    let second = second.await;
    assert_eq!(
        failure(&second),
        (FailureKind::Timeout, FailureStage::Connect)
    );
    assert_eq!(second.connection, None);
    assert!(
        server.opened_now().is_empty(),
        "a request went out before the server's SETTINGS"
    );
    assert!(
        server.advertised().is_empty(),
        "the server held its SETTINGS"
    );

    server.raise();
    let first = first.await.unwrap();
    assert_eq!(response(&first).status, 200);
    assert!(
        first.timing.setup.is_some(),
        "the connection's first request"
    );
    assert_eq!(server.opened_now(), [1]);
    assert_eq!(server.accepted(), 1);
    assert_eq!(server.advertised(), [1]);
}

/// A server whose `SETTINGS` set no limit lets five hops have their streams
/// open together.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_with_no_limit_takes_five_streams_at_once() {
    let ca = TestCa::generate();
    let mut server = spawn_h2_streams(None, Some(&ca)).await;
    let addr = server.addr;
    let executor = Arc::new(trusting(&ca, HttpVersion::Http2));

    let paths: Vec<String> = (1..=5).map(|n| format!("/hold-{n}")).collect();
    let hops: Vec<_> = paths
        .iter()
        .map(|path| spawned(&executor, get(format!("https://{addr}{path}"))))
        .collect();
    let mut arrived = Vec::new();
    for _ in &paths {
        arrived.push(server.arrival().await);
    }
    arrived.sort();
    assert_eq!(arrived, paths);
    assert_eq!(server.most_open(), 5);

    for path in &paths {
        server.release(path);
    }
    for hop in hops {
        response(&hop.await.unwrap());
    }
}

/// Codex's scenario for setup times. Twelve hops, each with a path of its
/// own, wait on one new connection, and take their streams together once
/// the server's `SETTINGS`, with no limit, arrive. The server sends them
/// only once all twelve have been polled and spawned, so none can take a
/// stream in its first poll. On the multi-thread runtime, their requests
/// reach h2 from different threads. Exactly one hop takes the connection's
/// setup: the one whose request came on stream 1, the connection's first.
/// The race is rare, so the test runs the scenario on ten new connections.
#[tokio::test(flavor = "multi_thread")]
async fn the_hop_on_the_first_stream_takes_the_setup() {
    for round in 1..=10 {
        let server = spawn_h2_ids().await;
        let addr = server.addr;
        let executor = Arc::new(executor(HttpVersion::Http2));

        let paths: Vec<String> = (1..=12).map(|n| format!("/hop-{n}")).collect();
        let mut hops = Vec::new();
        for path in &paths {
            let mut hop = owned(&executor, get(format!("http://{addr}{path}")), TIMEOUT);
            assert!(poll_once(&mut hop).await.is_pending());
            hops.push(hop);
        }
        let hops: Vec<_> = hops.into_iter().map(tokio::spawn).collect();
        server.open();
        let mut connections = Vec::new();
        let mut with_setup = Vec::new();
        for (path, hop) in paths.iter().zip(hops) {
            let hop = hop.await.unwrap();
            response(&hop);
            connections.push(hop.connection);
            if hop.timing.setup.is_some() {
                with_setup.push(path.clone());
            }
        }
        connections.dedup();
        assert_eq!(connections.len(), 1, "round {round}: one connection");
        let first = server.path_on(1).expect("a request came on stream 1");
        assert_eq!(with_setup, [first], "round {round}");
    }
}

/// Polls a hop to `/hold-first` and one to `path` once each, before any
/// connection exists, so both wait on the connect that makes it. Gives both
/// spawned, once the first one's request has arrived and the second waits at
/// the gate. Its callers run on one thread, so the connect can't run, and
/// end, between the two polls.
async fn two_on_one_connect(
    server: &mut StreamServer,
    executor: &Arc<Executor>,
    path: &str,
) -> (JoinHandle<HttpHop>, JoinHandle<HttpHop>) {
    assert_eq!(
        tokio::runtime::Handle::current().runtime_flavor(),
        tokio::runtime::RuntimeFlavor::CurrentThread,
        "two_on_one_connect needs a one-thread runtime"
    );
    let addr = server.addr;
    let mut a = owned(executor, get(format!("https://{addr}/hold-first")), TIMEOUT);
    let mut b = owned(executor, get(format!("https://{addr}{path}")), TIMEOUT);
    assert!(poll_once(&mut a).await.is_pending());
    assert!(poll_once(&mut b).await.is_pending());
    let (a, b) = (tokio::spawn(a), tokio::spawn(b));
    assert_eq!(server.arrival().await, "/hold-first");
    (a, b)
}

/// A `GOAWAY` drains the connection, and the hop waiting at its gate moves
/// to a new one, though it waited on the connect that made the draining
/// connection. The draining connection still serves its open stream.
#[tokio::test]
async fn a_goaway_moves_even_hops_whose_connect_made_the_connection() {
    let ca = TestCa::generate();
    let mut server = spawn_h2_streams(Some(1), Some(&ca)).await;
    let executor = Arc::new(trusting(&ca, HttpVersion::Http2));
    let (a, b) = two_on_one_connect(&mut server, &executor, "/").await;

    server.goaway();
    let b = b.await.unwrap();
    response(&b);
    assert!(b.timing.setup.is_some(), "a new connection");
    assert_eq!(server.accepted(), 2);

    server.release("/hold-first");
    let a = a.await.unwrap();
    response(&a);
    assert_ne!(a.connection, b.connection);
}

/// A connection that dies, with no `GOAWAY`, before it took the waiting
/// hop's request fails that hop in `connect` when the connection was fresh
/// for it, so a server that always breaks can't make it reconnect.
#[tokio::test]
async fn a_fresh_connection_that_dies_fails_its_queued_hop_in_connect() {
    let ca = TestCa::generate();
    let mut server = spawn_h2_streams(Some(1), Some(&ca)).await;
    let executor = Arc::new(trusting(&ca, HttpVersion::Http2));
    let (a, b) = two_on_one_connect(&mut server, &executor, "/").await;

    server.cut();
    let b = b.await.unwrap();
    assert_eq!(
        failure(&b),
        (FailureKind::ConnectionClosed, FailureStage::Connect)
    );
    assert_eq!(b.connection, None);
    assert!(b.timing.setup.is_none());
    assert!(a.await.unwrap().outcome.is_err());
    assert_eq!(server.accepted(), 1);
}

/// A reused connection that dies before it took the waiting hop's request
/// moves that hop to a new connection.
#[tokio::test(flavor = "multi_thread")]
async fn a_reused_connection_that_dies_moves_its_queued_hop() {
    let ca = TestCa::generate();
    let mut server = spawn_h2_streams(Some(1), Some(&ca)).await;
    let addr = server.addr;
    let executor = Arc::new(trusting(&ca, HttpVersion::Http2));
    let warm = send(&executor, &get(format!("https://{addr}/"))).await;
    response(&warm);
    assert_eq!(server.arrival().await, "/");

    let a = spawned(&executor, get(format!("https://{addr}/hold-first")));
    assert_eq!(server.arrival().await, "/hold-first");
    let mut b = owned(&executor, get(format!("https://{addr}/")), TIMEOUT);
    assert!(poll_once(&mut b).await.is_pending());
    server.cut();

    let b = b.await;
    response(&b);
    assert!(b.timing.setup.is_some(), "a new connection");
    assert_ne!(b.connection, warm.connection);
    assert_eq!(server.accepted(), 2);
    assert!(a.await.unwrap().outcome.is_err());
}

/// A server that answers every new connection with `GOAWAY` fails the hop
/// once, before its deadline, with no reconnect storm. The hop is in
/// `connect` if the `GOAWAY` came before it handed over its request, and in
/// `headers` if h2 failed the stream it had just taken.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_refuses_every_connection_fails_the_hop_once() {
    let server = spawn_raw_h2(RawScript::GoAwayAtOnce).await;
    let timeout = Duration::from_secs(2);
    let hop = send_within(
        &executor(HttpVersion::Http2),
        &get(format!("http://{}/", server.addr)),
        timeout,
    )
    .await;
    let (kind, stage) = failure(&hop);
    assert_eq!(kind, FailureKind::ConnectionClosed);
    assert!(
        matches!(stage, FailureStage::Connect | FailureStage::Headers),
        "{stage:?}"
    );
    assert!(hop.timing.total < timeout, "{:?}", hop.timing.total);
    assert_eq!(server.accepted(), 1);
}

/// Codex's case. Two hops at once, over TLS, to a server that refuses every
/// HTTP/2 connection (see [`spawn_refusing_h2`]), so no request ever
/// reaches it. The server starts no TLS handshake until both hops wait and
/// their first connections have arrived. Each hop fails once, as
/// `connection_closed` in `connect`, before its deadline.
/// - Under `http2`, both wait on one connect, which is fresh for both, so
///   the server accepts one connection.
/// - Under `auto`, each hop starts a connect. The server serves the first
///   connection it accepted, and the pool stores it, and both hops wait at
///   its gate. It is fresh for the hop whose connect made it, which fails
///   when the `GOAWAY` comes, and the other hop moves and starts a second
///   connect. Only once the server accepts that does it serve the other
///   hop's first connection, so that connection ends while the hop waits
///   again. It is fresh for the hop, which fails. The server accepts three
///   connections, the last of which it holds.
///
/// The test runs on one thread. A connect stores its connection, and gives
/// the waiting hops their places at its gate, in the poll that ends its
/// handshake, before h2's task for the connection first runs and can read
/// the server's `GOAWAY`.
#[tokio::test]
async fn two_hops_to_a_server_that_refuses_every_connection_fail_once_each() {
    for version in [HttpVersion::Http2, HttpVersion::Auto] {
        let ca = TestCa::generate();
        let server = spawn_refusing_h2(&ca).await;
        let executor = Arc::new(trusting(&ca, version));
        let url = format!("https://{}/", server.addr);
        let timeout = Duration::from_secs(2);
        let mut a = owned(&executor, get(url.clone()), timeout);
        let mut b = owned(&executor, get(url), timeout);
        assert!(poll_once(&mut a).await.is_pending(), "{version:?}");
        assert!(poll_once(&mut b).await.is_pending(), "{version:?}");
        let first = if version == HttpVersion::Auto { 2 } else { 1 };
        tokio::time::timeout(TIMEOUT, server.arrived(first))
            .await
            .unwrap_or_else(|_| panic!("{version:?}: the first connections arrived"));
        server.open();
        let (a, b) = (tokio::spawn(a), tokio::spawn(b));
        for hop in [a.await.unwrap(), b.await.unwrap()] {
            assert_eq!(
                failure(&hop),
                (FailureKind::ConnectionClosed, FailureStage::Connect),
                "{version:?}"
            );
            assert!(
                hop.timing.total < timeout,
                "{version:?}: {:?}",
                hop.timing.total
            );
        }
        let accepted = if version == HttpVersion::Auto { 3 } else { 1 };
        assert_eq!(server.accepted(), accepted, "{version:?}");
    }
}

/// A multi-thread runtime of the test's own.
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Codex's case. On a first runtime, a hop waits at the gate of a new
/// connection whose server allows no stream, until it runs out of time in
/// `connect`. That runtime then shuts down, which drops the connection's
/// task without polling it again. The task retires the connection as it
/// drops, so a hop on a second runtime doesn't wait at the dead
/// connection's gate: it connects anew, and the server's second connection
/// allows a stream.
///
/// The first hop is driven by hand, so it can run out of time only once the
/// client has acknowledged the zero limit. The connection's task sent that
/// ACK, and the connect stored the connection in the poll that started the
/// task, so the runtime's shutdown drops the connection's task, not the
/// connect's.
#[test]
fn an_http2_connection_whose_task_dropped_with_its_runtime_is_retired() {
    // The server runs on a runtime that outlives both.
    let servers = runtime();
    let server = servers.block_on(spawn_raw_h2(RawScript::ZeroOnFirst));
    let url = format!("http://{}/", server.addr);
    let executor = Arc::new(executor(HttpVersion::Http2));

    let first = runtime();
    let waited = first.block_on(async {
        let timeout = Duration::from_millis(300);
        let mut hop = owned(&executor, get(url.clone()), timeout);
        assert!(poll_once(&mut hop).await.is_pending());
        let polled = Instant::now();
        tokio::time::timeout(TIMEOUT, server.zero_acked())
            .await
            .expect("the client acknowledged the server's zero limit");
        past_deadline(polled, timeout).await;
        hop.await
    });
    assert_eq!(
        failure(&waited),
        (FailureKind::Timeout, FailureStage::Connect)
    );
    assert_eq!(server.advertised(), [0], "the first connection's SETTINGS");
    drop(first);

    let hop = runtime().block_on(send(&executor, &get(url)));
    assert_eq!(response(&hop).status, 200);
    assert!(hop.timing.setup.is_some(), "a new connection");
    assert_eq!(server.accepted(), 2);
    assert_eq!(server.advertised(), [0, 1]);
}

/// A hop dropped in the middle of its upload resets its stream, which stops
/// the upload, and its stream frees for the next hop on the connection.
#[tokio::test(flavor = "multi_thread")]
async fn dropping_an_http2_upload_stops_it() {
    let ca = TestCa::generate();
    let mut server = spawn_h2_streams(Some(1), Some(&ca)).await;
    let addr = server.addr;
    let executor = trusting(&ca, HttpVersion::Http2);

    let request = upload(format!("https://{addr}/hold-upload"));
    let mut hop = Box::pin(send(&executor, &request));
    tokio::select! {
        biased;
        _ = &mut hop => panic!("the upload ended before the server stopped reading"),
        () = server.upload_stopped() => {}
    }
    drop(hop);
    tokio::time::timeout(TIMEOUT, server.upload_reset())
        .await
        .expect("the server saw the stream reset");

    // The dropped hop took the connection's setup.
    let next = send(&executor, &get(format!("https://{addr}/"))).await;
    response(&next);
    assert!(next.timing.setup.is_none());
    assert_eq!(server.accepted(), 1);
}

/// A server that answers before it reads the upload ends the hop with its
/// answer. The upload stops there, and its stream frees for the next hop on
/// the connection.
#[tokio::test(flavor = "multi_thread")]
async fn an_early_http2_answer_ends_the_upload() {
    let ca = TestCa::generate();
    let server = spawn_h2_streams(Some(1), Some(&ca)).await;
    let addr = server.addr;
    let executor = trusting(&ca, HttpVersion::Http2);

    let early = send(&executor, &upload(format!("https://{addr}/early"))).await;
    let got = response(&early);
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b"early");
    assert!(early.sizes.sent < 32 * MIB, "{}", early.sizes.sent);

    let next = send(&executor, &get(format!("https://{addr}/"))).await;
    response(&next);
    assert_eq!(next.connection, early.connection);
    assert!(next.timing.setup.is_none());
}
