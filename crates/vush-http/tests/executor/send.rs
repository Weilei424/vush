//! Requests that get a response: what arrives at the server, which version
//! is spoken, what comes back, and how connections are shared.

use std::path::Path;
use std::time::Duration;

use rustls::RootCertStore;
use vush_core::plan::{HttpVersion, JsonNumber, MAX_RESPONSE_SIZE, ResourceLimits};
use vush_core::protocol::http::{HttpBody, HttpExecutor, HttpRequest, RequestUrl, WireVersion};
use vush_core::protocol::{FailureKind, FailureStage, JsonText, JsonValue};
use vush_http::Executor;

use crate::common::{
    BULK, Echo, LOCALHOST, MIB, NO_DIR, TestCa, echo, executor, failure, get,
    h2_304_of_length_80_ended_by_its_head, h2_304_of_length_80_then_empty_data,
    h2_answer_then_no_error_reset, head_with_length, header_values, json_a_1, limited, method,
    no_content, pairs, raw_headers, redirecting, response, send, send_within, settings, sized,
    spawn_auto, spawn_gated_h1, spawn_h1, spawn_raw, spawn_tls, trusting,
};

const H2_AND_H1: &[&[u8]] = &[b"h2", b"http/1.1"];

#[tokio::test(flavor = "multi_thread")]
async fn echo_sees_the_exact_request() {
    let addr = spawn_h1(echo).await;
    let request = HttpRequest {
        method: method("GET"),
        url: RequestUrl::Joined {
            base: format!("http://{addr}/v1"),
            path: "/items".to_owned(),
        },
        query: pairs(&[("a b", "1")]),
        headers: pairs(&[("X-Test", "yes"), ("X-Rep", "1"), ("X-Rep", "2")]),
        body: None,
    };
    let hop = send(&executor(HttpVersion::Auto), &request).await;
    let got = response(&hop);
    assert_eq!(got.status, 200);
    assert_eq!(got.version, WireVersion::Http11);
    let echo = Echo::of(&hop);
    assert_eq!(echo.method, "GET");
    assert_eq!(echo.target, "/v1/items?a%20b=1");
    assert_eq!(echo.values("x-test"), ["yes"]);
    assert_eq!(echo.values("x-rep"), ["1", "2"]);
    assert_eq!(
        echo.values("user-agent"),
        [concat!("vush/", env!("CARGO_PKG_VERSION"))]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_user_agent_replaces_the_default() {
    let addr = spawn_h1(echo).await;
    let mut request = get(format!("http://{addr}/"));
    request.headers = pairs(&[("User-Agent", "custom/1")]);
    let echo = Echo::of(&send(&executor(HttpVersion::Auto), &request).await);
    assert_eq!(echo.values("user-agent"), ["custom/1"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn bodies_arrive_encoded_with_default_content_types() {
    let addr = spawn_h1(echo).await;
    let cases = [
        (json_a_1(), vec![], "{\"a\":1}", "application/json"),
        (
            HttpBody::Form(pairs(&[("a", "b c")])),
            vec![],
            "a=b+c",
            "application/x-www-form-urlencoded",
        ),
        (
            HttpBody::Text("hi".to_owned()),
            vec![],
            "hi",
            "text/plain; charset=utf-8",
        ),
        (
            HttpBody::Text("<a/>".to_owned()),
            pairs(&[("Content-Type", "application/xml")]),
            "<a/>",
            "application/xml",
        ),
    ];
    let executor = executor(HttpVersion::Auto);
    for (body, headers, wire, content_type) in cases {
        let mut request = get(format!("http://{addr}/echo"));
        request.method = method("POST");
        request.headers = headers;
        request.body = Some(body);
        let echo = Echo::of(&send(&executor, &request).await);
        assert_eq!(echo.method, "POST");
        assert_eq!(echo.body, wire.as_bytes());
        assert_eq!(echo.values("content-type"), [content_type], "{wire}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_json_body_is_sent_as_its_text() {
    let addr = spawn_h1(echo).await;
    let value = JsonValue::Object(vec![(
        "a".to_owned(),
        JsonValue::Array(vec![
            JsonValue::Number(JsonNumber::Int(1)),
            JsonValue::String("é".to_owned()),
        ]),
    )]);
    let mut request = get(format!("http://{addr}/echo"));
    request.method = method("POST");
    request.body = Some(HttpBody::Json(JsonText::from_value(&value).unwrap()));
    let echo = Echo::of(&send(&executor(HttpVersion::Auto), &request).await);
    assert_eq!(echo.body, r#"{"a":[1,"é"]}"#.as_bytes());
    assert_eq!(echo.values("content-type"), ["application/json"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn custom_methods_are_sent_as_written() {
    let addr = spawn_h1(echo).await;
    let mut request = get(format!("http://{addr}/cache"));
    request.method = method("PURGE");
    let echo = Echo::of(&send(&executor(HttpVersion::Auto), &request).await);
    assert_eq!(echo.method, "PURGE");
}

#[tokio::test(flavor = "multi_thread")]
async fn http_versions_follow_the_mode() {
    let plain = spawn_auto(echo).await;
    let hop = send(
        &executor(HttpVersion::Http2),
        &get(format!("http://{plain}/")),
    )
    .await;
    assert_eq!(response(&hop).version, WireVersion::Http2);

    let ca = TestCa::generate();
    let tls = spawn_tls(echo, H2_AND_H1, None, ca.leaf_for_ip(LOCALHOST)).await;
    let url = format!("https://{tls}/");
    for (version, wire) in [
        (HttpVersion::Auto, WireVersion::Http2),
        (HttpVersion::Http1, WireVersion::Http11),
    ] {
        let hop = send(&trusting(&ca, version), &get(url.clone())).await;
        assert_eq!(response(&hop).version, wire, "{version:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn http2_without_server_agreement_fails_as_tls() {
    let ca = TestCa::generate();
    let offers: [&[&[u8]]; 2] = [&[b"http/1.1"], &[]];
    for offer in offers {
        let addr = spawn_tls(echo, offer, None, ca.leaf_for_ip(LOCALHOST)).await;
        let hop = send(
            &trusting(&ca, HttpVersion::Http2),
            &get(format!("https://{addr}/")),
        )
        .await;
        assert_eq!(
            failure(&hop),
            (FailureKind::Tls, FailureStage::Connect),
            "{offer:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tls_trust_is_checked() {
    let ca = TestCa::generate();
    let trusted = spawn_tls(echo, H2_AND_H1, None, ca.leaf_for_ip(LOCALHOST)).await;
    let hop = send(
        &trusting(&ca, HttpVersion::Auto),
        &get(format!("https://{trusted}/")),
    )
    .await;
    assert_eq!(response(&hop).status, 200);

    let other = TestCa::generate();
    let hop = send(
        &trusting(&other, HttpVersion::Auto),
        &get(format!("https://{trusted}/")),
    )
    .await;
    assert_eq!(failure(&hop), (FailureKind::Tls, FailureStage::Connect));

    let wrong_name = spawn_tls(echo, H2_AND_H1, None, ca.leaf_for_name("other.test")).await;
    let hop = send(
        &trusting(&ca, HttpVersion::Auto),
        &get(format!("https://{wrong_name}/")),
    )
    .await;
    assert_eq!(failure(&hop), (FailureKind::Tls, FailureStage::Connect));
}

#[tokio::test(flavor = "multi_thread")]
async fn bodies_over_the_limit_are_cut() {
    let addr = spawn_h1(sized).await;
    let settings = settings(HttpVersion::Auto, MIB);
    let executor = Executor::with_roots(
        &settings,
        &ResourceLimits::default(),
        Path::new(NO_DIR),
        RootCertStore::empty(),
    )
    .unwrap();
    for (path, truncated) in [
        ("/fixed/2097152", true),
        ("/chunked/2097152", true),
        ("/fixed/1048576", false),
        ("/chunked/1048576", false),
    ] {
        let hop = send_within(&executor, &get(format!("http://{addr}{path}")), BULK).await;
        let got = response(&hop);
        assert_eq!(got.status, 200, "{path}");
        assert_eq!(got.truncated, truncated, "{path}");
        let size = path.rsplit('/').next().unwrap().as_bytes();
        assert_eq!(header_values(got, "x-size"), [size], "{path}");
        assert_eq!(got.body.len() as u64, MIB, "{path}");
        let full: u64 = std::str::from_utf8(size).unwrap().parse().unwrap();
        assert_eq!(hop.sizes.received, full, "{path}");
    }
}

/// A lone executor's settings never went through `WorkloadPlan::new`, so it
/// lowers a body limit over the cap itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_lone_executor_keeps_at_most_64_mib() {
    let addr = spawn_h1(sized).await;
    let over = MAX_RESPONSE_SIZE.0 + 1;
    let executor = limited(HttpVersion::Auto, over);
    let request = get(format!("http://{addr}/chunked/{over}"));
    let hop = send_within(&executor, &request, Duration::from_secs(120)).await;
    let got = response(&hop);
    assert_eq!(got.body.len() as u64, MAX_RESPONSE_SIZE.0);
    assert!(got.truncated);
    assert_eq!(hop.sizes.received, over);
}

async fn cut_bodies_share_a_connection(base: &str, executor: &Executor) {
    let mut seen = Vec::new();
    for path in ["/fixed/2097152", "/fixed/2097152", "/chunked/2097152"] {
        let hop = send_within(executor, &get(format!("{base}{path}")), BULK).await;
        assert!(response(&hop).truncated, "{path}");
        assert_eq!(hop.sizes.received, 2_097_152, "{path}");
        seen.push(hop.connection.expect("a connection"));
    }
    assert!(seen.iter().all(|id| *id == seen[0]), "{seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_body_keeps_its_connection_on_http1() {
    let ca = TestCa::generate();
    let addr = spawn_gated_h1(sized, &ca, 1).await;
    cut_bodies_share_a_connection(
        &format!("https://{addr}"),
        &trusting(&ca, HttpVersion::Http1),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_body_keeps_its_connection_on_http2() {
    // An early drop resets only the stream on HTTP/2, so the shared
    // connection assertion would hold regardless. Only the `received`
    // assertion catches a regression.
    let addr = spawn_auto(sized).await;
    cut_bodies_share_a_connection(&format!("http://{addr}"), &limited(HttpVersion::Http2, MIB))
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn head_and_204_responses_have_empty_bodies() {
    let executor = executor(HttpVersion::Auto);

    let addr = spawn_raw(head_with_length).await;
    let mut request = get(format!("http://{addr}/"));
    request.method = method("HEAD");
    let hop = send(&executor, &request).await;
    let got = response(&hop);
    assert_eq!(got.status, 200);
    assert_eq!(header_values(got, "content-length"), [b"100"]);
    assert!(got.body.is_empty());
    assert!(!got.truncated);

    let addr = spawn_raw(no_content).await;
    let hop = send(&executor, &get(format!("http://{addr}/"))).await;
    let got = response(&hop);
    assert_eq!(got.status, 204);
    assert!(got.body.is_empty());
    assert!(!got.truncated);
}

/// Codex's case, and a known limit of h2. RFC 9113 §8.1.1 lets a `304` over
/// HTTP/2 declare a `content-length` above 0, the length a `200` would have
/// had, and send no content. With `END_STREAM` on its head, h2 lets that
/// length go, and the `304` is the hop's response. With `END_STREAM` on an
/// empty `DATA` frame, h2 resets the stream itself for the length left
/// unread, as it does for a payload that breaks the length, and nothing it
/// gives tells the two apart. So for a `GET`, that `304` fails as `protocol`
/// in `body`, after its head: the known limit. h2 ignores the length of a
/// response to `HEAD`, so for a `HEAD` the same `304` is the hop's response.
#[tokio::test(flavor = "multi_thread")]
async fn known_limit_an_http2_304_with_a_length_must_end_on_its_head_but_for_head() {
    let addr = spawn_raw(h2_304_of_length_80_ended_by_its_head).await;
    let hop = send(
        &executor(HttpVersion::Http2),
        &get(format!("http://{addr}/")),
    )
    .await;
    let got = response(&hop);
    assert_eq!(got.status, 304);
    assert_eq!(header_values(got, "content-length"), [b"80"]);
    assert!(got.body.is_empty());
    assert!(!got.truncated);
    assert_eq!(hop.sizes.received, 0);

    let addr = spawn_raw(h2_304_of_length_80_then_empty_data).await;
    let hop = send(
        &executor(HttpVersion::Http2),
        &get(format!("http://{addr}/")),
    )
    .await;
    assert_eq!(failure(&hop), (FailureKind::Protocol, FailureStage::Body));
    assert!(hop.timing.to_headers.is_some());

    let mut request = get(format!("http://{addr}/"));
    request.method = method("HEAD");
    let hop = send(&executor(HttpVersion::Http2), &request).await;
    let got = response(&hop);
    assert_eq!(got.status, 304);
    assert_eq!(header_values(got, "content-length"), [b"80"]);
    assert!(got.body.is_empty());
    assert!(!got.truncated);
    assert_eq!(hop.sizes.received, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn response_headers_keep_repeats_and_raw_bytes() {
    let addr = spawn_raw(raw_headers).await;
    let hop = send(
        &executor(HttpVersion::Auto),
        &get(format!("http://{addr}/")),
    )
    .await;
    let got = response(&hop);
    assert_eq!(
        header_values(got, "set-cookie"),
        [b"a=1".as_slice(), b"b=2".as_slice()]
    );
    assert_eq!(header_values(got, "x-raw"), [b"\xff\xfe".as_slice()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_are_reused_without_a_race() {
    let ca = TestCa::generate();

    // Only the first connection gets a handshake, so the second hop can only
    // succeed on the pooled one.
    let h1 = spawn_tls(echo, &[b"http/1.1"], Some(1), ca.leaf_for_ip(LOCALHOST)).await;
    let executor = trusting(&ca, HttpVersion::Http1);
    let url = format!("https://{h1}/");
    let first = send(&executor, &get(url.clone())).await;
    let second = send(&executor, &get(url)).await;
    assert_eq!(response(&first).version, WireVersion::Http11);
    assert_eq!(response(&second).status, 200);
    assert!(first.connection.is_some());
    assert_eq!(first.connection, second.connection);
    let setup = first
        .timing
        .setup
        .expect("a new connection reports its setup");
    assert!(setup.tls.is_some());
    assert_eq!(setup.dns, None);
    assert_eq!(second.timing.setup, None);

    let h2 = spawn_tls(echo, &[b"h2"], Some(1), ca.leaf_for_ip(LOCALHOST)).await;
    let executor = trusting(&ca, HttpVersion::Auto);
    let url = format!("https://{h2}/");
    let first = send(&executor, &get(url.clone())).await;
    let second = send(&executor, &get(url)).await;
    assert_eq!(response(&first).version, WireVersion::Http2);
    assert_eq!(response(&second).version, WireVersion::Http2);
    assert!(first.connection.is_some());
    assert_eq!(first.connection, second.connection);
    assert!(first.timing.setup.is_some());
    assert_eq!(second.timing.setup, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn ids_never_collide_across_executors() {
    let addr = spawn_h1(echo).await;
    let url = format!("http://{addr}/");
    let a = send(&executor(HttpVersion::Auto), &get(url.clone())).await;
    let b = send(&executor(HttpVersion::Auto), &get(url)).await;
    assert!(a.connection.is_some());
    assert!(b.connection.is_some());
    assert_ne!(a.connection, b.connection);
}

#[tokio::test(flavor = "multi_thread")]
async fn sent_sizes_count_the_encoded_body() {
    let addr = spawn_h1(echo).await;
    let executor = executor(HttpVersion::Auto);
    let mut post = get(format!("http://{addr}/"));
    post.method = method("POST");
    post.body = Some(json_a_1());
    let hop = send(&executor, &post).await;
    assert_eq!(Echo::of(&hop).body, b"{\"a\":1}");
    assert_eq!(hop.sizes.sent, 7);

    let hop = send(&executor, &get(format!("http://{addr}/"))).await;
    assert_eq!(response(&hop).status, 200);
    assert_eq!(hop.sizes.sent, 0);
}

/// RFC 9113 §8.1: a server may answer before it has read the whole request,
/// ending its response with `END_STREAM` and then resetting the stream with
/// `NO_ERROR`. The upload, larger than the 65,535-byte initial window and
/// never given more, is still waiting on flow control then. The hop is the
/// whole `200`, not a failure, and its upload stops at the reset.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_answer_before_the_upload_ends_is_complete() {
    const BODY: usize = 100_000;
    let addr = spawn_raw(h2_answer_then_no_error_reset).await;
    let mut post = get(format!("http://{addr}/"));
    post.method = method("POST");
    post.body = Some(HttpBody::Text("x".repeat(BODY)));
    let hop = send(&executor(HttpVersion::Http2), &post).await;
    let got = response(&hop);
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b"hello");
    assert!(!got.truncated);
    assert_eq!(hop.sizes.received, 5);
    assert!(
        hop.sizes.sent <= 65_535,
        "only the initial window went out: {}",
        hop.sizes.sent
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_executor_follows_with_the_redirect_rules() {
    let addr = spawn_h1(redirecting(&[("/old", 302, "/new?x=1")])).await;
    let executor = executor(HttpVersion::Auto);
    let mut post = get(format!("http://{addr}/old"));
    post.method = method("POST");
    post.body = Some(json_a_1());
    let hop = send(&executor, &post).await;
    let got = response(&hop);
    assert_eq!(got.status, 302);

    let next = executor
        .follow(&post, got)
        .unwrap()
        .expect("a 302 with a Location is followed");
    assert_eq!(
        next.url,
        RequestUrl::Absolute(format!("http://{addr}/new?x=1"))
    );
    let echo = Echo::of(&send(&executor, &next).await);
    assert_eq!(echo.method, "GET");
    assert_eq!(echo.target, "/new?x=1");
    assert!(echo.body.is_empty());
    assert!(echo.values("content-type").is_empty());

    let ok = response(&send(&executor, &get(format!("http://{addr}/plain"))).await).clone();
    assert_eq!(executor.follow(&next, &ok), Ok(None));
}
