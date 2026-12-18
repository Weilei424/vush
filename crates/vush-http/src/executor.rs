//! The executor: Vush's own pool over Vush's own connector. It sends
//! through its pool, or under `pool: vu` through the session's.

use std::fmt;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use http::header::{COOKIE, SET_COOKIE};
use http::{HeaderValue, Method, Request, Response, StatusCode, Version};
use http_body_util::BodyExt;
use rustls::RootCertStore;
use vush_core::plan::{
    HttpSettings, HttpVersion, MAX_COOKIES, MAX_DURATION, MAX_RESPONSE_SIZE, ResourceLimits,
};
use vush_core::protocol::http::{HttpExecutor, HttpHop, HttpRequest, HttpResponse, WireVersion};
use vush_core::protocol::{BodySizes, Failure, FailureKind, FailureStage, HopTiming};

use crate::capture::Capture;
use crate::classify::{classify, failure, timeout};
use crate::client::{BoxError, Handed, Hop, NoContentRefused};
pub(crate) use crate::client::{Pool, new_pool};
use crate::connector::Connector;
use crate::cookie::{Jar, Target};
use crate::decode;
use crate::executors::{SystemRoots, build};
use crate::pool::ScopeView;
use crate::prepare::{Prepared, add_accept_encoding, add_cookies, prepare};
use crate::stage::StageMarker;
use crate::text;

/// Why an executor couldn't be built. Each text is fixed: it names a
/// setting's key, never the path it holds, the file's content or a library's
/// text.
#[derive(Debug)]
pub enum BuildError {
    /// Settings that verify certificates have no trusted root: the system
    /// has no usable root certificate, and no `tls.ca_file` adds one.
    NoTrustedRoots,
    /// The `tls.ca_file` of the settings at `at` can't be used.
    CaFile { at: Scope, problem: CaFileProblem },
}

/// Where in the test file a setting comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    /// The file-level `http` block.
    File,
    /// The merged `http` settings of the scenario at this index.
    Scenario(usize),
}

/// Why a `tls.ca_file` can't be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaFileProblem {
    /// The file doesn't exist.
    NotFound,
    /// The file can't be read, for any other reason. A path that isn't a
    /// regular file, such as a directory or a named pipe, is one.
    Unreadable,
    /// The file is larger than 1 MiB.
    TooLarge,
    /// The file holds no PEM certificate.
    NoCertificates,
    /// A PEM section can't be decoded, or a certificate can't be used as a
    /// root.
    BadCertificate,
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoTrustedRoots => {
                f.write_str("no trusted root certificates could be loaded from the system")
            }
            Self::CaFile { at, problem } => {
                match at {
                    Scope::File => f.write_str("`http")?,
                    Scope::Scenario(index) => write!(f, "`scenarios[{index}].http")?,
                }
                f.write_str(".tls.ca_file` can't be used: ")?;
                f.write_str(match problem {
                    CaFileProblem::NotFound => "the file doesn't exist",
                    CaFileProblem::Unreadable => "the file can't be read",
                    CaFileProblem::TooLarge => "the file is larger than 1 MiB",
                    CaFileProblem::NoCertificates => "the file holds no PEM certificate",
                    CaFileProblem::BadCertificate => {
                        "the file holds a certificate that can't be used"
                    }
                })
            }
        }
    }
}

impl std::error::Error for BuildError {}

/// How long a pool keeps an idle connection before it closes it.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// The ID the next executor gets. IDs are never reused in a process.
static NEXT_EXECUTOR: AtomicU64 = AtomicU64::new(0);

/// One user's protocol state. It holds the ID of the executor that made it,
/// which `send` checks; under `pool: vu` the user's own pool, with its own
/// TLS session cache, so users never share connections or resume each
/// other's sessions; and the user's cookie jar, unless the executor keeps
/// no cookies. A clone shares the pool and copies the jar, so the copy's
/// cookies change on their own.
#[derive(Clone)]
pub struct Session {
    owner: u64,
    pool: Option<Pool>,
    jar: Option<Jar>,
}

/// The read buffer limit hyper gets for HTTP/1.1: 417,792 bytes, which is
/// 408 KiB, hyper's own default set here so it can't move. hyper parses
/// what it has before it checks the size, and fails a head as too large only
/// when the head is still incomplete with at least this much buffered. So a
/// head of up to this size always passes, within hyper's default of 100
/// headers. One read fills all of the buffer's spare capacity, which can be
/// more than the limit leaves, so a longer head passes when one read brings
/// it in. Memory stays bounded by hyper's read buffer. hyper's client has no
/// exact head-size setting: `max_header_size` exists only on its server
/// builder.
pub(crate) const HEAD_BUFFER_BYTES: usize = 417_792;

/// The most bytes an HTTP/2 response header list may hold: 16 KiB, as h2
/// counts it. h2 counts as RFC 9113 §6.5.2 does: each field's name and value
/// plus 32 bytes, `:status` included. The count has two gaps. h2 doesn't
/// count a field it would refuse the head for (see below), and it counts a
/// section anew at each frame from the fields it has stored so far, the
/// pseudo-header fields it drops later included, but leaves `:protocol`
/// out, so a `:protocol` field counts only in the frame that holds it. A
/// head, interim or final, of up to this size as h2 counts it passes, and a
/// larger one fails. h2 refuses a head whose size reaches the setting it is
/// given, so the setting the client advertises is one byte above this
/// limit. The setting is advisory, and a head of exactly that size is still
/// refused. h2 0.4.20 doesn't refuse trailers that reach the
/// setting: it keeps their fields while they fit and drops the rest without
/// a word, though a much larger section can end the connection. So Vush's
/// own checks see trailers only as far as h2 keeps them. h2's own checks
/// reach the fields it drops, except one that compares a field with one it
/// kept, such as for a repeated pseudo-header field. h2 also drops, without
/// refusing the response, the pseudo-header fields that open a trailer
/// section (RFC 9113 §8.3), one of each name, the pseudo-header fields
/// defined for requests that open a head, one of each name, keeping only
/// `:status`, and in any field section a field it would refuse the section
/// for (a connection-specific field, a `te` other than `trailers`, a
/// misplaced or repeated pseudo-header field) when the frame that holds the
/// field ends inside a later field. Such a dropped field alone fails
/// nothing, and a final head that carries one stores its cookies.
pub(crate) const H2_HEADER_LIST_BYTES: u32 = 16_384;

/// The most body frames a hop reads before it yields. A frame already there
/// comes back ready, and under HTTP/2 the connection's own task can queue
/// more while the hop reads, so without a bound a body could hold one poll,
/// and the hop's deadline, which is checked only when the hop waits, past
/// its time. Every frame counts, an empty one too.
const FRAMES_PER_POLL: usize = 16;

/// A hop's request, and the pool it goes through, which counts the body
/// bytes it hands hyper or h2 in `sent`.
struct Sending<'a> {
    pool: &'a Pool,
    request: Request<Bytes>,
    sent: &'a Arc<AtomicU64>,
}

/// Where an executor's connections live. A clone of a pooled transport
/// shares its pool.
#[derive(Clone)]
pub(crate) enum Transport {
    /// One pool for every session of the executor.
    Pooled(Pool),
    /// Each session builds its own pool from this connector.
    PerSession {
        connector: Connector,
        version: HttpVersion,
    },
}

/// Sends HTTP/1.1 and HTTP/2 requests, in plaintext or over TLS, through its
/// pool, or under `pool: vu` through the session's. [`Executors`] builds a
/// plan's executors, whose pools it may share. [`Executor::new`] builds a
/// lone one, whose pool is its own.
///
/// `send` must run inside a Tokio runtime, of either kind, because the pool
/// spawns its connects and its connections' tasks on it. Building needs no
/// runtime.
///
/// How the [`HttpSettings`] are read:
/// - `version` sets the version mode: `auto` negotiates over TLS and speaks
///   HTTP/1.1 in plaintext, `http1` speaks only HTTP/1.1, and `http2` speaks
///   only HTTP/2, with prior knowledge in plaintext. Every connect runs on a
///   task of its own, so it ends even when the hop that started it is
///   dropped, and its connection then joins the pool. A hop that waited on a
///   connect reports that connect's own failure. Under HTTP/2, a request's
///   own `Host` goes as its `:authority`, in place of the URL's, and not as
///   a header. The connection, its TLS name and the pool it is in still
///   follow the URL.
///   - **Getting a connection.** A hop takes its origin's HTTP/2 connection
///     if it has one, or else the idle HTTP/1.1 connection returned last.
///     Under `http2`, one hop per origin connects at a time and the others
///     wait for it. Under `http1` and `auto`, a hop with no connection to
///     take starts a connect of its own, and takes whichever comes first:
///     that connect's connection, an HTTP/1.1 one another hop returns, or,
///     under `auto`, a stream on an HTTP/2 connection another hop's connect
///     makes. An origin keeps one HTTP/2 connection that takes new streams:
///     when ALPN makes more than one connect HTTP/2, the first becomes the
///     origin's, and the others close unused.
///   - **The stream gate.** A hop gets a stream on an HTTP/2 connection only
///     while the streams Vush has open on it are fewer than the server
///     allows, and otherwise waits its turn in Vush's queue, in `connect` and
///     naming no connection, so a hop that runs out of time or is dropped
///     while it waits never sends its request. A new connection takes no
///     stream until the server's first `SETTINGS` arrive, so its first
///     request waits for them, and against a server that never sends them,
///     its hops time out in `connect`. A lower limit
///     takes back a stream given to a waiting hop that hasn't used it yet,
///     but a server that lowers its limit can still be sent a request handed
///     to h2 just before, after its hop ended.
///   - **The deadline at hand-over.** A hop checks its deadline just before
///     it hands its request to a connection, in the same poll. Once it has
///     passed, the hop hands nothing over and fails as `timeout` in
///     `connect`, naming no connection, even when a connection or a stream
///     came free in the poll its timer fires in.
///   - **A request turned down unsent.** A connection that closes or dies
///     before it takes the request, or that sent `GOAWAY`, sends the hop to
///     another connection, while a draining one finishes its open streams.
///     The hop fails as `connection_closed` in `connect` instead when the
///     connection was fresh for it, because it came from a connect the
///     hop started or waited on, so a server that always breaks, or that
///     answers every new connection with `GOAWAY`, can't keep it
///     reconnecting. A connection that sent `GOAWAY` after it had opened a
///     stream sends every hop on, fresh or not.
/// - `max_response_size` is the body limit, at most [`MAX_RESPONSE_SIZE`].
///   A longer body is read to the end, its start kept up to the limit, and
///   marked `truncated`. Its connection is reused. The reader yields after
///   every 16 frames, so `timeout` covers a body whose frames are all there,
///   past the limit too.
/// - `decompress` asks for gzip and br bodies and decodes them. A request
///   with no `Accept-Encoding` of its own gets `Accept-Encoding: gzip, br`. A
///   response whose one `Content-Encoding` is `gzip`, `x-gzip` or `br` is
///   decoded as it arrives, and the limit counts decoded bytes: decoding
///   stops there, and the rest is read but not decoded or checked. Decoding
///   runs in steps with a yield after each, so `timeout` covers it. A step
///   hands back at most 64 KiB of output, but a br step can decode up to
///   the stream's window, at most 16 MiB, first, because brotli writes its
///   ring buffer out only when it fills. A `206` body is never decoded,
///   because a range is a slice of the encoded bytes. It and any other body
///   are kept raw, and the headers are left as received. A raw body whose
///   `Content-Encoding` names a coding other than `identity` is marked
///   `encoded`, so no one reads it as decoded content. A corrupt
///   compressed body fails as `protocol` in `body`. `decompress` doesn't
///   change pool sharing.
/// - `pool` says where connections live. Under `shared` and `scenario`, all
///   the sessions of an executor use its one pool, which [`Executors`] shares
///   with other executors under `shared`. Under `vu`, each session holds its
///   own pool, with its own TLS session cache so users never resume each
///   other's sessions, and its clones share both. Every pool closes an
///   HTTP/1.1 connection idle for 90 s, and an HTTP/2 connection that has
///   had no open stream and no hop waiting at its gate for 90 s, so a
///   connection with hops waiting isn't idle. The next hop to its origin,
///   or the pool's sweep, which runs every 90 s, closes it, so one no hop
///   asks for can stay open up to about 180 s. The sweep runs on one
///   runtime and ends with it, and the next connection the pool stores on a
///   runtime starts another. So in a pool used on several runtimes, one no
///   hop asks for can stay open longer once the sweep's runtime ends. A hop
///   whose body was read to the end puts its HTTP/1.1 connection back
///   before `send` returns: to the hop that has waited longest for one, or
///   else to the idle list. So hops in a row on one session share a
///   connection. A connection still writing a request the server answered
///   early goes back only once that write is done.
/// - `cookies`, with the limits' `max_cookies`, sets whether each session
///   has a cookie jar and its size, at most [`MAX_COOKIES`]: none under
///   `cookies: false` or `max_cookies: 0`. A session reads every
///   `Set-Cookie` of a response when its head arrives, on every status, and
///   stores those the cookie rules accept. It sends its cookies with each
///   request they match, except a `TRACE` request, which never gets the
///   jar's cookies. `cookies` and `max_cookies` don't change pool sharing,
///   because sharing a pool never shares cookies.
/// - `timeout` and `redirects` are core's. Core gives each `send` its
///   attempt's deadline, and follows redirects itself. A hop's deadline is
///   an instant on tokio's clock, the one `tokio::time::Instant::now` reads,
///   paused or not, so the timer core runs the executor with must read that
///   clock too. Every hop has a deadline, so every hop is timed. `send` uses
///   the deadline as it is, and adds no time of its own, except that a hop's
///   deadline is at most [`MAX_DURATION`] after its start: a later deadline
///   acts as that cap, for every check the hop makes. A hop whose deadline
///   is at or before its start fails as `timeout` in `prepare` and sends
///   nothing. A hop that ends at or after its deadline, or at or after the
///   cap, fails as `timeout`, even when its body was all read or it failed
///   another way on the way. A request that fails its own checks is the
///   exception: it fails as `invalid_request` in `prepare`, however long the
///   checks took, so a step's `retry` never retries it.
/// - `tls.ca_file` names a PEM file, resolved against the test file's
///   directory, whose certificates are trusted as well as the system's
///   roots. It is read once, while building. `tls.insecure` accepts any
///   certificate for any name, though the handshake's signatures are still
///   checked, and `tls.ca_file` is then not read.
///
/// [`Executors`]: crate::Executors
pub struct Executor {
    id: u64,
    transport: Transport,
    limit: u64,
    /// The size of each session's jar, or `None` for no jar.
    pub(crate) cookies: Option<NonZeroU32>,
    /// Whether to ask for gzip and br and decode them.
    decompress: bool,
}

/// The size of each session's jar under `settings` and `limits`, or `None`
/// when sessions keep no cookies: under `cookies: false` or
/// `max_cookies: 0`. A `max_cookies` over [`MAX_COOKIES`] is lowered to it,
/// so limits that never went through `WorkloadPlan::new` keep its cap.
pub(crate) fn jar_limit(settings: &HttpSettings, limits: &ResourceLimits) -> Option<NonZeroU32> {
    if settings.cookies {
        NonZeroU32::new(limits.max_cookies.min(MAX_COOKIES))
    } else {
        None
    }
}

/// The body limit under `settings`: `max_response_size`, lowered to
/// [`MAX_RESPONSE_SIZE`] when it is over, so settings that never went through
/// `WorkloadPlan::new` keep its cap.
pub(crate) fn body_limit(settings: &HttpSettings) -> u64 {
    settings.max_response_size.0.min(MAX_RESPONSE_SIZE.0)
}

impl Executor {
    /// A lone executor with a pool of its own, shared with no other. It
    /// trusts the system's root certificates, plus those in `tls.ca_file`,
    /// which is resolved against `test_dir`, the test file's directory.
    /// System roots that don't parse are skipped. Its background connects,
    /// and any HTTP/1.1 write that stalls, are bounded by `timeout`. Its jar
    /// limit is `limits.max_cookies`, and nothing else in `limits` is read.
    ///
    /// `settings` and `limits` don't go through [`WorkloadPlan::new`], so
    /// a value over one of the plan's caps is lowered to that cap, in the
    /// build steps [`Executors`] runs too: `max_response_size` to
    /// [`MAX_RESPONSE_SIZE`] (64 MiB), `max_cookies` to [`MAX_COOKIES`]
    /// (3000), and the `timeout` that bounds background connects and stalled
    /// writes to [`MAX_DURATION`] (30 days). No other setting it reads has a
    /// cap in the plan. `redirects` isn't read here: [`run_attempt`] lowers
    /// it itself.
    ///
    /// Building fails with [`BuildError::CaFile`] at [`Scope::File`] when
    /// `tls.ca_file` can't be used, and with [`BuildError::NoTrustedRoots`]
    /// when no root is left. Under `tls.insecure`, neither the system's roots
    /// nor `tls.ca_file` are read.
    ///
    /// [`WorkloadPlan::new`]: vush_core::plan::WorkloadPlan::new
    /// [`Executors`]: crate::Executors
    /// [`MAX_DURATION`]: vush_core::plan::MAX_DURATION
    /// [`run_attempt`]: vush_core::runner::run_attempt
    pub fn new(
        settings: &HttpSettings,
        limits: &ResourceLimits,
        test_dir: &Path,
    ) -> Result<Self, BuildError> {
        Self::lone(settings, limits, test_dir, SystemRoots::Load)
    }

    /// Like [`Executor::new`], with `system` standing in for the system's
    /// roots. It never fails with [`BuildError::NoTrustedRoots`], so
    /// `RootCertStore::empty()` serves plaintext servers.
    pub fn with_roots(
        settings: &HttpSettings,
        limits: &ResourceLimits,
        test_dir: &Path,
        system: RootCertStore,
    ) -> Result<Self, BuildError> {
        Self::lone(settings, limits, test_dir, SystemRoots::StandIn(system))
    }

    /// Runs a plan's build steps for one scope at [`Scope::File`], because a
    /// lone executor's settings are file-shaped. It has no step lists, so
    /// its connect limit is `timeout`.
    fn lone(
        settings: &HttpSettings,
        limits: &ResourceLimits,
        test_dir: &Path,
        system: SystemRoots,
    ) -> Result<Self, BuildError> {
        let view = ScopeView {
            at: Scope::File,
            settings,
            limits,
            lists: Vec::new(),
        };
        let mut built = build(&[view], test_dir, system)?;
        Ok(built.pop().expect("one scope builds one executor"))
    }

    /// An executor over `transport`, with the body limit `max_response_size`,
    /// jars of `cookies` cookies, or none, and decoding under `decompress`.
    /// It gets an ID of its own.
    pub(crate) fn from_parts(
        transport: Transport,
        max_response_size: u64,
        cookies: Option<NonZeroU32>,
        decompress: bool,
    ) -> Self {
        Self {
            id: NEXT_EXECUTOR.fetch_add(1, Ordering::Relaxed),
            transport,
            limit: max_response_size,
            cookies,
            decompress,
        }
    }

    /// The pool a session's requests go through: its own, `own`, under
    /// `pool: vu`, the executor's otherwise. It takes the session's pool
    /// alone, so the session's jar can be borrowed beside it.
    fn pool_of<'a>(&'a self, own: Option<&'a Pool>) -> &'a Pool {
        match &self.transport {
            Transport::Pooled(pool) => pool,
            // The owner check passed, so this executor made the session, and
            // it gave the session a pool.
            Transport::PerSession { .. } => own.unwrap_or_else(|| {
                unreachable!("a session of a per-session executor holds a pool")
            }),
        }
    }

    /// Runs the rest of the hop until the hop's deadline, and reports a timeout
    /// in the stage its marker shows. The hop yields between decoding steps and
    /// after every [`FRAMES_PER_POLL`] body frames, so the deadline can fire
    /// while a body decodes or while its frames keep coming. A hop that ends at
    /// or after its deadline, with `Ok` or a failure, still ran out of time,
    /// and reports a timeout too (see [`settle`]). Every hop has a deadline,
    /// so every hop is timed. The timer is armed at `deadline`, the hop's
    /// own, which [`Executor::send`] has already capped at [`MAX_DURATION`]
    /// after the hop's start.
    async fn exchange(
        &self,
        sending: Sending<'_>,
        deadline: Instant,
        progress: &mut Progress,
        jar: Option<(&mut Jar, &Target)>,
    ) -> Result<HttpResponse, Failure> {
        // `prepare` is done, so the hop is waiting for a connection: its own
        // connect, a pooled one, another hop's connect, or a free stream. The
        // pool moves the marker to `headers` when it hands the request over:
        // under HTTP/1.1 when it hands hyper the request, and under HTTP/2
        // when h2 takes it. Every move is on this hop's task.
        let marker = StageMarker::new();
        marker.set(FailureStage::Connect);
        let hop = self.drive(sending, &marker, deadline, progress, jar);
        let mut hop = std::pin::pin!(hop);
        let outcome = tokio::select! {
            biased;
            outcome = &mut hop => outcome,
            () = tokio::time::sleep_until(deadline.into()) => {
                // The hop isn't polled again, so the marker stays where its
                // last poll left it.
                return Err(timeout(marker.get()));
            }
        };
        // `now` is read on the clock the deadline was set on: tokio's (see `crate::clock`).
        settle(outcome, deadline, crate::clock::now(), marker.get())
    }

    /// Sends the request through its pool, waits for its head, and reads the
    /// response with [`Executor::read_response`]. The pool names, in
    /// `progress.handed`, the connection it hands the request to, and hands
    /// it none once `deadline` has passed. `jar` is the session's jar, if it
    /// has one, with the target the head's `Set-Cookie` values are stored
    /// against.
    async fn drive(
        &self,
        sending: Sending<'_>,
        marker: &StageMarker,
        deadline: Instant,
        progress: &mut Progress,
        jar: Option<(&mut Jar, &Target)>,
    ) -> Result<HttpResponse, Failure> {
        let Sending {
            pool,
            request,
            sent,
        } = sending;
        let hop = Hop {
            marker,
            sent,
            handed: &mut progress.handed,
            deadline,
        };
        let head = pool.send(request, hop).await?;
        marker.set(FailureStage::Body);
        self.read_response(head, progress, jar).await
    }

    /// Reads `head`, which has just arrived, and its body up to the limit,
    /// decoding it under `decompress`. `jar` is the session's jar, if it has
    /// one, with the target the head's `Set-Cookie` values are stored
    /// against.
    ///
    /// A decoded body is decoded in steps, with a yield after each, so no poll
    /// runs more than one step: the hop's timeout can fire between steps, and
    /// other tasks on the worker run. A step hands back at most 64 KiB of
    /// output, but a br step can decode up to the stream's window, at most
    /// 16 MiB, first, because brotli writes its ring buffer out only when it
    /// fills. Any body also yields after [`FRAMES_PER_POLL`] frames, empty ones
    /// and trailers included, since the last yield, so a body whose frames are
    /// already there, kept raw or past its limit, can't hold a poll either.
    /// Each frame counts as received when it arrives, so a frame whose decoding
    /// a timeout cuts short still counts whole. So does the payload of an
    /// HTTP/2 `204` or `304`, which fails the body before it is decoded.
    async fn read_response<B>(
        &self,
        head: Response<B>,
        progress: &mut Progress,
        jar: Option<(&mut Jar, &Target)>,
    ) -> Result<HttpResponse, Failure>
    where
        B: hyper::body::Body<Data = Bytes> + Unpin,
        B::Error: Into<BoxError>,
    {
        progress.to_headers = Some(crate::clock::since(progress.start));
        // A server switches protocols only when the request asks, and
        // `prepare` refuses `Upgrade`, so a `101` is never the hop's response
        // (RFC 9110 §7.8 and §15.2.2). It fails before the jar is touched: a
        // hop refused at its head stores nothing. hyper takes a `101` as the
        // end of HTTP/1.1 on its connection, which drops here with the unread
        // body and never goes back to the pool. Over HTTP/2, which has no
        // `101`, the exchange fails one itself, as `protocol` in `headers`,
        // before h2 could skip it as an interim response, so none reaches
        // here.
        if head.status() == StatusCode::SWITCHING_PROTOCOLS {
            return Err(failure(FailureKind::Protocol, FailureStage::Headers));
        }
        // Stored before the body is read, on every status, so a hop whose
        // body fails or runs out of time keeps them. The response keeps its
        // `Set-Cookie` headers.
        if let Some((jar, target)) = jar {
            let values = head.headers().get_all(SET_COOKIE);
            jar.store(
                values.iter().map(HeaderValue::as_bytes),
                target,
                SystemTime::now(),
            );
        }

        let (parts, mut body) = head.into_parts();
        let version = wire_version(parts.version)
            .ok_or_else(|| failure(FailureKind::Protocol, FailureStage::Headers))?;
        // The encoding is known only now, from the head. A `206` body is
        // never decoded: a byte range is a range of the representation's
        // encoded bytes (RFC 9110 §14.1.2), so a slice of a gzip or br
        // stream, or a `multipart/byteranges` body of such slices, is no
        // stream to decode. It is kept as received.
        let encoding = (self.decompress && parts.status != StatusCode::PARTIAL_CONTENT)
            .then(|| decode::encoding(&parts.headers))
            .flatten();
        // A body that isn't decoded is kept as received, so it is still in
        // any coding its `Content-Encoding` names.
        let encoded = encoding.is_none() && decode::names_a_coding(&parts.headers);
        let capture = progress.capture.insert(Capture::new(self.limit, encoding));
        // Every frame is read, so an HTTP/1.1 connection can be reused. A
        // corrupt compressed body fails at once. The frames read since the
        // last yield: a frame already there comes back ready, so the reader
        // yields after `FRAMES_PER_POLL` of them.
        let mut unyielded = 0;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|error| {
                let error: BoxError = error.into();
                // An HTTP/2 `204` or `304` payload arrived, so it counts, but
                // it is never handed on, so never decoded.
                if let Some(refused) = error.downcast_ref::<NoContentRefused>() {
                    capture.arrive(refused.bytes);
                }
                classify(&*error, FailureStage::Body)
            })?;
            // Trailers are dropped.
            if let Ok(data) = frame.into_data() {
                capture.arrive(data.len());
                let mut rest = &data[..];
                while !rest.is_empty() {
                    let stepped = capture.decodes();
                    rest = &rest[capture.push(rest)?..];
                    if stepped {
                        tokio::task::yield_now().await;
                        unyielded = 0;
                    }
                }
            }
            unyielded += 1;
            if unyielded == FRAMES_PER_POLL {
                tokio::task::yield_now().await;
                unyielded = 0;
            }
        }
        // A br stream can hold up to its window of output after its last
        // byte, and gzip its last buffer and trailer, so the end is decoded
        // in steps too.
        while !capture.drain()? {
            tokio::task::yield_now().await;
        }
        let (body, truncated) = capture.finish()?;
        let headers = parts
            .headers
            .iter()
            .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec()))
            .collect();
        Ok(HttpResponse {
            status: parts.status.as_u16(),
            version,
            headers,
            body,
            truncated,
            encoded,
        })
    }
}

impl HttpExecutor for Executor {
    type Session = Session;

    fn new_session(&self) -> Session {
        let client = match &self.transport {
            Transport::Pooled(_) => None,
            Transport::PerSession { connector, version } => {
                Some(new_pool(connector.for_user(), *version))
            }
        };
        Session {
            owner: self.id,
            pool: client,
            jar: self.cookies.map(Jar::new),
        }
    }

    /// Sends one hop, which ends by `deadline` (see [`Executor`]). The hop's
    /// own deadline is `deadline`, or [`MAX_DURATION`], core's cap on an
    /// attempt's timeout, after its start if that is earlier, even when
    /// `deadline` is the latest instant the clock can hold. Every check reads
    /// that one deadline, so an outcome reached at or after the cap is a
    /// `timeout`, like one reached at or after `deadline`.
    async fn send(
        &self,
        session: &mut Session,
        request: &HttpRequest,
        deadline: Instant,
    ) -> HttpHop {
        // The hop's start, on tokio's clock, the clock `deadline` is on.
        let mut progress = Progress::new();
        // The hop's deadline: the caller's, or `MAX_DURATION` after the start
        // if that is earlier, which no attempt's timeout exceeds. Every check
        // below reads this one value: the entry check, `ready`'s, the pool's
        // at hand-over, the timer and `settle`. The cap also keeps the timer
        // armable: tokio's panics on an instant within 1 ms of the latest one
        // the clock can hold.
        let deadline = progress
            .start
            .checked_add(MAX_DURATION)
            .map_or(deadline, |cap| cap.min(deadline));
        let sent = Arc::new(AtomicU64::new(0));
        let outcome = if session.owner != self.id {
            Err(Failure {
                kind: FailureKind::InvalidRequest,
                stage: FailureStage::Prepare,
                message: text::FOREIGN_SESSION,
            })
        } else if deadline <= progress.start {
            // No time is left as the hop starts, so it sends nothing.
            Err(timeout(FailureStage::Prepare))
        } else {
            // The pool is borrowed apart from the jar, which the hop changes.
            let Session { pool, jar, .. } = session;
            match ready(request, jar.as_mut(), deadline, self.decompress) {
                Err(failure) => Err(failure),
                Ok(prepared) => {
                    let (request, target) = wire_request(prepared);
                    let sending = Sending {
                        pool: self.pool_of(pool.as_ref()),
                        request,
                        sent: &sent,
                    };
                    self.exchange(
                        sending,
                        deadline,
                        &mut progress,
                        jar.as_mut().map(|jar| (jar, &target)),
                    )
                    .await
                }
            }
        };

        // The pool names the connection it handed the request to, with the
        // setup the hop took then. A failure in `connect` names none: no
        // connection carried the hop's request.
        let connecting = matches!(&outcome, Err(failure) if failure.stage == FailureStage::Connect);
        let (connection, setup) = match progress.handed.take() {
            Some(handed) if !connecting => (Some(handed.info.id), handed.setup),
            _ => (None, None),
        };
        let received = progress.capture.as_ref().map_or(0, Capture::received);
        HttpHop {
            timing: HopTiming {
                to_headers: progress.to_headers,
                total: crate::clock::since(progress.start),
                setup,
            },
            connection,
            sizes: BodySizes {
                sent: sent.load(Ordering::Relaxed),
                received,
            },
            outcome,
        }
    }

    fn follow(
        &self,
        request: &HttpRequest,
        response: &HttpResponse,
    ) -> Result<Option<HttpRequest>, Failure> {
        crate::follow::follow(request, response)
    }
}

/// What a hop has learned so far. It lives outside the hop's timeout, so a
/// hop that runs out of time keeps what it learned first.
struct Progress {
    start: Instant,
    to_headers: Option<Duration>,
    /// The body being read, from the moment the head arrives. Its count is
    /// what the hop received, on a failure too.
    capture: Option<Capture>,
    /// The connection the pool handed the request to, with the setup the
    /// hop took then. A request the connection handed back clears it.
    handed: Option<Handed>,
}

impl Progress {
    fn new() -> Self {
        Self {
            start: crate::clock::now(),
            to_headers: None,
            capture: None,
            handed: None,
        }
    }
}

/// Everything a hop does before the wire, in order: `prepare`, adding the
/// jar's cookies, adding `Accept-Encoding` under `decompress`, the deadline
/// check, and counting those cookies as used. A failure in any step is in
/// `prepare`, and changes nothing in the jar but the expired cookies that
/// picking removes.
///
/// A `TRACE` hop skips the jar: it picks no cookie, so it removes no expired
/// one, and marks none used, as RFC 9110 §9.3.8 says a client must not send
/// stored cookies in a `TRACE` request. A hop is readied on its own, so a
/// redirect that keeps `TRACE` adds no cookie either, and one that turns it
/// into `GET` adds them as usual. Its response's `Set-Cookie` is still
/// stored, and storing one removes the expired cookies first.
fn ready(
    request: &HttpRequest,
    jar: Option<&mut Jar>,
    deadline: Instant,
    decompress: bool,
) -> Result<Prepared, Failure> {
    let mut prepared = prepare(request)?;
    let mut jar = jar.filter(|_| prepared.method != Method::TRACE);
    let picked = jar.as_deref_mut().and_then(|jar| {
        let own: Vec<&[u8]> = prepared
            .headers
            .get_all(COOKIE)
            .iter()
            .map(HeaderValue::as_bytes)
            .collect();
        jar.pick(&prepared.target, &own, SystemTime::now())
    });
    if let Some(picked) = &picked {
        add_cookies(&mut prepared, picked.pairs())?;
    }
    if decompress {
        add_accept_encoding(&mut prepared);
    }
    // Preparing can't be cut short, so the deadline is checked once it is
    // done.
    if crate::clock::now() >= deadline {
        return Err(timeout(FailureStage::Prepare));
    }
    if let (Some(jar), Some(picked)) = (jar, &picked) {
        jar.mark_used(picked);
    }
    Ok(prepared)
}

/// The request for the wire, and the target its response's cookies are
/// stored against.
fn wire_request(prepared: Prepared) -> (Request<Bytes>, Target) {
    let mut request = Request::new(prepared.body);
    *request.method_mut() = prepared.method;
    *request.uri_mut() = prepared.uri;
    *request.headers_mut() = prepared.headers;
    (request, prepared.target)
}

/// The outcome of a hop that ended at `now`. Any outcome reached at or after
/// the `deadline` ran out of time all the same. A failure becomes a timeout
/// in its own stage, which is the marker's unless its cause placed it, as a
/// connect failure is. `Ok` becomes a timeout in `stage`, the marker's.
/// Before the deadline, nothing changes.
fn settle(
    outcome: Result<HttpResponse, Failure>,
    deadline: Instant,
    now: Instant,
    stage: FailureStage,
) -> Result<HttpResponse, Failure> {
    match outcome {
        Err(failure) if now >= deadline => Err(timeout(failure.stage)),
        Ok(_) if now >= deadline => Err(timeout(stage)),
        outcome => outcome,
    }
}

/// hyper's client only reads HTTP/1.0, HTTP/1.1 and HTTP/2 responses.
fn wire_version(version: Version) -> Option<WireVersion> {
    match version {
        Version::HTTP_10 => Some(WireVersion::Http10),
        Version::HTTP_11 => Some(WireVersion::Http11),
        Version::HTTP_2 => Some(WireVersion::Http2),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::future::Future;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::Poll;

    use bytes::Bytes;
    use http::Response;
    use http::header::AUTHORIZATION;
    use http_body_util::Full;
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use rcgen::{CertificateParams, KeyPair, SanType};
    use rustls::HandshakeKind;
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;
    use vush_core::plan::{ByteSize, JsonNumber, PoolScope};
    use vush_core::protocol::JsonValue;
    use vush_core::protocol::http::{HttpBody, RequestUrl};
    use vush_core::runner::{Timer, run_attempt};

    use super::*;
    use crate::clock::Frozen;
    use crate::connector::Resolver;
    use crate::tls::{Verification, client_config};

    const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    const NAMED_TIMEOUT: Duration = Duration::from_secs(5);

    /// A deadline `timeout` from now on tokio's clock, the clock `send`
    /// reads.
    fn within(timeout: Duration) -> Instant {
        crate::clock::now() + timeout
    }

    /// A pooled `auto` executor with a jar of 64 cookies. Its resolver maps
    /// every name to 127.0.0.1 on the asked port, so no real resolver is
    /// asked.
    fn named() -> Executor {
        resolving(Arc::new(|_, port| {
            Box::pin(async move { Ok(vec![SocketAddr::new(LOCALHOST, port)]) })
        }))
    }

    /// Like [`named`], with the resolver `resolver`.
    fn resolving(resolver: Resolver) -> Executor {
        let tls = client_config(
            Verification::Roots(RootCertStore::empty()),
            HttpVersion::Auto,
        );
        let connector = Connector::with_resolver(tls, HttpVersion::Auto, NAMED_TIMEOUT, resolver);
        Executor::from_parts(
            Transport::Pooled(new_pool(connector, HttpVersion::Auto)),
            1_048_576,
            NonZeroU32::new(64),
            false,
        )
    }

    /// Polls `future` once, with the caller's waker.
    async fn poll_once<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(Pin::new(&mut *future).poll(cx))).await
    }

    /// The values of `name` in `headers`, joined with `, `, or empty.
    fn joined(headers: &http::HeaderMap, name: http::HeaderName) -> Vec<u8> {
        let values: Vec<&[u8]> = headers.get_all(name).iter().map(|v| v.as_bytes()).collect();
        values.join(b", ".as_slice())
    }

    /// An HTTP/1.1 server on 127.0.0.1 that answers every host name. It
    /// binds first and passes its port to `routes`, so a `Location` can name
    /// it under another name, and gives the port. A listed path gets its
    /// route's status and headers, and any other path `200` with no extra
    /// headers. Every response carries `x-seen-cookie` and
    /// `x-seen-authorization`: the request's values of those headers, or
    /// empty.
    async fn cookie_server(
        routes: impl FnOnce(u16) -> Vec<(&'static str, u16, Vec<(&'static str, String)>)>,
    ) -> u16 {
        let listener = TcpListener::bind((LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let routes = Arc::new(routes(port));
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let routes = routes.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<Incoming>| {
                        let routes = routes.clone();
                        async move {
                            let mut response = Response::builder()
                                .header("x-seen-cookie", joined(request.headers(), COOKIE))
                                .header(
                                    "x-seen-authorization",
                                    joined(request.headers(), AUTHORIZATION),
                                );
                            let path = request.uri().path();
                            if let Some((_, status, headers)) =
                                routes.iter().find(|(listed, ..)| *listed == path)
                            {
                                response = response.status(*status);
                                for (name, value) in headers {
                                    response = response.header(*name, value.as_str());
                                }
                            }
                            let response = response.body(Full::new(Bytes::new())).unwrap();
                            Ok::<_, Infallible>(response)
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(tcp), service)
                        .await;
                });
            }
        });
        port
    }

    fn get(url: String, headers: &[(&str, &str)]) -> HttpRequest {
        HttpRequest {
            method: "GET".parse().unwrap(),
            url: RequestUrl::Absolute(url),
            query: vec![],
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: None,
        }
    }

    /// The value of the response header `name`.
    fn header(response: &HttpResponse, name: &str) -> String {
        let (_, value) = response
            .headers
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("the response has no {name}"));
        String::from_utf8(value.clone()).unwrap()
    }

    /// The `Cookie` and `Authorization` the server saw.
    fn seen(response: &HttpResponse) -> (String, String) {
        (
            header(response, "x-seen-cookie"),
            header(response, "x-seen-authorization"),
        )
    }

    /// Sends a `GET` to `url` on `session` and gives the `Cookie` the server
    /// saw.
    async fn cookie_seen(executor: &Executor, session: &mut Session, url: String) -> String {
        let hop = executor
            .send(session, &get(url, &[]), within(NAMED_TIMEOUT))
            .await;
        seen(&hop.outcome.expect("the hop should succeed")).0
    }

    /// The second of two hops in a row takes the first one's connection. The
    /// resolver answers only the first lookup, so a second connect can't
    /// finish and only the pooled connection can serve the hop.
    #[tokio::test(flavor = "multi_thread")]
    async fn plaintext_hops_in_a_row_share_a_connection() {
        let port = cookie_server(|_| vec![]).await;
        let answered = AtomicBool::new(false);
        let executor = resolving(Arc::new(move |_, port| {
            let first = !answered.swap(true, Ordering::SeqCst);
            Box::pin(async move {
                if first {
                    Ok(vec![SocketAddr::new(LOCALHOST, port)])
                } else {
                    std::future::pending().await
                }
            })
        }));
        let mut session = executor.new_session();
        let request = get(format!("http://reuse.vush.test:{port}/"), &[]);
        let first = executor
            .send(&mut session, &request, within(NAMED_TIMEOUT))
            .await;
        first.outcome.as_ref().expect("the first hop succeeds");
        let second = executor
            .send(&mut session, &request, within(NAMED_TIMEOUT))
            .await;
        second.outcome.as_ref().expect("the second hop succeeds");
        assert!(first.timing.setup.is_some());
        assert!(second.timing.setup.is_none());
        assert!(first.connection.is_some());
        assert_eq!(first.connection, second.connection);
    }

    #[tokio::test]
    async fn domain_cookies_reach_hosts_under_the_domain() {
        let port = cookie_server(|_| {
            vec![(
                "/set",
                200,
                vec![
                    ("set-cookie", "h=1".to_owned()),
                    ("set-cookie", "d=1; Domain=vush.test".to_owned()),
                ],
            )]
        })
        .await;
        let executor = named();
        let mut session = executor.new_session();
        let url = |host: &str, path: &str| format!("http://{host}:{port}{path}");
        assert_eq!(
            cookie_seen(&executor, &mut session, url("a.vush.test", "/set")).await,
            ""
        );
        assert_eq!(
            cookie_seen(&executor, &mut session, url("b.vush.test", "/")).await,
            "d=1"
        );
        assert_eq!(
            cookie_seen(&executor, &mut session, url("other.test", "/")).await,
            ""
        );
        assert_eq!(
            cookie_seen(&executor, &mut session, url("a.vush.test", "/")).await,
            "h=1; d=1"
        );
    }

    /// tokio's clock, the one the executor reads, for `run_attempt`, which
    /// never waits.
    struct RealClock;

    impl Timer for RealClock {
        async fn sleep(&self, _duration: Duration) {
            unreachable!("run_attempt never waits")
        }

        async fn sleep_until(&self, _deadline: Instant) {
            unreachable!("run_attempt never waits")
        }

        fn now(&self) -> Instant {
            crate::clock::now()
        }
    }

    /// Keeps every response its executor gets, so a test sees the hops that
    /// `run_attempt` drops.
    struct Recording {
        inner: Executor,
        responses: Mutex<Vec<HttpResponse>>,
    }

    impl HttpExecutor for Recording {
        type Session = Session;

        fn new_session(&self) -> Session {
            self.inner.new_session()
        }

        async fn send(
            &self,
            session: &mut Session,
            request: &HttpRequest,
            deadline: Instant,
        ) -> HttpHop {
            let hop = self.inner.send(session, request, deadline).await;
            if let Ok(response) = &hop.outcome {
                self.responses.lock().unwrap().push(response.clone());
            }
            hop
        }

        fn follow(
            &self,
            request: &HttpRequest,
            response: &HttpResponse,
        ) -> Result<Option<HttpRequest>, Failure> {
            self.inner.follow(request, response)
        }
    }

    #[tokio::test]
    async fn a_cross_host_redirect_carries_only_the_new_hosts_cookies() {
        let port = cookie_server(|port| {
            vec![
                (
                    "/start",
                    302,
                    vec![
                        ("set-cookie", "jar=1".to_owned()),
                        ("location", format!("http://other.test:{port}/back")),
                    ],
                ),
                (
                    "/back",
                    302,
                    vec![("location", format!("http://a.vush.test:{port}/end"))],
                ),
            ]
        })
        .await;
        let executor = Recording {
            inner: named(),
            responses: Mutex::new(Vec::new()),
        };
        let mut session = executor.new_session();
        let request = get(
            format!("http://a.vush.test:{port}/start"),
            &[("Cookie", "mine=1"), ("Authorization", "Bearer t")],
        );
        let attempt = run_attempt(
            &executor,
            &RealClock,
            &mut session,
            &request,
            NAMED_TIMEOUT,
            5,
        )
        .await;
        assert_eq!(
            attempt.response.expect("the chain ends at /end").status,
            200
        );

        let responses = executor.responses.into_inner().unwrap();
        let statuses: Vec<u16> = responses.iter().map(|r| r.status).collect();
        assert_eq!(statuses, [302, 302, 200]);
        let want =
            |cookie: &str, authorization: &str| (cookie.to_owned(), authorization.to_owned());
        assert_eq!(seen(&responses[0]), want("mine=1", "Bearer t"), "/start");
        assert_eq!(seen(&responses[1]), want("", ""), "other.test/back");
        assert_eq!(seen(&responses[2]), want("jar=1", ""), "/end");
    }

    /// A TLS server for 127.0.0.1, and a root store that trusts it. It
    /// speaks HTTP/1.1, answers each request with `x-handshake: resumed` when
    /// its connection resumed a session and `x-handshake: full` otherwise,
    /// then closes the connection, so each request needs a new one. Like any
    /// rustls server, it sends resumption tickets after each handshake.
    async fn handshake_server() -> (SocketAddr, RootCertStore) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::IpAddress(LOCALHOST)];
        let cert = params.self_signed(&key).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .unwrap();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind((LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let kind = match tls.get_ref().1.handshake_kind() {
                        Some(HandshakeKind::Resumed) => "resumed",
                        _ => "full",
                    };
                    let service = service_fn(move |_| async move {
                        let response = Response::builder()
                            .header("x-handshake", kind)
                            .body(Full::new(Bytes::new()))
                            .unwrap();
                        Ok::<_, Infallible>(response)
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .keep_alive(false)
                        .serve_connection(TokioIo::new(tls), service)
                        .await;
                });
            }
        });
        (addr, roots)
    }

    /// Sends `request` on `session` and gives the handshake its connection
    /// had, as the server saw it.
    async fn handshake(
        executor: &Executor,
        session: &mut Session,
        request: &HttpRequest,
    ) -> String {
        let hop = executor
            .send(session, request, within(Duration::from_secs(5)))
            .await;
        let response = hop.outcome.expect("the hop should succeed");
        let (_, value) = response
            .headers
            .iter()
            .find(|(name, _)| name == "x-handshake")
            .expect("the server names the handshake");
        String::from_utf8(value.clone()).unwrap()
    }

    #[tokio::test]
    async fn vu_users_never_resume_each_others_tls_sessions() {
        let (addr, roots) = handshake_server().await;
        let settings = HttpSettings {
            pool: PoolScope::Vu,
            ..HttpSettings::default()
        };
        let executor =
            Executor::with_roots(&settings, &ResourceLimits::default(), Path::new("."), roots)
                .unwrap();
        let request = HttpRequest {
            method: "GET".parse().unwrap(),
            url: RequestUrl::Absolute(format!("https://{addr}/")),
            query: vec![],
            headers: vec![],
            body: None,
        };
        let mut one = executor.new_session();
        let mut two = executor.new_session();
        assert_eq!(handshake(&executor, &mut one, &request).await, "full");
        assert_eq!(handshake(&executor, &mut one, &request).await, "resumed");
        assert_eq!(handshake(&executor, &mut two, &request).await, "full");
    }

    #[test]
    fn ca_file_texts_name_the_key_path() {
        let cases = [
            (
                Scope::File,
                CaFileProblem::NotFound,
                "`http.tls.ca_file` can't be used: the file doesn't exist",
            ),
            (
                Scope::File,
                CaFileProblem::Unreadable,
                "`http.tls.ca_file` can't be used: the file can't be read",
            ),
            (
                Scope::File,
                CaFileProblem::TooLarge,
                "`http.tls.ca_file` can't be used: the file is larger than 1 MiB",
            ),
            (
                Scope::File,
                CaFileProblem::NoCertificates,
                "`http.tls.ca_file` can't be used: the file holds no PEM certificate",
            ),
            (
                Scope::File,
                CaFileProblem::BadCertificate,
                "`http.tls.ca_file` can't be used: the file holds a certificate that can't be used",
            ),
            (
                Scope::Scenario(3),
                CaFileProblem::NotFound,
                "`scenarios[3].http.tls.ca_file` can't be used: the file doesn't exist",
            ),
            (
                Scope::Scenario(3),
                CaFileProblem::Unreadable,
                "`scenarios[3].http.tls.ca_file` can't be used: the file can't be read",
            ),
            (
                Scope::Scenario(3),
                CaFileProblem::TooLarge,
                "`scenarios[3].http.tls.ca_file` can't be used: the file is larger than 1 MiB",
            ),
            (
                Scope::Scenario(3),
                CaFileProblem::NoCertificates,
                "`scenarios[3].http.tls.ca_file` can't be used: the file holds no PEM certificate",
            ),
            (
                Scope::Scenario(3),
                CaFileProblem::BadCertificate,
                "`scenarios[3].http.tls.ca_file` can't be used: the file holds a certificate that can't be used",
            ),
        ];
        for (at, problem, text) in cases {
            let error = BuildError::CaFile { at, problem };
            assert_eq!(error.to_string(), text, "{at:?} {problem:?}");
        }
        assert_eq!(
            BuildError::NoTrustedRoots.to_string(),
            "no trusted root certificates could be loaded from the system"
        );
    }

    #[test]
    fn an_outcome_at_or_after_the_deadline_is_a_timeout() {
        let ok = || {
            Ok(HttpResponse {
                status: 200,
                version: WireVersion::Http11,
                headers: vec![],
                body: b"done".to_vec(),
                truncated: false,
                encoded: false,
            })
        };
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        let body = FailureStage::Body;
        let headers = FailureStage::Headers;
        let protocol = failure(FailureKind::Protocol, body);
        assert_eq!(settle(ok(), later, now, body), ok(), "ok before");
        assert_eq!(
            settle(Err(protocol), later, now, body),
            Err(protocol),
            "err before"
        );
        assert_eq!(settle(ok(), now, now, body), Err(timeout(body)), "ok at");
        assert_eq!(
            settle(Err(protocol), now, now, body),
            Err(timeout(body)),
            "err at"
        );
        assert_eq!(
            settle(ok(), now, later, headers),
            Err(timeout(headers)),
            "ok after, in the stage given"
        );
        assert_eq!(
            settle(Err(protocol), now, later, headers),
            Err(timeout(body)),
            "err after, in the error's own stage"
        );
        let connect = failure(FailureKind::Connect, FailureStage::Connect);
        assert_eq!(
            settle(Err(connect), now, later, headers),
            Err(timeout(FailureStage::Connect)),
            "a connect failure after, in connect"
        );
    }

    /// The plan's checks keep these out of a plan, but settings and limits
    /// built by hand, as a lone executor's are, are held to the caps too.
    #[test]
    fn the_body_and_jar_limits_are_held_to_the_plan_caps() {
        let size = |bytes| HttpSettings {
            max_response_size: ByteSize(bytes),
            ..HttpSettings::default()
        };
        let cap = MAX_RESPONSE_SIZE.0;
        for (bytes, kept) in [(cap + 1, cap), (u64::MAX, cap), (cap, cap), (1, 1)] {
            assert_eq!(body_limit(&size(bytes)), kept, "{bytes}");
        }
        let cookies = |max_cookies| ResourceLimits {
            max_cookies,
            ..ResourceLimits::default()
        };
        let settings = HttpSettings::default();
        for (max, held) in [
            (MAX_COOKIES + 1, MAX_COOKIES),
            (u32::MAX, MAX_COOKIES),
            (MAX_COOKIES, MAX_COOKIES),
            (1, 1),
        ] {
            let jar = jar_limit(&settings, &cookies(max));
            assert_eq!(jar, NonZeroU32::new(held), "{max}");
        }
        assert_eq!(jar_limit(&settings, &cookies(0)), None);

        let executor = Executor::with_roots(
            &size(cap + 1),
            &cookies(MAX_COOKIES + 1),
            Path::new("."),
            RootCertStore::empty(),
        )
        .unwrap();
        assert_eq!(executor.limit, cap);
        assert_eq!(executor.cookies, NonZeroU32::new(MAX_COOKIES));
    }

    #[test]
    fn an_empty_jar_leaves_the_requests_own_cookies_as_written() {
        let mut jar = Jar::new(NonZeroU32::new(8).unwrap());
        let request = get(
            "http://h.test/".to_owned(),
            &[("Cookie", "a=1"), ("Cookie", "b=2")],
        );
        // A deadline an hour off, which preparing never reaches.
        let far_off = within(Duration::from_secs(3600));
        let prepared = ready(&request, Some(&mut jar), far_off, false).unwrap();
        let values: Vec<&[u8]> = prepared
            .headers
            .get_all(COOKIE)
            .iter()
            .map(HeaderValue::as_bytes)
            .collect();
        assert_eq!(values, [b"a=1".as_slice(), b"b=2".as_slice()]);
    }

    /// A request that fails its own checks says so, even when its deadline
    /// passed while it was prepared: the deadline is checked only once
    /// preparing is done. Here the deadline is up before `ready` starts,
    /// which no timing through `send` can promise.
    #[test]
    fn a_failed_check_wins_over_a_deadline_that_passed_in_prepare() {
        let passed = crate::clock::now();
        let failed = |request: &HttpRequest| match ready(request, None, passed, false) {
            Ok(_) => panic!("the request should fail"),
            Err(failure) => (failure.kind, failure.stage, failure.message),
        };
        // A request that passes its checks fails on the deadline.
        let fine = get("http://h.test/".to_owned(), &[]);
        assert_eq!(
            failed(&fine),
            (
                FailureKind::Timeout,
                FailureStage::Prepare,
                text::HOP_TIMED_OUT
            )
        );
        // The JSON body's NaN is found only as it is encoded.
        let mut late = get("http://h.test/".to_owned(), &[]);
        late.method = "POST".parse().unwrap();
        late.body = Some(HttpBody::Json(JsonValue::Array(vec![
            JsonValue::String("x".to_owned()),
            JsonValue::Number(JsonNumber::Float(f64::NAN)),
        ])));
        assert_eq!(
            failed(&late),
            (
                FailureKind::InvalidRequest,
                FailureStage::Prepare,
                text::JSON_NOT_FINITE
            )
        );
        // The URL's scheme is checked first.
        let ftp = get("ftp://h.test/".to_owned(), &[]);
        assert_eq!(
            failed(&ftp),
            (
                FailureKind::InvalidRequest,
                FailureStage::Prepare,
                text::URL_UNSUPPORTED_SCHEME
            )
        );
    }

    /// A lookup that fails fails the hop as `dns` at connect, before any
    /// connection or time to headers exists. A test through the public
    /// executor can't cause it, because it needs the private resolver hook.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_lookup_fails_the_hop_as_dns() {
        let executor = resolving(Arc::new(|_, _| {
            Box::pin(async { Err(std::io::Error::other("no such host")) })
        }));
        let mut session = executor.new_session();
        let request = get("http://missing.vush.test/".to_owned(), &[]);
        let hop = executor
            .send(&mut session, &request, within(NAMED_TIMEOUT))
            .await;
        assert_eq!(
            hop.outcome.as_ref().unwrap_err(),
            &Failure {
                kind: FailureKind::Dns,
                stage: FailureStage::Connect,
                message: "the host name didn't resolve",
            }
        );
        assert_eq!(hop.connection, None);
        assert_eq!(hop.timing.setup, None);
        assert_eq!(hop.timing.to_headers, None);
    }

    /// A named host's connection setup includes its lookup time.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_named_host_times_its_lookup() {
        let port = cookie_server(|_| vec![]).await;
        let executor = named();
        let mut session = executor.new_session();
        let request = get(format!("http://api.vush.test:{port}/"), &[]);
        let hop = executor
            .send(&mut session, &request, within(NAMED_TIMEOUT))
            .await;
        hop.outcome.as_ref().expect("the hop should succeed");
        let setup = hop.timing.setup.expect("a new connection");
        assert!(setup.dns.is_some());
    }

    /// A pooled `http2` executor whose first lookup never ends and whose
    /// later lookups all fail at once, with the count of lookups started.
    /// Its connector gives up on a connect after `limit`.
    fn flaky_http2(limit: Duration) -> (Executor, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let lookups = calls.clone();
        let resolver: Resolver = Arc::new(move |_, _| {
            let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
            Box::pin(async move {
                if first {
                    std::future::pending().await
                } else {
                    Err(std::io::Error::other("no such host"))
                }
            })
        });
        let tls = client_config(
            Verification::Roots(RootCertStore::empty()),
            HttpVersion::Http2,
        );
        let connector = Connector::with_resolver(tls, HttpVersion::Http2, limit, resolver);
        let executor = Executor::from_parts(
            Transport::Pooled(new_pool(connector, HttpVersion::Http2)),
            1_048_576,
            NonZeroU32::new(64),
            false,
        );
        (executor, lookups)
    }

    /// Moves a frozen clock to the connect's `limit`, once the connect, on a
    /// task of its own, has started its first lookup, and so its limit. It
    /// checks that `hop` still waits 1 ms before, once the connect's task
    /// has had 10 turns to fail early.
    async fn expire_the_connect<F: Future + Unpin>(
        hop: &mut F,
        lookups: &AtomicUsize,
        limit: Duration,
    ) {
        while lookups.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        let tick = Duration::from_millis(1);
        tokio::time::advance(limit - tick).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(poll_once(hop).await.is_pending(), "the hop ended early");
        tokio::time::advance(tick).await;
    }

    /// The waiting hop is woken when the shared connect fails, but it isn't
    /// polled until after a later connect for the same origin has failed
    /// too. It still reports the connect it waited on. The test runs on one
    /// thread, so the waiting hop joins the connect before it can time out,
    /// and the clock is frozen, so the connect fails at its limit only once
    /// both hops wait on it.
    #[tokio::test(start_paused = true)]
    async fn a_later_failure_doesnt_replace_the_one_a_hop_waited_on() {
        let _frozen = Frozen::new();
        let limit = Duration::from_millis(100);
        let (executor, lookups) = flaky_http2(limit);
        let request = get("http://flaky.vush.test/".to_owned(), &[]);
        let (mut s1, mut s2, mut s3) = (
            executor.new_session(),
            executor.new_session(),
            executor.new_session(),
        );
        // Its connect waits on the lookup that never ends.
        let mut connecting = Box::pin(executor.send(&mut s1, &request, within(NAMED_TIMEOUT)));
        assert!(poll_once(&mut connecting).await.is_pending());
        // It waits on the origin's connect in progress, which `connecting`
        // started.
        let mut waiting = Box::pin(executor.send(&mut s2, &request, within(NAMED_TIMEOUT)));
        assert!(poll_once(&mut waiting).await.is_pending());

        expire_the_connect(&mut connecting, &lookups, limit).await;
        let first = connecting.await;
        let timed_out = Failure {
            kind: FailureKind::Timeout,
            stage: FailureStage::Connect,
            message: "the connection took too long",
        };
        assert_eq!(first.outcome.as_ref().unwrap_err(), &timed_out);
        assert_eq!(first.connection, None);

        // That connect has failed, so this hop starts one of its own, and
        // its lookup fails at once.
        let later = executor
            .send(&mut s3, &request, within(NAMED_TIMEOUT))
            .await;
        assert_eq!(
            later.outcome.as_ref().unwrap_err(),
            &Failure {
                kind: FailureKind::Dns,
                stage: FailureStage::Connect,
                message: "the host name didn't resolve",
            }
        );

        let waited = waiting.await;
        assert_eq!(waited.outcome.as_ref().unwrap_err(), &timed_out);
        assert_eq!(waited.connection, None);
    }

    /// The connect runs on a task of its own, so dropping the hop that
    /// started it leaves it running. The hop waiting on it gets its failure,
    /// and a later hop's own connect fails as `dns`. The test runs on one
    /// thread, so the waiting hop joins the connect before it can time out,
    /// and the clock is frozen, so the connect fails at its limit only once
    /// the first hop is gone.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_hops_connect_still_gives_its_waiter_its_failure() {
        let _frozen = Frozen::new();
        let limit = Duration::from_millis(100);
        let (executor, lookups) = flaky_http2(limit);
        let request = get("http://flaky.vush.test/".to_owned(), &[]);
        let (mut s1, mut s2, mut s3) = (
            executor.new_session(),
            executor.new_session(),
            executor.new_session(),
        );
        let mut connecting = Box::pin(executor.send(&mut s1, &request, within(NAMED_TIMEOUT)));
        assert!(poll_once(&mut connecting).await.is_pending());
        let mut waiting = Box::pin(executor.send(&mut s2, &request, within(NAMED_TIMEOUT)));
        assert!(poll_once(&mut waiting).await.is_pending());
        drop(connecting);

        expire_the_connect(&mut waiting, &lookups, limit).await;
        let waited = waiting.await;
        assert_eq!(
            waited.outcome.as_ref().unwrap_err(),
            &Failure {
                kind: FailureKind::Timeout,
                stage: FailureStage::Connect,
                message: "the connection took too long",
            }
        );
        assert_eq!(waited.connection, None);

        let later = executor
            .send(&mut s3, &request, within(NAMED_TIMEOUT))
            .await;
        assert_eq!(
            later.outcome.as_ref().unwrap_err(),
            &Failure {
                kind: FailureKind::Dns,
                stage: FailureStage::Connect,
                message: "the host name didn't resolve",
            }
        );
    }

    /// A body whose frames are all there: each poll gives the next of
    /// `frames` at once, as data, and counts itself in `polls`.
    struct AllThere {
        frames: std::vec::IntoIter<Bytes>,
        polls: Arc<AtomicUsize>,
    }

    impl hyper::body::Body for AllThere {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, Infallible>>> {
            self.polls.fetch_add(1, Ordering::Relaxed);
            Poll::Ready(
                self.frames
                    .next()
                    .map(|data| Ok(hyper::body::Frame::data(data))),
            )
        }
    }

    /// Reads a `200` whose body is `frames`, all there, labelled
    /// `content-encoding: gzip` when `gzip`, with `executor`'s
    /// `read_response`, polling it until it ends. Gives how many times each
    /// poll polled the body, and the outcome.
    async fn read_all_there(
        executor: &Executor,
        gzip: bool,
        frames: Vec<Bytes>,
    ) -> (Vec<usize>, Result<HttpResponse, Failure>) {
        let polls = Arc::new(AtomicUsize::new(0));
        let mut head = Response::builder();
        if gzip {
            head = head.header(http::header::CONTENT_ENCODING, "gzip");
        }
        let body = AllThere {
            frames: frames.into_iter(),
            polls: polls.clone(),
        };
        let mut progress = Progress::new();
        let reading = executor.read_response(head.body(body).unwrap(), &mut progress, None);
        let mut reading = std::pin::pin!(reading);
        let mut per_poll = Vec::new();
        loop {
            let before = polls.load(Ordering::Relaxed);
            let polled = poll_once(&mut reading).await;
            per_poll.push(polls.load(Ordering::Relaxed) - before);
            if let Poll::Ready(outcome) = polled {
                return (per_poll, outcome);
            }
        }
    }

    /// Ruling R113. A frame already there comes back ready, so without a
    /// bound a body whose frames are all there is read in one poll, and the
    /// hop's deadline, checked only when the hop waits, waits for it. The
    /// reader yields after every [`FRAMES_PER_POLL`] frames instead: a body
    /// kept whole, one past its limit, one of empty frames, and a gzip body
    /// past its limit, where decoding has stopped, each take a poll per 16
    /// frames at most. The body is finite, so a reader that never yields
    /// fails here rather than hangs.
    #[tokio::test]
    async fn a_body_whose_frames_are_all_there_is_read_16_frames_a_poll() {
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gzip, &[0; 65_536]).unwrap();
        let gzipped = Bytes::from(gzip.finish().unwrap());
        let kib = Bytes::from_static(&[b'a'; 1024]);
        let mut past_the_cut = vec![gzipped];
        past_the_cut.extend(vec![kib.clone(); 99]);
        let cases = [
            (
                "kept",
                1_048_576,
                false,
                vec![kib.clone(); 100],
                102_400,
                false,
            ),
            ("past the limit", 10, false, vec![kib; 100], 10, true),
            ("empty", 1_048_576, false, vec![Bytes::new(); 100], 0, false),
            ("gzip past the limit", 1024, true, past_the_cut, 1024, true),
        ];
        for (name, limit, gzip, frames, kept, truncated) in cases {
            let executor = Executor {
                limit,
                decompress: gzip,
                ..named()
            };
            let polled = frames.len() + 1;
            let (per_poll, outcome) = read_all_there(&executor, gzip, frames).await;
            let response = outcome.unwrap_or_else(|failure| panic!("{name}: {failure:?}"));
            assert_eq!(response.body.len(), kept, "{name}");
            assert_eq!(response.truncated, truncated, "{name}");
            // Every frame, then the body's end, was polled once.
            assert_eq!(per_poll.iter().sum::<usize>(), polled, "{name}");
            assert!(
                per_poll.iter().all(|&polls| polls <= FRAMES_PER_POLL),
                "{name}: {per_poll:?}"
            );
        }
    }
}
