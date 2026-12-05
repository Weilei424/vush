//! What a server receives from the executor on each HTTP version: the
//! version, the URI, and every header in arrival order.
//!
//! These tests were recorded from the executor before its own connection
//! pool replaced hyper-util's client, so they prove the wire didn't change,
//! but for one change made on purpose since. Under HTTP/2, the request that
//! sets `Host: example.test` now sends it as its `:authority`, which the
//! server shows in the URI, and sends no `host` header: the old client sent
//! the URL's authority with a `host` that differed from it, which RFC 9113
//! §8.3.1 forbids. HTTP/1.1 is unchanged.

use vush_core::plan::HttpVersion;
use vush_core::protocol::http::{HttpBody, HttpRequest};
use vush_http::Executor;

use crate::common::{
    LOCALHOST, TestCa, Wire, executor, get, json_a_1, method, send, spawn_auto, spawn_h1,
    spawn_h2_header_blocks, spawn_tls, trusting, wire,
};

/// The default `User-Agent` header, as the server records it.
const USER_AGENT: &str = concat!("user-agent: vush/", env!("CARGO_PKG_VERSION"));

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn post(url: String, body: Option<HttpBody>) -> HttpRequest {
    HttpRequest {
        method: method("POST"),
        body,
        ..get(url)
    }
}

/// Sends the four requests and gives what the server received for each.
async fn four(executor: &Executor, base: &str) -> Vec<Wire> {
    let mut seen = Vec::new();

    let hop = send(executor, &get(format!("{base}/p?q=1"))).await;
    seen.push(Wire::of(&hop));

    let hop = send(executor, &post(format!("{base}/p"), Some(json_a_1()))).await;
    assert_eq!(hop.sizes.sent, 7);
    seen.push(Wire::of(&hop));

    let hop = send(executor, &post(format!("{base}/p"), None)).await;
    assert_eq!(hop.sizes.sent, 0);
    seen.push(Wire::of(&hop));

    let mut request = get(format!("{base}/p"));
    request.headers = vec![("Host".to_owned(), "example.test".to_owned())];
    let hop = send(executor, &request).await;
    seen.push(Wire::of(&hop));
    seen
}

#[tokio::test(flavor = "multi_thread")]
async fn http1_requests_arrive_as_today() {
    let addr = spawn_h1(wire).await;
    let seen = four(&executor(HttpVersion::Http1), &format!("http://{addr}")).await;
    let expected = vec![
        Wire {
            version: "HTTP/1.1".to_owned(),
            method: "GET".to_owned(),
            uri: "/p?q=1".to_owned(),
            headers: strings(&[USER_AGENT, "host: 127.0.0.1:PORT"]),
            body: b"".to_vec(),
        },
        Wire {
            version: "HTTP/1.1".to_owned(),
            method: "POST".to_owned(),
            uri: "/p".to_owned(),
            headers: strings(&[
                "content-type: application/json",
                USER_AGENT,
                "host: 127.0.0.1:PORT",
                "content-length: 7",
            ]),
            body: br#"{"a":1}"#.to_vec(),
        },
        Wire {
            version: "HTTP/1.1".to_owned(),
            method: "POST".to_owned(),
            uri: "/p".to_owned(),
            headers: strings(&[USER_AGENT, "host: 127.0.0.1:PORT"]),
            body: b"".to_vec(),
        },
        Wire {
            version: "HTTP/1.1".to_owned(),
            method: "GET".to_owned(),
            uri: "/p".to_owned(),
            headers: strings(&["host: example.test", USER_AGENT]),
            body: b"".to_vec(),
        },
    ];
    assert_eq!(seen, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn http2_requests_arrive_as_today() {
    let addr = spawn_auto(wire).await;
    let seen = four(&executor(HttpVersion::Http2), &format!("http://{addr}")).await;
    let expected = vec![
        Wire {
            version: "HTTP/2.0".to_owned(),
            method: "GET".to_owned(),
            uri: "http://127.0.0.1:PORT/p?q=1".to_owned(),
            headers: strings(&[USER_AGENT]),
            body: b"".to_vec(),
        },
        Wire {
            version: "HTTP/2.0".to_owned(),
            method: "POST".to_owned(),
            uri: "http://127.0.0.1:PORT/p".to_owned(),
            headers: strings(&[
                "content-type: application/json",
                USER_AGENT,
                "content-length: 7",
            ]),
            body: br#"{"a":1}"#.to_vec(),
        },
        Wire {
            version: "HTTP/2.0".to_owned(),
            method: "POST".to_owned(),
            uri: "http://127.0.0.1:PORT/p".to_owned(),
            headers: strings(&[USER_AGENT, "content-length: 0"]),
            body: b"".to_vec(),
        },
        Wire {
            version: "HTTP/2.0".to_owned(),
            method: "GET".to_owned(),
            uri: "http://example.test/p".to_owned(),
            headers: strings(&[USER_AGENT]),
            body: b"".to_vec(),
        },
    ];
    assert_eq!(seen, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_over_tls_requests_arrive_as_today() {
    let ca = TestCa::generate();
    let addr = spawn_tls(wire, &[b"h2", b"http/1.1"], None, ca.leaf_for_ip(LOCALHOST)).await;
    let seen = four(
        &trusting(&ca, HttpVersion::Auto),
        &format!("https://{addr}"),
    )
    .await;
    let expected = vec![
        Wire {
            version: "HTTP/2.0".to_owned(),
            method: "GET".to_owned(),
            uri: "https://127.0.0.1:PORT/p?q=1".to_owned(),
            headers: strings(&[USER_AGENT]),
            body: b"".to_vec(),
        },
        Wire {
            version: "HTTP/2.0".to_owned(),
            method: "POST".to_owned(),
            uri: "https://127.0.0.1:PORT/p".to_owned(),
            headers: strings(&[
                "content-type: application/json",
                USER_AGENT,
                "content-length: 7",
            ]),
            body: br#"{"a":1}"#.to_vec(),
        },
        Wire {
            version: "HTTP/2.0".to_owned(),
            method: "POST".to_owned(),
            uri: "https://127.0.0.1:PORT/p".to_owned(),
            headers: strings(&[USER_AGENT, "content-length: 0"]),
            body: b"".to_vec(),
        },
        Wire {
            version: "HTTP/2.0".to_owned(),
            method: "GET".to_owned(),
            uri: "https://example.test/p".to_owned(),
            headers: strings(&[USER_AGENT]),
            body: b"".to_vec(),
        },
    ];
    assert_eq!(seen, expected);
}

/// A `TRACE` can't have a body (RFC 9110 §9.3.8), and RFC 9110 §8.6 says a
/// request with no content, whose method expects none, shouldn't send a
/// `content-length`. None arrives on either version, though hyper's HTTP/2
/// rule would send `content-length: 0`.
#[tokio::test(flavor = "multi_thread")]
async fn a_trace_arrives_with_no_content_length() {
    let http1 = spawn_h1(wire).await;
    let http2 = spawn_auto(wire).await;
    for (version, addr, headers) in [
        (
            HttpVersion::Http1,
            http1,
            strings(&[USER_AGENT, "host: 127.0.0.1:PORT"]),
        ),
        (HttpVersion::Http2, http2, strings(&[USER_AGENT])),
    ] {
        let mut request = get(format!("http://{addr}/p"));
        request.method = method("TRACE");
        let seen = Wire::of(&send(&executor(version), &request).await);
        assert_eq!(seen.method, "TRACE", "{version:?}");
        assert_eq!(seen.headers, headers, "{version:?}");
        assert!(seen.body.is_empty(), "{version:?}");
    }
}

/// What the server receives for a request whose header values have spaces
/// and tabs around them, and inside one, from `executor` to `base`.
async fn padded(executor: &Executor, base: &str) -> Vec<String> {
    let mut request = get(format!("{base}/p"));
    request.headers = vec![
        ("x-padded".to_owned(), "\t sample \t".to_owned()),
        ("x-inner".to_owned(), " a \t b ".to_owned()),
    ];
    Wire::of(&send(executor, &request).await).headers
}

/// A header value's leading and trailing spaces and tabs are dropped before
/// it is sent, on every version, and inner ones stay. RFC 9110 §5.5 says
/// they aren't part of the value, and RFC 9113 §8.2.1 forbids them under
/// HTTP/2.
#[tokio::test(flavor = "multi_thread")]
async fn header_values_arrive_without_outer_spaces_and_tabs() {
    let http1 = spawn_h1(wire).await;
    let http2 = spawn_auto(wire).await;
    for (version, addr) in [(HttpVersion::Http1, http1), (HttpVersion::Http2, http2)] {
        let headers = padded(&executor(version), &format!("http://{addr}")).await;
        for line in ["x-padded: sample", "x-inner: a \t b"] {
            assert!(
                headers.iter().any(|header| header == line),
                "{version:?}: {line:?} in {headers:?}"
            );
        }
    }
}

/// Ruling R85. Under HTTP/2, a credential's value never enters a
/// connection's header compression table, which every user of a shared pool
/// writes through, so no later request can refer to it. Two sessions of one
/// executor each send one request, one after the other, over the server's
/// one connection, with the same value of 400 bytes. Had the first
/// request's value gone into the table, the second's header block would
/// refer to it in a byte or two. h2 Huffman-codes every string, and a
/// Huffman code is at least 5 bits, so a block that still holds the value
/// is at least 250 bytes long. h2 never indexes a header larger than 3/4 of
/// its 4096-byte table, so the value stays well under that, at a size it
/// would index. h2 keeps the values of `Authorization` and `Cookie` out of
/// the table by name, so only `Proxy-Authorization` rests on Vush marking
/// its value sensitive, which sends it as a never-indexed literal (RFC 7541
/// §7.1.3).
#[tokio::test(flavor = "multi_thread")]
async fn http2_credentials_stay_out_of_a_shared_connections_table() {
    let value = "0123456789".repeat(40);
    for name in ["Authorization", "Cookie", "Proxy-Authorization"] {
        let mut server = spawn_h2_header_blocks().await;
        let executor = executor(HttpVersion::Http2);
        let mut request = get(format!("http://{}/", server.addr));
        request.headers = vec![(name.to_owned(), value.clone())];
        let first = send(&executor, &request).await;
        let second = send(&executor, &request).await;
        assert!(first.connection.is_some(), "{name}");
        assert_eq!(first.connection, second.connection, "{name}");
        // Both answered, so the server has recorded both blocks, and waiting
        // for them can't hang.
        for hop in [&first, &second] {
            assert_eq!(Ok(200), hop.outcome.as_ref().map(|r| r.status), "{name}");
        }
        for nth in 0..2 {
            let block = server.next().await;
            assert!(block >= 250, "{name}: block {nth} is {block} bytes");
        }
    }
}
