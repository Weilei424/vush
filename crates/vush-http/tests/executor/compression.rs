//! Bodies under `http.decompress`: what is asked for, what is decoded, and
//! what is kept raw.

use std::future::{Future, Ready, pending, ready};
use std::io::{self, Write as _};
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use http::Request;
use http::header::ACCEPT_ENCODING;
use hyper::body::Incoming;
use rustls::RootCertStore;
use tokio::net::TcpStream;
use vush_core::plan::{HttpSettings, HttpVersion, ResourceLimits};
use vush_core::protocol::http::WireVersion;
use vush_core::protocol::{Failure, FailureKind, FailureStage};
use vush_http::Executor;

use crate::common::{
    BoxFuture, MIB, NO_DIR, NOT_GZIP, Reply, TestCa, failure, get, h2_204_gzip_of_16_bytes,
    h2_304_gzip_of_16_bytes, header_values, method, pairs, reply, response, send, send_within,
    settings, spawn_auto, spawn_gated_h1, spawn_raw, write_all,
};

const HELLO: &[u8] = b"hello world";

/// `hello world` as br: an uncompressed meta-block holding the text, then an
/// empty last meta-block (RFC 7932 §9.2).
const HELLO_BR: [u8; 15] = [
    0xa0, 0x00, 0x10, 0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x20, 0x77, 0x6f, 0x72, 0x6c, 0x64, 0x03,
];

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

/// A lone executor with a 1 MiB body limit and `decompress` as given. It
/// trusts `roots`; plaintext callers pass an empty store.
fn decoding(version: HttpVersion, decompress: bool, roots: RootCertStore) -> Executor {
    let settings = HttpSettings {
        decompress,
        ..settings(version, MIB)
    };
    Executor::with_roots(
        &settings,
        &ResourceLimits::default(),
        Path::new(NO_DIR),
        roots,
    )
    .unwrap()
}

/// The handler of every server here. It answers every request `200` with
/// `body`, labelled with the `Content-Encoding` `encoding`, and with one
/// `x-seen-accept-encoding` header for each `Accept-Encoding` value the
/// request carried.
fn serving(
    encoding: &'static str,
    body: impl Into<Bytes>,
) -> impl Fn(Request<Incoming>) -> Ready<Reply> + Send + Sync + 'static {
    let body = body.into();
    move |request: Request<Incoming>| {
        let seen: Vec<String> = request
            .headers()
            .get_all(ACCEPT_ENCODING)
            .iter()
            .map(|value| value.to_str().unwrap().to_owned())
            .collect();
        let mut headers = vec![("content-encoding", encoding)];
        headers.extend(
            seen.iter()
                .map(|value| ("x-seen-accept-encoding", value.as_str())),
        );
        ready(reply(200, &headers, body.clone()))
    }
}

/// Serves `serving(encoding, body)` as HTTP/1.1 and h2c.
async fn serve(encoding: &'static str, body: impl Into<Bytes>) -> SocketAddr {
    spawn_auto(serving(encoding, body)).await
}

#[tokio::test(flavor = "multi_thread")]
async fn gzip_and_br_bodies_are_decoded() {
    for (version, wire) in [
        (HttpVersion::Http1, WireVersion::Http11),
        (HttpVersion::Http2, WireVersion::Http2),
    ] {
        for (encoding, body) in [("gzip", gzip(HELLO)), ("br", HELLO_BR.to_vec())] {
            let addr = serve(encoding, body).await;
            let executor = decoding(version, true, RootCertStore::empty());
            let hop = send(&executor, &get(format!("http://{addr}/"))).await;
            let got = response(&hop);
            assert_eq!(got.version, wire, "{encoding}");
            assert_eq!(got.body, HELLO, "{wire:?} {encoding}");
            assert!(!got.truncated, "{wire:?} {encoding}");
            assert_eq!(
                header_values(got, "content-encoding"),
                [encoding.as_bytes()],
                "{wire:?} {encoding}"
            );
            assert_eq!(
                header_values(got, "x-seen-accept-encoding"),
                [b"gzip, br"],
                "{wire:?} {encoding}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_requests_own_accept_encoding_is_sent() {
    let addr = serve("gzip", gzip(HELLO)).await;
    let mut request = get(format!("http://{addr}/"));
    request.headers = pairs(&[("Accept-Encoding", "gzip")]);
    let hop = send(
        &decoding(HttpVersion::Http1, true, RootCertStore::empty()),
        &request,
    )
    .await;
    let got = response(&hop);
    assert_eq!(header_values(got, "x-seen-accept-encoding"), [b"gzip"]);
    assert_eq!(got.body, HELLO);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bomb_is_kept_at_the_limit() {
    let bomb = gzip(&vec![0; 16 << 20]);
    let compressed = bomb.len() as u64;
    let ca = TestCa::generate();
    let addr = spawn_gated_h1(serving("gzip", bomb), &ca, 1).await;
    let executor = decoding(HttpVersion::Http1, true, ca.roots());
    let mut seen = Vec::new();
    for _ in 0..2 {
        let hop = send(&executor, &get(format!("https://{addr}/"))).await;
        let got = response(&hop);
        assert_eq!(got.body.len() as u64, MIB);
        assert!(got.body.iter().all(|&byte| byte == 0));
        assert!(got.truncated);
        assert_eq!(hop.sizes.received, compressed);
        seen.push(hop.connection.expect("a connection"));
    }
    assert_eq!(seen[0], seen[1], "the second hop reuses the connection");
}

/// Counts the polls of the future it wraps.
struct Polled<F> {
    future: Pin<Box<F>>,
    polls: Arc<AtomicUsize>,
}

impl<F: Future> Future for Polled<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        self.polls.fetch_add(1, Ordering::Relaxed);
        self.future.as_mut().poll(cx)
    }
}

/// Decoding runs in steps that each hand back at most 64 KiB of gzip
/// output, with a yield after each, so another task on the same thread runs
/// while a body decodes. The server, the hop and a ticker share one thread.
/// The ticker counts a turn each time it runs after the hop was polled
/// again, so the two took turns. Its plain runs can't show that: it also
/// spins while the hop waits for the network, hundreds of runs even for a
/// raw body of the same size on the wire. A 16 MiB body is 256 steps, so
/// about 256 turns. Decoded in one poll per frame, it took only a handful.
#[tokio::test(flavor = "current_thread")]
async fn a_large_body_decodes_without_holding_the_thread() {
    const DECODED: usize = 16 << 20;
    let addr = serve("gzip", gzip(&vec![0; DECODED])).await;
    let settings = HttpSettings {
        decompress: true,
        ..settings(HttpVersion::Http1, DECODED as u64)
    };
    let executor = Executor::with_roots(
        &settings,
        &ResourceLimits::default(),
        Path::new(NO_DIR),
        RootCertStore::empty(),
    )
    .unwrap();
    let polls = Arc::new(AtomicUsize::new(0));
    let turns = Arc::new(AtomicUsize::new(0));
    let ticker = tokio::spawn({
        let polls = polls.clone();
        let turns = turns.clone();
        async move {
            let mut seen = polls.load(Ordering::Relaxed);
            loop {
                let now = polls.load(Ordering::Relaxed);
                if now != seen {
                    turns.fetch_add(1, Ordering::Relaxed);
                    seen = now;
                }
                tokio::task::yield_now().await;
            }
        }
    });

    let request = get(format!("http://{addr}/"));
    let hop = Polled {
        future: Box::pin(send_within(&executor, &request, Duration::from_secs(120))),
        polls,
    }
    .await;
    ticker.abort();

    let got = response(&hop);
    assert_eq!(got.body.len(), DECODED);
    assert!(got.body.iter().all(|&byte| byte == 0));
    assert!(!got.truncated);
    let turns = turns.load(Ordering::Relaxed);
    assert!(turns >= 128, "the hop and the ticker took {turns} turns");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_corrupt_body_is_a_protocol_failure() {
    let addr = serve("gzip", &b"this is not gzip at all"[..]).await;
    let hop = send(
        &decoding(HttpVersion::Http1, true, RootCertStore::empty()),
        &get(format!("http://{addr}/")),
    )
    .await;
    assert_eq!(failure(&hop), (FailureKind::Protocol, FailureStage::Body));
    let message = hop.outcome.unwrap_err().message;
    assert_eq!(message, "the compressed body is corrupt");
}

/// Codex's case. A `204` or `304` has no content, so over HTTP/2 a payload
/// on one fails the hop at once: its bytes count as received, but they are
/// never decoded. So with `decompress` on, a payload labelled `gzip` that
/// isn't gzip fails as the broken HTTP it is, not as a corrupt body, just
/// as it does with `decompress` off.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_204_or_304_payload_is_never_decoded() {
    for (name, fixture) in [
        ("204", h2_204_gzip_of_16_bytes as fn(_) -> _),
        ("304", h2_304_gzip_of_16_bytes),
    ] {
        let addr = spawn_raw(fixture).await;
        for decompress in [false, true] {
            let hop = send(
                &decoding(HttpVersion::Http2, decompress, RootCertStore::empty()),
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
                "{name}, decompress {decompress}"
            );
            assert!(hop.timing.to_headers.is_some(), "{name}, {decompress}");
            assert_eq!(
                hop.sizes.received,
                NOT_GZIP.len() as u64,
                "{name}, decompress {decompress}"
            );
        }
    }
}

/// Codex's case (ruling R84). A byte range is a range of the
/// representation's encoded bytes (RFC 9110 §14.1.2), so bytes 12 to 27 of
/// a gzip stream are no gzip stream. Served as a `206` labelled `gzip`,
/// they come back under `decompress` exactly as sent, with the response's
/// headers as received. Decoded, the slice failed as `protocol` in `body`.
async fn a_partial_body_is_never_decoded(version: HttpVersion, wire: WireVersion) {
    let stream = gzip(HELLO);
    assert!(stream.len() > 28, "the stream holds bytes 12 to 27");
    let slice = stream[12..28].to_vec();
    let range = format!("bytes 12-27/{}", stream.len());
    let addr = spawn_auto({
        let range = range.clone();
        move |_: Request<Incoming>| {
            let headers = [("content-encoding", "gzip"), ("content-range", &*range)];
            ready(reply(206, &headers, slice.clone()))
        }
    })
    .await;
    let executor = decoding(version, true, RootCertStore::empty());
    let hop = send(&executor, &get(format!("http://{addr}/"))).await;
    let got = response(&hop);
    assert_eq!(got.version, wire);
    assert_eq!(got.status, 206);
    assert_eq!(got.body, stream[12..28]);
    assert!(!got.truncated);
    assert_eq!(hop.sizes.received, 16);
    assert_eq!(header_values(got, "content-encoding"), [b"gzip"]);
    assert_eq!(header_values(got, "content-range"), [range.as_bytes()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_partial_body_is_never_decoded_over_http1() {
    a_partial_body_is_never_decoded(HttpVersion::Http1, WireVersion::Http11).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_partial_body_is_never_decoded_over_http2() {
    a_partial_body_is_never_decoded(HttpVersion::Http2, WireVersion::Http2).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn other_encodings_are_kept_raw() {
    let raw = [0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x01, 0xff, 0x7f];
    let addr = serve("zstd", raw.to_vec()).await;
    let hop = send(
        &decoding(HttpVersion::Http1, true, RootCertStore::empty()),
        &get(format!("http://{addr}/")),
    )
    .await;
    let got = response(&hop);
    assert_eq!(got.body, raw);
    assert!(!got.truncated);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_decompress_nothing_changes() {
    let stream = gzip(HELLO);
    let addr = serve("gzip", stream.clone()).await;
    let hop = send(
        &decoding(HttpVersion::Http1, false, RootCertStore::empty()),
        &get(format!("http://{addr}/")),
    )
    .await;
    let got = response(&hop);
    assert!(header_values(got, "x-seen-accept-encoding").is_empty());
    assert_eq!(got.body, stream);
}

/// A body is marked `encoded` when it wasn't decoded and a
/// `Content-Encoding` names a coding other than `identity`: `decompress` is
/// off, the status is `206`, or the coding isn't one Vush decodes. A
/// decoded body, and one in no coding, isn't.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_left_in_a_coding_is_marked_encoded() {
    let gz = gzip(HELLO);
    let zs = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x01, 0xff, 0x7f];
    let hi = HELLO.to_vec();
    // The case, the status, the `Content-Encoding`, `decompress`, the body
    // sent, the body kept, and `encoded`.
    let rows = [
        ("gzip, decoded", 200, Some("gzip"), true, &gz, &hi, false),
        ("gzip, off", 200, Some("gzip"), false, &gz, &gz, true),
        ("gzip, 206", 206, Some("gzip"), true, &gz, &gz, true),
        ("zstd", 200, Some("zstd"), true, &zs, &zs, true),
        ("identity", 200, Some("identity"), true, &hi, &hi, false),
        ("Identity", 200, Some("Identity"), true, &hi, &hi, false),
        ("no header", 200, None, true, &hi, &hi, false),
        ("gzip, br", 200, Some("gzip, br"), true, &gz, &gz, true),
    ];
    for (case, status, encoding, decompress, sent, kept, encoded) in rows {
        let sent = sent.clone();
        let addr = spawn_auto(move |_: Request<Incoming>| {
            let headers: Vec<_> = encoding
                .map(|value| ("content-encoding", value))
                .into_iter()
                .collect();
            ready(reply(status, &headers, sent.clone()))
        })
        .await;
        let hop = send(
            &decoding(HttpVersion::Http1, decompress, RootCertStore::empty()),
            &get(format!("http://{addr}/")),
        )
        .await;
        let got = response(&hop);
        assert_eq!(got.status, status, "{case}");
        assert_eq!(got.body, *kept, "{case}");
        assert!(!got.truncated, "{case}");
        assert_eq!(got.encoded, encoded, "{case}");
    }
}

/// Reads until the end of a request head. It gives `false` if the stream
/// ends first.
async fn read_head(stream: &TcpStream) -> bool {
    let mut seen = Vec::new();
    let mut buf = [0; 4096];
    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
        if stream.readable().await.is_err() {
            return false;
        }
        match stream.try_read(&mut buf) {
            Ok(0) => return false,
            Ok(read) => seen.extend_from_slice(&buf[..read]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => return false,
        }
    }
    true
}

/// Answers a `HEAD` with a head that says `gzip` and 20 bytes, and no body,
/// then holds the connection open.
fn gzip_head(stream: TcpStream) -> BoxFuture {
    Box::pin(async move {
        if !read_head(&stream).await {
            return;
        }
        let mut head: &[u8] =
            b"HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\ncontent-length: 20\r\n\r\n";
        while !head.is_empty() {
            if stream.writable().await.is_err() {
                return;
            }
            match stream.try_write(head) {
                Ok(written) => head = &head[written..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return,
            }
        }
        pending::<()>().await;
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_head_response_labelled_gzip_is_empty() {
    let addr = spawn_raw(gzip_head).await;
    let mut request = get(format!("http://{addr}/"));
    request.method = method("HEAD");
    let hop = send(
        &decoding(HttpVersion::Http1, true, RootCertStore::empty()),
        &request,
    )
    .await;
    let got = response(&hop);
    assert_eq!(got.status, 200);
    assert!(got.body.is_empty());
    assert!(!got.truncated);
}

/// How many bytes the gzip body of [`stalled_gzip`] holds, decoded: 1 MiB,
/// which is 16 decode steps.
const STALLED_DECODED: usize = 1 << 20;

/// The gzip stream [`stalled_gzip`] sends before it stalls, compressed once.
fn stalled_stream() -> &'static [u8] {
    static STREAM: OnceLock<Vec<u8>> = OnceLock::new();
    STREAM.get_or_init(|| gzip(&vec![0; STALLED_DECODED]))
}

/// Answers with a head that says `gzip` and a body of a billion bytes, sends
/// a gzip stream that decodes to 1 MiB, then holds the connection open
/// without ending the body.
fn stalled_gzip(stream: TcpStream) -> BoxFuture {
    Box::pin(async move {
        if !read_head(&stream).await {
            return;
        }
        write_all(
            &stream,
            b"HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\ncontent-length: 1000000000\r\n\r\n",
        )
        .await;
        write_all(&stream, stalled_stream()).await;
        pending::<()>().await;
    })
}

/// Pins that a decoded body the deadline cuts short is a `timeout` in
/// `body`, and that every compressed byte sent counts as received. The
/// server sends a whole gzip stream and then stalls, so the hop can only end
/// at its deadline. It doesn't show that decoding itself is preempted: the
/// unit test of `settle` pins the rule for an outcome reached late.
///
/// It runs on the real clock: the server can't see the client read the head,
/// so there is nothing to wait for before a frozen clock could move. A thread
/// stalled longer than the deadline before the hop reaches `body` would fail
/// it in `headers`.
#[tokio::test(flavor = "multi_thread")]
async fn a_decoded_body_cut_by_the_deadline_is_a_timeout() {
    let addr = spawn_raw(stalled_gzip).await;
    let hop = send_within(
        &decoding(HttpVersion::Http1, true, RootCertStore::empty()),
        &get(format!("http://{addr}/")),
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(failure(&hop), (FailureKind::Timeout, FailureStage::Body));
    assert_eq!(hop.sizes.received, stalled_stream().len() as u64);
    let message = hop.outcome.unwrap_err().message;
    assert_eq!(message, "the hop ran out of time");
}
