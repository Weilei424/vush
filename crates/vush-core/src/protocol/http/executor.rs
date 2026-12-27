//! The trait an HTTP executor implements.

use std::time::Instant;

use crate::protocol::Failure;
use crate::protocol::http::{HttpHop, HttpRequest, HttpResponse};

/// Sends HTTP requests for core, one hop at a time. `vush-http` implements it.
///
/// Core calls executors through generics (`E: HttpExecutor`). The trait is not
/// dyn-compatible, and that is intended. It has no constructor, because
/// `vush-http` builds each executor from the plan's settings (response-size
/// limit, HTTP version, TLS, cookies, pool scope), so everything that reads
/// `tls.ca_file` or builds pools stays out of core. It doesn't require `Debug`
/// on [`Session`](HttpExecutor::Session), so core can't print one.
///
/// Every executor follows this contract:
///
/// 1. **One hop per call.** `send` hands at most one request to a
///    connection. A hop that fails in `prepare` or `connect` hands none and
///    sends nothing. One that fails in a later stage handed its request over,
///    and may or may not have sent it: it normally reached the wire, but a
///    connection that fails right after can lose it, and one that finds the
///    hop gone before it starts the request drops it unsent. Such a hop
///    counts as maybe sent, an over-count, never an under-count. `send`
///    never follows a redirect and never retries.
/// 2. **Finite time.** `deadline` is an instant on the caller's clock: the
///    clock of the [`Timer`](crate::runner::Timer) core runs the executor
///    with, so the executor and that timer read one clock. `send` uses the
///    deadline as it is, and never adds a time of its own to a reading of its
///    own, except to cap the hop at
///    [`MAX_DURATION`](crate::plan::MAX_DURATION) after its start, which no
///    attempt's timeout exceeds: a later deadline may act as that cap. The
///    whole hop ends by the deadline: preparing the request, connecting,
///    sending, the response head and the body. The body is read to the end by
///    the deadline, whatever its length. A hop that runs out of time ends with
///    a `timeout` failure. The checks that take no time come before the
///    deadline's: a `send` with another executor's session fails with
///    `invalid_request` in `prepare` and sends nothing, whatever its deadline
///    (see point 6). Otherwise a `send` called at or past its deadline fails
///    with `timeout` in `prepare` before preparing, and sends nothing. Only
///    preparing can run past the deadline, because it is synchronous and can't
///    be cut short: a hop whose preparation reached the deadline fails with
///    `timeout` in `prepare` as soon as it is done, without sending anything.
///    A request that fails its checks while preparing is the exception: it
///    fails with `invalid_request` in `prepare`, however long the checks took,
///    because core never retries `invalid_request` but may retry a `timeout`.
///    Every hop has a finite deadline: core sets one even when an attempt's
///    timeout can't be added to the clock's [`Instant`] (see
///    [`run_attempt`](crate::runner::run_attempt)).
/// 3. **No panics on input.** Nothing a server or the network does, and
///    nothing in a request (for example a header value holding `\r\n`), makes
///    `send` or `follow` panic. Every problem comes back as a [`Failure`].
///    Neither walks a JSON body more than
///    [`MAX_JSON_DEPTH`](crate::protocol::MAX_JSON_DEPTH) levels deep:
///    `send` refuses a deeper one as `invalid_request` in `prepare`, and
///    `follow` refuses to keep one on a redirect as `invalid_redirect`.
///    Dropping a value still walks all its levels, so callers must bound the
///    bodies they build, or the stack can overflow wherever one drops.
/// 4. **Cancel by drop.** Dropping the future cancels the hop, and the
///    executor and the session stay usable. What the hop had already stored
///    in the session stays, such as the cookies of a head that had arrived.
/// 5. **No per-user state in the executor.** Cookies and anything else per
///    user live in the session. `send` stores every `Set-Cookie` from the
///    response in the session, including on a `3xx`. Under `cookies: false`,
///    the session keeps none, and it never holds more than `max_cookies`.
///    A `TRACE` request never carries the session's cookies, as RFC 9110
///    §9.3.8 asks, though its response's `Set-Cookie` is stored.
/// 6. **Sessions.** `new_session` makes the state for one user or one hook
///    run. A copy made with `clone` has its own cookies, while a pool held for
///    `pool: vu` may be shared between copies. Core relies on this for
///    `reset_each_iteration`, by restoring a copy taken after `vu_setup`. A
///    session must only be used with the executor that made it, because under
///    `pool: vu` it holds connections built with that executor's settings. An
///    executor refuses another executor's session: `send` fails with
///    `invalid_request` in `prepare` and sends nothing.
/// 7. **`follow` is pure.** It does no I/O and takes no session. It returns
///    `Ok(Some(next))` when the response is a redirect it follows, `Ok(None)`
///    when it isn't one, and `Err` with kind `invalid_redirect` and stage
///    `prepare` when it is a redirect that can't be followed; core then ends
///    the attempt with that failure. A `3xx` without a `Location`, such as a
///    `304`, isn't a redirect to follow, so it gives `Ok(None)`. The `next`
///    request has an `Absolute` URL and an empty `query`. `follow` owns the
///    HTTP redirect rules: resolving `Location` against the request URL,
///    switching the method to `GET` and dropping the body where HTTP says so,
///    and dropping credentials when the origin changes. It never counts
///    redirects, because core does. When `http.redirects` is 1 or more and a
///    chain needs more redirects than that, core ends the attempt with
///    `too_many_redirects` in `prepare`. With `redirects: 0` nothing is
///    followed: a `3xx` is the attempt's response.
/// 8. **Safe text.** Failures carry fixed messages only. A failure's message
///    never contains a URL, a header value, body bytes or library error text.
pub trait HttpExecutor: Send + Sync + 'static {
    /// One user's protocol state: cookies, and the user's own pool under
    /// `pool: vu`.
    ///
    /// Cloning a session copies its cookies, so the copy changes
    /// independently. A `pool: vu` pool may be shared between copies.
    type Session: Clone + Send + 'static;

    /// Makes the state for one user or one hook run (contract point 6).
    fn new_session(&self) -> Self::Session;

    /// Sends one request and returns its hop (contract points 1 to 5 and 8).
    /// `deadline` is when the hop must end, on the caller's clock (contract
    /// point 2).
    ///
    /// An implementation may write `async fn send(&self, …) -> HttpHop`, as
    /// the test fake does. The future must still be `Send`.
    fn send(
        &self,
        session: &mut Self::Session,
        request: &HttpRequest,
        deadline: Instant,
    ) -> impl Future<Output = HttpHop> + Send;

    /// Decides whether `response` is a redirect, and what to send next
    /// (contract points 3, 7 and 8). Pure: no I/O, no session, no counting.
    /// On `Err`, core ends the attempt with
    /// [`AttemptRecord::end_with`](crate::protocol::AttemptRecord::end_with).
    fn follow(
        &self,
        request: &HttpRequest,
        response: &HttpResponse,
    ) -> Result<Option<HttpRequest>, Failure>;
}
