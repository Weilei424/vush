//! Checking and encoding a request before it is sent.

use bytes::Bytes;
use http::header::{AUTHORIZATION, COOKIE, HOST, PROXY_AUTHORIZATION};
use http::uri::Authority;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Uri};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use url::Url;
use vush_core::plan::{
    MAX_REQUEST_HEADERS, expects_100_continue, has_http_scheme_prefix, is_host_and_port,
};
use vush_core::protocol::http::{HttpBody, HttpRequest, RequestUrl};
use vush_core::protocol::{Failure, FailureKind, FailureStage, Unencodable};

use crate::cookie::Target;
use crate::text;

/// The `User-Agent` sent unless the request sets its own.
pub(crate) const USER_AGENT: &str = concat!("vush/", env!("CARGO_PKG_VERSION"));

/// The `Accept-Encoding` sent under `decompress` unless the request sets its
/// own.
pub(crate) const ACCEPT_ENCODING: &str = "gzip, br";

/// Header names a request can't set, in lowercase. The executor owns framing.
pub(crate) const FORBIDDEN: [&str; 7] = [
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "proxy-connection",
    "upgrade",
    "te",
];

/// Every byte except `A-Z a-z 0-9 - . _ ~` is percent-encoded in a query.
const QUERY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// A request that passed every check, ready for the wire.
pub(crate) struct Prepared {
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,
    pub body: Bytes,
    /// What the jar matches against: the URL that is sent.
    pub target: Target,
}

fn invalid(message: &'static str) -> Failure {
    Failure {
        kind: FailureKind::InvalidRequest,
        stage: FailureStage::Prepare,
        message,
    }
}

fn too_many() -> Failure {
    invalid(text::TOO_MANY_HEADERS)
}

fn parse(text: &str) -> Result<Url, Failure> {
    Url::parse(text).map_err(|_| invalid(text::URL_UNPARSABLE))
}

/// `text`, when it starts with `http://` or `https://` in any letter case.
fn http_only(text: &str) -> Result<&str, Failure> {
    if has_http_scheme_prefix(text) {
        Ok(text)
    } else {
        Err(invalid(text::URL_UNSUPPORTED_SCHEME))
    }
}

/// `text`, an `http://` or `https://` URL that [`http_only`] passed, unless
/// its authority is empty as the URL parser reads it. For these schemes the
/// parser skips every `/` and `\` after the scheme and reads the next
/// segment as the host, and it drops every tab, LF and CR first. So
/// `http:///evil.com/x`, or `http://${env.HOST}/evil.com/x` with an empty
/// `env.HOST`, would go to `evil.com`, a host the template never named, with
/// the request's headers. The check after parsing can't see this, because by
/// then the parser has found a host. The authority is empty when nothing but
/// tabs, LFs and CRs follows the `://`, or when the first other character is
/// `/`, `\`, `?` or `#`.
fn named_host(text: &str) -> Result<&str, Failure> {
    let (_, rest) = text
        .split_once("://")
        .expect("http_only passed the text, so it holds `://`");
    match rest.chars().find(|c| !matches!(c, '\t' | '\n' | '\r')) {
        None | Some('/' | '\\' | '?' | '#') => Err(invalid(text::URL_NO_HOST)),
        Some(_) => Ok(text),
    }
}

/// `url` as the `http::Uri` that goes on the wire, or `None` when that type
/// can't hold it, as when it is longer than its 65,534-byte limit
/// ([`URL_MAX_BYTES`]). `prepare` and `follow` both check a URL through it.
pub(crate) fn wire_uri(url: &Url) -> Option<Uri> {
    url.as_str().parse().ok()
}

/// The most bytes a URL as sent may hold: 65,534, the most an `http::Uri`
/// holds, which [`wire_uri`] checks.
const URL_MAX_BYTES: usize = 65_534;

/// Whether `url`, whose URI is `uri`, still fits in [`URL_MAX_BYTES`] with
/// the `Host` value `host` as its authority, in place of its own host and
/// port. `host` counts as it is sent, without its outer spaces and tabs.
/// `prepare` checks a request's `Host` through it, and `follow` the `Host`
/// a same-origin redirect keeps, so a target too long with it fails as an
/// invalid redirect, not as the next request.
///
/// Under HTTP/2, `client::h2::h2_request` sends a request's `Host` as its
/// authority, keeping the URL's scheme, path and query, and the length
/// checked is that URI's. With no user name or password and no fragment,
/// the URL is its scheme, `://`, its authority, path and query, so the
/// length is the URL's, less its authority's, plus the `Host`'s. A `Host`
/// no longer than the URL's authority gives no more than the URL's own
/// length.
pub(crate) fn fits_with_host(url: &Url, uri: &Uri, host: &str) -> bool {
    let own = uri
        .authority()
        .map_or(0, |authority| authority.as_str().len());
    url.as_str().len() - own + trim_ows(host).len() <= URL_MAX_BYTES
}

/// The URL that is sent: joined or parsed, checked, without its fragment, and
/// with the query pairs appended. The URL, or the base it is joined to, must
/// start with `http://` or `https://` in any letter case, as the plan asks of
/// a literal one, before it is parsed: the parser would read a spelling such
/// as `https:host`, `http:/host` or one with leading spaces as an `http` or
/// `https` URL. Its authority can't be empty either, as [`named_host`] says.
pub(crate) fn request_url(request: &HttpRequest) -> Result<Url, Failure> {
    let mut url = match &request.url {
        RequestUrl::Absolute(text) => parse(named_host(http_only(text)?)?)?,
        RequestUrl::Joined { base, path } => {
            let base = parse(named_host(http_only(base)?)?)?;
            if base.query().is_some() || base.fragment().is_some() {
                return Err(invalid(text::BASE_URL_QUERY_OR_FRAGMENT));
            }
            if path.is_empty() {
                base
            } else {
                let joined = format!(
                    "{}/{}",
                    base.as_str().trim_end_matches('/'),
                    path.trim_start_matches(['/', '\\'])
                );
                parse(&joined)?
            }
        }
    };
    if url.host_str().is_none_or(str::is_empty) {
        return Err(invalid(text::URL_NO_HOST));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(text::URL_CREDENTIALS));
    }
    url.set_fragment(None);
    if !request.query.is_empty() {
        let mut query = url.query().unwrap_or("").to_owned();
        for (name, value) in &request.query {
            if !query.is_empty() {
                query.push('&');
            }
            query.extend(utf8_percent_encode(name, QUERY));
            query.push('=');
            query.extend(utf8_percent_encode(value, QUERY));
        }
        url.set_query(Some(&query));
    }
    Ok(url)
}

/// `value` without its leading and trailing spaces and tabs. RFC 9110 §5.5
/// says they aren't part of a field value, so an HTTP/1.1 recipient sees the
/// same value either way, and RFC 9113 §8.2.1 forbids them in an HTTP/2 one.
/// Inner ones stay, and a value of only spaces and tabs becomes empty.
fn trim_ows(value: &str) -> &str {
    value.trim_matches([' ', '\t'])
}

/// Checks a request's `Host` value, `value`, already trimmed of outer
/// spaces and tabs, against `headers`, the headers the request set before
/// it. A request holds at most one `Host`, and its value is a host with an
/// optional port: exactly the values that pass `vush_core`'s
/// [`is_host_and_port`], which `vush validate` checks a literal `Host` with
/// too. That is a name, an IPv4 address, or an IPv6 address in brackets,
/// then nothing or `:` and a port of at most 65,535. It holds no `@`, so no
/// user name or password, and no `%`. A value must also parse as an
/// `http::uri::Authority`, so `client::h2::h2_request` can always build the
/// request's URI from it; every value the grammar passes does (see the
/// tests). Under HTTP/2 the value becomes the request's `:authority`, so
/// this holds on every version, and a request behaves the same whichever
/// ALPN picks.
fn check_host(headers: &HeaderMap, value: &str) -> Result<(), Failure> {
    if headers.contains_key(HOST) {
        return Err(invalid(text::HOST_REPEATED));
    }
    if !is_host_and_port(value) || Authority::try_from(value).is_err() {
        return Err(invalid(text::HOST_INVALID));
    }
    Ok(())
}

/// Whether `name` carries credentials or cookies: `Authorization`,
/// `Proxy-Authorization` or `Cookie`. A `HeaderName` is lowercase, so any
/// letter case matches. RFC 9110 §9.3.8 says a client must not send them in
/// a `TRACE` request, and their values are marked sensitive.
fn is_credential(name: &HeaderName) -> bool {
    [AUTHORIZATION, PROXY_AUTHORIZATION, COOKIE].contains(name)
}

/// Checks `request` and encodes it. Nothing is sent.
///
/// A `TRACE` request can't set `Authorization`, `Proxy-Authorization` or
/// `Cookie`, in any letter case, or have a body, as RFC 9110 §9.3.8 asks.
/// `vush validate` checks the same rules.
///
/// A JSON body nested deeper than [`MAX_JSON_DEPTH`] levels is invalid. Its
/// encoding stops at the limit, so no body makes it recurse past that.
///
/// A request whose encoded body is empty can't set an `Expect` value that
/// holds a `100-continue` expectation, in any letter case of the name, as
/// RFC 9110 §10.1.1 asks. `vush validate` checks a literal value against a
/// body known to be empty, and this checks the rest, such as a value or a
/// body from a variable.
///
/// The values of `Authorization`, `Proxy-Authorization` and `Cookie` are
/// marked sensitive. Under HTTP/2, h2 then sends each as a never-indexed
/// literal (RFC 7541 §7.1.3), so it never enters the connection's header
/// compression table, which every user of a shared pool writes through. h2
/// keeps `Authorization` and `Cookie` out by name, but not
/// `Proxy-Authorization`. HTTP/1.1 ignores the mark.
///
/// [`MAX_JSON_DEPTH`]: vush_core::protocol::MAX_JSON_DEPTH
pub(crate) fn prepare(request: &HttpRequest) -> Result<Prepared, Failure> {
    let url = request_url(request)?;
    if request.method.as_str() == "CONNECT" {
        return Err(invalid(text::CONNECT_METHOD));
    }
    let method = Method::from_bytes(request.method.as_str().as_bytes())
        .map_err(|_| invalid(text::METHOD_INVALID))?;
    let trace = method == Method::TRACE;

    let mut headers = HeaderMap::new();
    let mut host = None;
    for (name, value) in &request.headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| invalid(text::HEADER_NAME_INVALID))?;
        if FORBIDDEN.contains(&name.as_str()) {
            return Err(invalid(text::HEADER_FORBIDDEN));
        }
        let credential = is_credential(&name);
        if trace && credential {
            return Err(invalid(text::TRACE_CREDENTIALS));
        }
        let trimmed = trim_ows(value);
        // `from_bytes` refuses 0x00-0x1F except tab, and 0x7F.
        let mut value = HeaderValue::from_bytes(trimmed.as_bytes())
            .map_err(|_| invalid(text::HEADER_VALUE_CONTROL))?;
        value.set_sensitive(credential);
        if name == HOST {
            check_host(&headers, trimmed)?;
            host = Some(trimmed);
        }
        // The pool's `client::h1::shape` adds `Host`, and hyper adds
        // `Content-Length`, with calls that panic if the map would have to
        // grow past its largest size. The cap keeps every request far below
        // that, even when names collide in the map's hash.
        if headers.keys_len() == MAX_REQUEST_HEADERS && !headers.contains_key(&name) {
            return Err(too_many());
        }
        headers.try_append(name, value).map_err(|_| too_many())?;
    }
    if trace && request.body.is_some() {
        return Err(invalid(text::TRACE_BODY));
    }
    let (body, content_type) = match &request.body {
        None => (Vec::new(), None),
        Some(HttpBody::Json(value)) => {
            let mut out = String::new();
            value.write_compact(&mut out).map_err(|problem| {
                invalid(match problem {
                    Unencodable::NonFinite => text::JSON_NOT_FINITE,
                    Unencodable::TooDeep => text::JSON_TOO_DEEP,
                })
            })?;
            (out.into_bytes(), Some("application/json"))
        }
        Some(HttpBody::Text(text)) => (text.as_bytes().to_vec(), Some("text/plain; charset=utf-8")),
        Some(HttpBody::Form(fields)) => (
            url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(fields)
                .finish()
                .into_bytes(),
            Some("application/x-www-form-urlencoded"),
        ),
    };
    let expects_continue = |(name, value): &(String, String)| {
        name.eq_ignore_ascii_case("expect") && expects_100_continue(value)
    };
    if body.is_empty() && request.headers.iter().any(expects_continue) {
        return Err(invalid(text::EXPECT_WITHOUT_BODY));
    }
    if let Some(content_type) = content_type
        && !headers.contains_key(http::header::CONTENT_TYPE)
    {
        headers
            .try_insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_static(content_type),
            )
            .map_err(|_| too_many())?;
    }
    if !headers.contains_key(http::header::USER_AGENT) {
        headers
            .try_insert(
                http::header::USER_AGENT,
                HeaderValue::from_static(USER_AGENT),
            )
            .map_err(|_| too_many())?;
    }

    let uri = wire_uri(&url).ok_or_else(|| invalid(text::URL_UNPARSABLE))?;
    // A `Host` is the URI's authority under HTTP/2, so the URL must fit with
    // it too. This holds on every version, so a request behaves the same
    // whichever ALPN picks.
    if host.is_some_and(|host| !fits_with_host(&url, &uri, host)) {
        return Err(invalid(text::URL_UNPARSABLE));
    }
    Ok(Prepared {
        method,
        uri,
        headers,
        body: Bytes::from(body),
        target: Target::of(&url),
    })
}

/// Adds the jar's `pairs` to `prepared` as one `Cookie` header: the
/// request's own values in their order, then `pairs`, joined with `; `. The
/// jar's header is added by Vush, so it never counts toward the cap on the
/// request's own header names. Its value is marked sensitive, as `prepare`
/// marks the request's own, so under HTTP/2 it never enters a connection's
/// header compression table.
pub(crate) fn add_cookies(prepared: &mut Prepared, pairs: &[u8]) -> Result<(), Failure> {
    let headers = &mut prepared.headers;
    let mut merged = Vec::new();
    for own in headers.get_all(http::header::COOKIE) {
        merged.extend_from_slice(own.as_bytes());
        merged.extend_from_slice(b"; ");
    }
    merged.extend_from_slice(pairs);
    // Both halves are valid header bytes, since the jar keeps no control
    // character, so this can't fail on any input that reaches it.
    let mut merged =
        HeaderValue::from_bytes(&merged).map_err(|_| invalid(text::HEADER_VALUE_CONTROL))?;
    merged.set_sensitive(true);
    headers
        .try_insert(http::header::COOKIE, merged)
        .map_err(|_| too_many())?;
    Ok(())
}

/// Adds `Accept-Encoding: gzip, br` to `prepared` unless the request set its
/// own, which is then sent as written. It is added by Vush, so it never
/// counts toward the cap on the request's own header names.
pub(crate) fn add_accept_encoding(prepared: &mut Prepared) {
    let headers = &mut prepared.headers;
    if !headers.contains_key(http::header::ACCEPT_ENCODING) {
        // The map holds at most 259 names here, far fewer than it can, so
        // this can't fail. If it did, the request would go without one.
        let _ = headers.try_insert(
            http::header::ACCEPT_ENCODING,
            HeaderValue::from_static(ACCEPT_ENCODING),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;
    use vush_core::plan::{JsonNumber, MAX_HEADER_NAME_BYTES};
    use vush_core::protocol::JsonValue;

    const TOKEN: &str =
        "!#$%&'*+-.^_`|~0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    }

    fn request(url: RequestUrl) -> HttpRequest {
        HttpRequest {
            method: "GET".parse().unwrap(),
            url,
            query: vec![],
            headers: vec![],
            body: None,
        }
    }

    fn absolute(url: &str) -> HttpRequest {
        request(RequestUrl::Absolute(url.to_owned()))
    }

    fn with_headers(items: &[(&str, &str)]) -> HttpRequest {
        let mut r = absolute("https://h/");
        r.headers = pairs(items);
        r
    }

    fn invalid(message: &'static str) -> Failure {
        Failure {
            kind: FailureKind::InvalidRequest,
            stage: FailureStage::Prepare,
            message,
        }
    }

    fn joined(base: &str, path: &str) -> HttpRequest {
        request(RequestUrl::Joined {
            base: base.to_owned(),
            path: path.to_owned(),
        })
    }

    #[test]
    fn joins_path_to_base_with_one_slash() {
        let cases = [
            ("https://api.test/v1", "/users", "https://api.test/v1/users"),
            ("https://api.test/v1/", "users", "https://api.test/v1/users"),
            (
                "https://api.test",
                "/users?active=1",
                "https://api.test/users?active=1",
            ),
            ("https://api.test/v1", "", "https://api.test/v1"),
            (
                "https://api.test/v1//",
                "//users",
                "https://api.test/v1/users",
            ),
        ];
        for (base, path, want) in cases {
            let url = request_url(&joined(base, path)).unwrap();
            assert_eq!(url.as_str(), want, "{base} + {path}");
        }
    }

    /// The parser reads a `\` as `/`, so one left in front would send
    /// `//health`.
    #[test]
    fn a_leading_backslash_joins_like_a_slash() {
        for path in [r"\health", r"\\health", r"/\health"] {
            let url = request_url(&joined("http://api.test", path)).unwrap();
            assert_eq!(url.as_str(), "http://api.test/health", "{path:?}");
        }
    }

    #[test]
    fn a_base_with_a_query_or_fragment_is_invalid() {
        for base in ["https://h/?x", "https://h/#f"] {
            assert_eq!(
                request_url(&joined(base, "/p")).unwrap_err(),
                invalid("the base_url has a query or a fragment"),
                "{base}"
            );
        }
    }

    /// Ruling R114. A URL or a base as a request resolves it must start with
    /// `http://` or `https://`, in any letter case, as a literal one must in
    /// the plan, though the URL parser reads these spellings as `https://h/`
    /// or `http://h/`.
    #[test]
    fn a_url_or_base_without_an_http_prefix_is_refused_before_parsing() {
        let refused = invalid("only http and https URLs are supported");
        for text in ["https:h", "https:/h", "http:h", " http://h", "\thttps://h"] {
            assert_eq!(
                request_url(&absolute(text)).unwrap_err(),
                refused,
                "{text:?}"
            );
            assert_eq!(
                request_url(&joined(text, "/p")).unwrap_err(),
                refused,
                "{text:?} as a base"
            );
        }
        for (text, want) in [("HTTPS://h", "https://h/"), ("Http://h/", "http://h/")] {
            assert_eq!(
                request_url(&absolute(text)).unwrap().as_str(),
                want,
                "{text}"
            );
            assert_eq!(
                request_url(&joined(text, "/p")).unwrap().as_str(),
                format!("{want}p"),
                "{text} as a base"
            );
        }
    }

    /// Codex's third review of P3.2. For `http` and `https`, the URL parser
    /// skips every `/` and `\` after the scheme and drops every tab, LF and
    /// CR, so with an empty authority it would read the next segment as the
    /// host. A URL or a base like that is refused before it is parsed.
    #[test]
    fn an_empty_authority_is_refused_before_parsing() {
        let no_host = invalid("the URL has no host");
        for text in [
            "http:///evil.com/profile",
            "HTTPS:///evil.com",
            "http://\t/evil.com/p",
            "http://\n/evil.com",
            "http://\r\n/evil.com",
            r"http://\evil.com/p",
            r"https://\\evil.com/x",
            "http://?x",
            "http://#x",
            "http://",
        ] {
            assert_eq!(
                request_url(&absolute(text)).unwrap_err(),
                no_host,
                "{text:?}"
            );
        }
        for base in ["http:///api", "http://\t/api"] {
            assert_eq!(
                request_url(&joined(base, "x")).unwrap_err(),
                no_host,
                "{base:?} as a base"
            );
        }
        for (text, want) in [
            ("http://api.test/x", "http://api.test/x"),
            (r"http://api.test\x", "http://api.test/x"),
        ] {
            assert_eq!(
                request_url(&absolute(text)).unwrap().as_str(),
                want,
                "{text:?}"
            );
        }
        for (path, want) in [(r"\x", "http://api.test/x"), ("/x", "http://api.test/x")] {
            assert_eq!(
                request_url(&joined("http://api.test", path))
                    .unwrap()
                    .as_str(),
                want,
                "{path:?} joined"
            );
        }
    }

    #[test]
    fn absolute_urls_are_checked() {
        let cases = [
            ("ftp://h/x", Err("only http and https URLs are supported")),
            (
                "https://u:p@h/",
                Err("the URL holds a user name or password"),
            ),
            ("not a url", Err("only http and https URLs are supported")),
            ("http://[::1", Err("the URL can't be parsed")),
            ("https://h/x#frag", Ok("https://h/x")),
        ];
        for (url, want) in cases {
            let got = request_url(&absolute(url));
            match want {
                Ok(text) => assert_eq!(got.unwrap().as_str(), text, "{url}"),
                Err(message) => assert_eq!(got.unwrap_err(), invalid(message), "{url}"),
            }
        }
    }

    #[test]
    fn query_pairs_are_percent_encoded_and_appended() {
        let cases = [
            (
                "https://h/p",
                vec![("a b", "c&d=e"), ("é", "+/?#")],
                "https://h/p?a%20b=c%26d%3De&%C3%A9=%2B%2F%3F%23",
            ),
            ("https://h/p?x=1", vec![("y", "2")], "https://h/p?x=1&y=2"),
            ("https://h/p", vec![("k", "a b")], "https://h/p?k=a%20b"),
            ("https://h/p", vec![], "https://h/p"),
            (
                "https://h/p",
                vec![("AZaz09-._~", "AZaz09-._~")],
                "https://h/p?AZaz09-._~=AZaz09-._~",
            ),
        ];
        for (url, query, want) in cases {
            let mut r = absolute(url);
            r.query = pairs(&query);
            assert_eq!(request_url(&r).unwrap().as_str(), want, "{url}");
        }
    }

    #[test]
    fn form_bodies_use_plus_for_spaces() {
        let mut r = absolute("https://h/");
        r.body = Some(HttpBody::Form(pairs(&[("a b", "c+d"), ("x", "é")])));
        assert_eq!(
            prepare(&r).unwrap().body.as_ref(),
            b"a+b=c%2Bd&x=%C3%A9".as_slice()
        );
    }

    #[test]
    fn default_headers_follow_the_body() {
        let bodies = [
            (
                Some(HttpBody::Json(JsonValue::Null)),
                Some("application/json"),
            ),
            (
                Some(HttpBody::Form(vec![])),
                Some("application/x-www-form-urlencoded"),
            ),
            (
                Some(HttpBody::Text(String::new())),
                Some("text/plain; charset=utf-8"),
            ),
            (None, None),
        ];
        for (body, want) in bodies {
            let mut r = absolute("https://h/");
            r.body = body;
            let p = prepare(&r).unwrap();
            let got = p.headers.get("content-type").map(|v| v.to_str().unwrap());
            assert_eq!(got, want);
            assert_eq!(p.headers.get("user-agent").unwrap(), USER_AGENT);
        }

        let mut r = with_headers(&[("content-TYPE", "x"), ("USER-agent", "y")]);
        r.body = Some(HttpBody::Text("t".into()));
        let p = prepare(&r).unwrap();
        assert_eq!(p.headers.get_all("content-type").iter().count(), 1);
        assert_eq!(p.headers.get("content-type").unwrap(), "x");
        assert_eq!(p.headers.get_all("user-agent").iter().count(), 1);
        assert_eq!(p.headers.get("user-agent").unwrap(), "y");
    }

    #[test]
    fn header_names_match_http_tokens() {
        for b in 0u8..=0x7f {
            let in_token = TOKEN.as_bytes().contains(&b);
            assert_eq!(
                http::HeaderName::from_bytes(&[b]).is_ok(),
                in_token,
                "byte {b:#04x}"
            );
        }
    }

    /// `vush validate` passes a header name of up to `MAX_HEADER_NAME_BYTES`,
    /// and refuses a longer one, so the HTTP library must agree: it takes
    /// the longest name the plan allows, and refuses one byte more.
    #[test]
    fn header_names_are_as_long_as_the_plan_allows() {
        let longest = "x".repeat(MAX_HEADER_NAME_BYTES);
        assert!(http::HeaderName::from_bytes(longest.as_bytes()).is_ok());
        assert!(prepare(&with_headers(&[(&longest, "v")])).is_ok());
        let over = "x".repeat(MAX_HEADER_NAME_BYTES + 1);
        assert!(http::HeaderName::from_bytes(over.as_bytes()).is_err());
        assert_eq!(
            prepare(&with_headers(&[(&over, "v")])).err().unwrap(),
            invalid("a header name is invalid")
        );
    }

    #[test]
    fn bad_headers_are_refused() {
        let name = invalid("a header name is invalid");
        let forbidden = invalid("this header can't be set by a request");
        let control = invalid("a header value holds a control character");
        for f in [
            "Content-Length",
            "TRANSFER-encoding",
            "Connection",
            "keep-ALIVE",
            "Proxy-Connection",
            "Upgrade",
            "Te",
        ] {
            assert_eq!(
                prepare(&with_headers(&[(f, "x")])).err().unwrap(),
                forbidden,
                "{f}"
            );
        }
        assert_eq!(
            prepare(&with_headers(&[("bad name", "x")])).err().unwrap(),
            name
        );
        assert_eq!(
            prepare(&with_headers(&[("x-a", "a\r\nb")])).err().unwrap(),
            control
        );
        for b in (0u8..0x20).filter(|b| *b != b'\t').chain([0x7f]) {
            let value = format!("a{}b", b as char);
            assert_eq!(
                prepare(&with_headers(&[("x-a", &value)])).err().unwrap(),
                control,
                "byte {b:#04x}"
            );
        }
        let p = prepare(&with_headers(&[
            ("x-a", "a\tb"),
            ("x-b", "é"),
            ("Host", "h2"),
            ("Authorization", "t"),
            ("Cookie", "c=1"),
        ]))
        .unwrap();
        assert_eq!(p.headers.get("x-a").unwrap().as_bytes(), b"a\tb");
        assert_eq!(p.headers.get("x-b").unwrap().as_bytes(), "é".as_bytes());
        for n in ["host", "authorization", "cookie"] {
            assert!(p.headers.contains_key(n), "{n}");
        }
    }

    /// Leading and trailing spaces and tabs leave every header value, on
    /// every version. Inner ones, and other bytes at the ends, stay.
    #[test]
    fn header_values_lose_outer_spaces_and_tabs() {
        let p = prepare(&with_headers(&[
            ("x-a", " sample "),
            ("x-b", "\t sample \t"),
            ("x-c", " a \t b "),
            ("x-d", " \t "),
            ("x-e", ""),
            ("x-f", "\u{a0}a\u{a0}"),
            ("Host", "\t a.test:8080 "),
        ]))
        .unwrap();
        let value = |name: &str| p.headers.get(name).unwrap().as_bytes();
        assert_eq!(value("x-a"), b"sample");
        assert_eq!(value("x-b"), b"sample");
        assert_eq!(value("x-c"), b"a \t b");
        assert_eq!(value("x-d"), b"");
        assert_eq!(value("x-e"), b"");
        assert_eq!(value("x-f"), "\u{a0}a\u{a0}".as_bytes());
        assert_eq!(value("host"), b"a.test:8080");

        // A control character at an end is no space or tab, so it stays and
        // fails the request.
        let control = invalid("a header value holds a control character");
        for bad in [" a\r\n", "\n a ", " a \x0b"] {
            assert_eq!(
                prepare(&with_headers(&[("x-a", bad)])).err().unwrap(),
                control,
                "{bad:?}"
            );
        }
    }

    /// Under HTTP/2 a `Host` becomes the request's `:authority`, so on every
    /// version it must be a host with an optional port, set once.
    #[test]
    fn a_host_is_one_host_with_an_optional_port() {
        let bad = invalid("the Host header isn't a host with an optional port");
        for host in [
            "a b",
            "user@host",
            "u:p@h",
            "",
            "a/b",
            "h?q",
            "h#f",
            "é",
            "a%20b",
            ":80",
            "h:",
            "h:abc",
            "h:99999",
            "h:-1",
            "h:+80",
            "[::1]x",
        ] {
            assert_eq!(
                prepare(&with_headers(&[("Host", host)])).err(),
                Some(bad),
                "{host:?}"
            );
        }
        let twice = invalid("a request can hold only one Host header");
        for hosts in [["a.test", "b.test"], ["a.test", "a.test"]] {
            let r = with_headers(&[("Host", hosts[0]), ("host", hosts[1])]);
            assert_eq!(prepare(&r).err().unwrap(), twice, "{hosts:?}");
        }
        for host in VALID_HOSTS {
            let p = prepare(&with_headers(&[("Host", host)])).unwrap();
            let got: Vec<_> = p.headers.get_all(HOST).iter().collect();
            assert_eq!(got, [host], "{host}");
        }
    }

    /// Hosts that pass `vush_core::plan::is_host_and_port`, so `vush
    /// validate` passes them too when they are literal.
    const VALID_HOSTS: [&str; 13] = [
        "example.test",
        "example.test:8080",
        "[::1]:8080",
        "[::1]",
        "[::ffff:1.2.3.4]",
        "[1:2:3:4:5:6:7::]:80",
        "127.0.0.1:80",
        "Example.TEST",
        "h:0",
        "h:65535",
        "*",
        "a,b",
        "!$&'()*+,;=",
    ];

    /// Brackets hold exactly one IPv6 address, with no zone ID, and sit only
    /// at the ends of the host. Anything else fails in `prepare`, as
    /// `vush validate` fails a literal one, and nothing is sent.
    #[test]
    fn a_host_with_malformed_brackets_fails_in_prepare() {
        let bad = invalid("the Host header isn't a host with an optional port");
        for host in [
            "[]",
            "[example.test]",
            "[1.2.3.4]",
            "a[bc]",
            "[::1",
            "::1]",
            "[::1]x",
            "[::1]]",
            "x[::1]",
            "[fe80::1%25eth0]",
            "[v1.x]",
            "a%2",
            "a%zz",
            "a%2Fb",
        ] {
            assert!(!is_host_and_port(host), "{host:?}");
            assert_eq!(
                prepare(&with_headers(&[("Host", host)])).err(),
                Some(bad),
                "{host:?}"
            );
        }
    }

    /// Every host the grammar passes parses as an `Authority`, so
    /// `client::h2::h2_request` can always make it the `:authority`, and
    /// the `Authority` check never refuses a `Host` that `vush validate`
    /// passed.
    #[test]
    fn every_host_the_grammar_passes_is_an_authority() {
        for host in VALID_HOSTS {
            assert!(is_host_and_port(host), "{host:?}");
            assert!(Authority::try_from(host).is_ok(), "{host:?}");
        }
        // Every one- and two-byte ASCII value, alone, after a name and
        // before a port.
        let mut passed = 0;
        for a in 0u8..0x80 {
            for b in 0u8..0x80 {
                let pair = [char::from(a), char::from(b)].iter().collect::<String>();
                for host in [pair.clone(), format!("h{pair}:80"), format!("[::1{pair}]")] {
                    if is_host_and_port(&host) {
                        passed += 1;
                        assert!(Authority::try_from(host.as_str()).is_ok(), "{host:?}");
                    }
                }
            }
        }
        assert!(passed > 0);
    }

    /// `http://a.test:8080/` with a path that makes it `len` bytes long.
    fn url_of_len(len: usize) -> HttpRequest {
        const ORIGIN: &str = "http://a.test:8080/";
        absolute(&format!("{ORIGIN}{}", "p".repeat(len - ORIGIN.len())))
    }

    /// [`URL_MAX_BYTES`] is the limit of `http::Uri`, which `wire_uri`
    /// checks a URL against.
    #[test]
    fn the_url_limit_is_the_uris() {
        let fits =
            url::Url::parse(&format!("http://a.test/{}", "p".repeat(URL_MAX_BYTES - 14))).unwrap();
        assert_eq!(fits.as_str().len(), URL_MAX_BYTES);
        assert!(wire_uri(&fits).is_some());
        let over = url::Url::parse(&format!("{}p", fits.as_str())).unwrap();
        assert!(wire_uri(&over).is_none());
    }

    /// Codex's case. Under HTTP/2 a `Host` is the URI's authority, in place
    /// of the URL's host and port (`a.test:8080`, 11 bytes), so on every
    /// version the URL is counted with the `Host` there, and that must fit
    /// in 65,534 bytes as a URL with no `Host` must. A `Host` no longer than
    /// the URL's authority changes nothing.
    #[test]
    fn a_host_counts_toward_the_url_length_in_place_of_its_authority() {
        let too_long = invalid("the URL can't be parsed");
        // (URL length, `Host` length, whether it fits)
        let cases = [
            (65_524, 21, true),
            (65_524, 22, false),
            (65_525, 21, false),
            (65_534, 11, true),
            (65_534, 12, false),
            (65_534, 1, true),
            (65_535, 1, false),
        ];
        for (url_len, host_len, fits) in cases {
            let mut r = url_of_len(url_len);
            r.headers = vec![("Host".to_owned(), "h".repeat(host_len))];
            let got = prepare(&r);
            if fits {
                let p = got.expect("the URL fits with its Host");
                assert_eq!(p.uri.to_string().len(), url_len, "{url_len} {host_len}");
                assert_eq!(p.headers[HOST].len(), host_len, "{url_len} {host_len}");
            } else {
                assert_eq!(got.err(), Some(too_long), "{url_len} {host_len}");
            }
        }
        // With no `Host`, only the URL counts.
        assert!(prepare(&url_of_len(65_534)).is_ok());
    }

    fn with_names<S: AsRef<str>>(names: &[S]) -> HttpRequest {
        let mut r = absolute("https://h/");
        r.headers = names
            .iter()
            .map(|name| (name.as_ref().to_owned(), "v".into()))
            .collect();
        r
    }

    fn distinct_names(count: usize) -> Vec<String> {
        (0..count).map(|n| format!("x-{n}")).collect()
    }

    /// The hash `http::HeaderMap` gives a custom name until it switches to a
    /// keyed hash: FNV-1a over what `HeaderName` hashes (its enum tag, then
    /// its bytes), cut to 15 bits.
    fn map_hash(name: &str) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for &byte in 1isize.to_ne_bytes().iter().chain(name.as_bytes()) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash & 0x7fff
    }

    fn names_hashing_to(prefix: &str, hash: u64, count: usize) -> Vec<String> {
        let mut name = String::new();
        let mut found = Vec::new();
        for n in 0.. {
            name.clear();
            write!(name, "{prefix}-{n}").unwrap();
            if map_hash(&name) == hash {
                found.push(name.clone());
                if found.len() == count {
                    break;
                }
            }
        }
        found
    }

    /// `count` header names, the request's own `User-Agent` among them,
    /// that leave the map in its danger state. 140 names hash to the slot
    /// after `SLOT` and fill one run of slots. Two names hash to `SLOT`: the
    /// first takes it, and the last takes the run's first slot and shifts
    /// the whole run, so the map's next insert must grow it. The other names
    /// keep clear of those slots at every size the map takes.
    fn names_that_shift_a_run(count: usize) -> Vec<String> {
        const SLOT: u64 = 0x1234;
        let clear = |hash: u64| {
            [0x1fff, 0x3fff, 0x7fff]
                .iter()
                .all(|mask| !(SLOT - 256..SLOT + 512).contains(&(hash & mask)))
        };
        let run = names_hashing_to("a", SLOT + 1, 140);
        let shift = names_hashing_to("b", SLOT, 2);
        let mut names = vec!["user-agent".to_owned()];
        names.extend(
            (0..)
                .map(|n| format!("x-{n}"))
                .filter(|name| clear(map_hash(name)))
                .take(count - 1 - run.len() - shift.len()),
        );
        names.extend(run);
        names.extend(shift);
        names
    }

    /// What Vush's pool and hyper do to the map after `prepare`, with the
    /// same calls, which panic when the map can't grow.
    fn add_like_hyper(headers: &mut HeaderMap) {
        headers
            .entry(http::header::HOST)
            .or_insert_with(|| HeaderValue::from_static("h"));
        let _ = headers.entry(http::header::TRANSFER_ENCODING);
        headers.insert(http::header::CONTENT_LENGTH, HeaderValue::from(1u64));
        headers
            .entry(http::header::CONTENT_LENGTH)
            .or_insert_with(|| HeaderValue::from(1u64));
    }

    #[test]
    fn own_header_names_are_capped_at_256() {
        let too_many = invalid("the request has too many headers");
        let most = MAX_REQUEST_HEADERS;
        assert_eq!(most, 256);

        let p = prepare(&with_names(&distinct_names(most))).unwrap();
        assert_eq!(p.headers.keys_len(), most + 1); // and `User-Agent`

        let over = distinct_names(most + 1);
        assert_eq!(prepare(&with_names(&over)).err().unwrap(), too_many);

        // A repeat of one name in other letter case counts once.
        let mut r = with_names(&distinct_names(most));
        r.headers.push(("X-0".into(), "again".into()));
        assert_eq!(prepare(&r).unwrap().headers.keys_len(), most + 1);
    }

    #[test]
    fn vush_added_headers_never_count_toward_the_cap() {
        let mut r = with_names(&distinct_names(MAX_REQUEST_HEADERS));
        r.body = Some(HttpBody::Json(JsonValue::Null));
        let mut p = prepare(&r).unwrap();
        assert_eq!(add_cookies(&mut p, b"c=1"), Ok(()));
        add_accept_encoding(&mut p);
        // Content-Type, User-Agent, Cookie and Accept-Encoding.
        assert_eq!(p.headers.keys_len(), MAX_REQUEST_HEADERS + 4);
        assert_eq!(p.headers.keys_len(), 260);
    }

    fn accept_encoding(p: &Prepared) -> Vec<&[u8]> {
        p.headers
            .get_all(http::header::ACCEPT_ENCODING)
            .iter()
            .map(HeaderValue::as_bytes)
            .collect()
    }

    #[test]
    fn accept_encoding_is_added_only_when_absent() {
        let mut p = prepare(&absolute("https://h/")).unwrap();
        assert!(accept_encoding(&p).is_empty(), "prepare adds none");
        add_accept_encoding(&mut p);
        assert_eq!(accept_encoding(&p), [b"gzip, br".as_slice()]);

        let mut p = prepare(&with_headers(&[("Accept-Encoding", "identity")])).unwrap();
        add_accept_encoding(&mut p);
        assert_eq!(accept_encoding(&p), [b"identity".as_slice()]);
    }

    /// Hyper's calls panic when the map would grow past its largest size.
    /// The map grows early once its names collide, but even then only at
    /// 6,554 names or more, and the limit stays far below that.
    #[test]
    fn names_that_collide_in_the_map_stay_below_its_limit() {
        let mut p = prepare(&with_names(&names_that_shift_a_run(MAX_REQUEST_HEADERS))).unwrap();
        let before = p.headers.capacity();
        assert!(p.headers.keys_len() < before);
        add_like_hyper(&mut p.headers);
        // Only the danger state grows a map that still had room.
        assert!(p.headers.capacity() > before);
        assert_eq!(p.headers.keys_len(), MAX_REQUEST_HEADERS + 2);
    }

    #[test]
    fn prepared_requests_carry_the_jar_target() {
        let mut r = absolute("https://A.test/p?q");
        r.headers = pairs(&[("X-A", "1"), ("x-a", "2"), ("X-B", "3")]);
        let p = prepare(&r).unwrap();
        assert!(p.target.secure && !p.target.ip);
        assert_eq!(
            (p.target.host.as_str(), p.target.path.as_str()),
            ("a.test", "/p")
        );
        // `X-A`, `X-B` and `User-Agent`.
        assert_eq!(p.headers.keys_len(), 3);
    }

    fn cookie_values(p: &Prepared) -> Vec<&[u8]> {
        p.headers
            .get_all(http::header::COOKIE)
            .iter()
            .map(HeaderValue::as_bytes)
            .collect()
    }

    /// `p`'s headers other than `Cookie`.
    fn without_cookie(p: &Prepared) -> HeaderMap {
        let mut headers = p.headers.clone();
        headers.remove(http::header::COOKIE);
        headers
    }

    #[test]
    fn add_cookies_merges_into_one_header() {
        let mut p = prepare(&with_headers(&[
            ("Cookie", "a=1"),
            ("x-a", "x"),
            ("cookie", "b=2"),
        ]))
        .unwrap();
        let others = without_cookie(&p);
        add_cookies(&mut p, b"c=3").unwrap();
        assert_eq!(cookie_values(&p), [b"a=1; b=2; c=3".as_slice()]);
        assert_eq!(without_cookie(&p), others);

        let mut p = prepare(&with_headers(&[("x-a", "x")])).unwrap();
        let others = without_cookie(&p);
        add_cookies(&mut p, b"c=3").unwrap();
        assert_eq!(cookie_values(&p), [b"c=3".as_slice()]);
        assert_eq!(without_cookie(&p), others);
    }

    /// Ruling R85: under HTTP/2, h2 sends a sensitive value as a
    /// never-indexed literal, so no credential stays in a shared
    /// connection's header compression table.
    #[test]
    fn credential_values_are_marked_sensitive() {
        for name in [
            "Authorization",
            "aUTHORIZATION",
            "Proxy-Authorization",
            "PROXY-authorization",
            "Cookie",
            "cOOKIE",
        ] {
            let p = prepare(&with_headers(&[("x-a", "v"), (name, "x")])).unwrap();
            let value = p.headers.get(name.to_ascii_lowercase()).unwrap();
            assert!(value.is_sensitive(), "{name}");
        }
        let mut r = with_headers(&[
            ("x-authorization", "x"),
            ("cookies", "x"),
            ("set-cookie", "x"),
            ("Accept", "x"),
        ]);
        r.body = Some(HttpBody::Text("x".into()));
        let p = prepare(&r).unwrap();
        // The four, `Content-Type` and `User-Agent`.
        assert_eq!(p.headers.len(), 6);
        for (name, value) in &p.headers {
            assert!(!value.is_sensitive(), "{name}");
        }
    }

    #[test]
    fn the_merged_cookie_is_marked_sensitive() {
        for own in [&[][..], &[("Cookie", "a=1")]] {
            let mut p = prepare(&with_headers(own)).unwrap();
            add_cookies(&mut p, b"c=3").unwrap();
            let value = p.headers.get(http::header::COOKIE).unwrap();
            assert!(value.is_sensitive(), "{own:?}");
        }
    }

    #[test]
    fn the_prepared_request_carries_method_and_target() {
        let mut r = absolute("HTTPS://H/a b#f");
        r.method = "PUT".parse().unwrap();
        let p = prepare(&r).unwrap();
        assert_eq!(p.method, Method::PUT);
        assert_eq!(p.uri.to_string(), "https://h/a%20b");
    }

    #[test]
    fn connect_is_refused() {
        let mut r = absolute("https://h/");
        r.method = "CONNECT".parse().unwrap();
        assert_eq!(
            prepare(&r).err().unwrap(),
            invalid("CONNECT isn't supported")
        );
    }

    fn trace(headers: &[(&str, &str)], body: Option<HttpBody>) -> HttpRequest {
        let mut r = with_headers(headers);
        r.method = "TRACE".parse().unwrap();
        r.body = body;
        r
    }

    /// One body of each kind.
    fn bodies() -> [HttpBody; 3] {
        [
            HttpBody::Json(JsonValue::Bool(true)),
            HttpBody::Text("x".into()),
            HttpBody::Form(pairs(&[("a", "1")])),
        ]
    }

    #[test]
    fn a_trace_request_sends_no_credentials() {
        for name in [
            "Authorization",
            "AUTHORIZATION",
            "Proxy-Authorization",
            "proxy-AUTHORIZATION",
            "Cookie",
            "cOOKIE",
        ] {
            assert_eq!(
                prepare(&trace(&[("x-a", "v"), (name, "x")], None)).err(),
                Some(invalid("a TRACE request can't send credentials or cookies")),
                "{name}"
            );
        }
        for name in ["x-authorization", "cookies", "set-cookie"] {
            assert!(prepare(&trace(&[(name, "x")], None)).is_ok(), "{name}");
        }
    }

    #[test]
    fn a_trace_request_has_no_body() {
        let mut all = bodies().to_vec();
        all.push(HttpBody::Text(String::new()));
        for body in all {
            assert_eq!(
                prepare(&trace(&[], Some(body.clone()))).err(),
                Some(invalid("a TRACE request can't have a body")),
                "{body:?}"
            );
        }
        let p = prepare(&trace(&[], None)).unwrap();
        assert_eq!(p.method, Method::TRACE);
        assert!(p.body.is_empty());
    }

    #[test]
    fn other_methods_may_send_credentials_and_a_body() {
        let credentials = [
            ("Authorization", "x"),
            ("Proxy-Authorization", "x"),
            ("Cookie", "a=1"),
        ];
        for method in ["GET", "POST", "OPTIONS"] {
            for body in bodies() {
                let mut r = trace(&credentials, Some(body));
                r.method = method.parse().unwrap();
                assert!(prepare(&r).is_ok(), "{method}");
            }
        }
    }

    /// RFC 9110 §10.1.1: a request without content can't send a
    /// 100-continue expectation.
    #[test]
    fn a_request_without_content_cant_expect_100_continue() {
        let empties = [
            None,
            Some(HttpBody::Text(String::new())),
            Some(HttpBody::Form(vec![])),
        ];
        for (name, value) in [
            ("Expect", "100-continue"),
            ("expect", "foo, 100-Continue"),
            ("EXPECT", " 100-CONTINUE ; a=b "),
        ] {
            for body in &empties {
                let mut r = with_headers(&[("x-a", "v"), ("expect", "foo"), (name, value)]);
                r.method = "POST".parse().unwrap();
                r.body = body.clone();
                assert_eq!(
                    prepare(&r).err(),
                    Some(invalid(
                        "a request without a body can't expect 100-continue"
                    )),
                    "{name}: {value:?}, {body:?}"
                );
            }
        }
        // With content, or with another expectation, it passes.
        let mut with_content = bodies().to_vec();
        with_content.push(HttpBody::Json(JsonValue::String(String::new())));
        for body in with_content {
            let mut r = with_headers(&[("Expect", "100-continue")]);
            r.method = "POST".parse().unwrap();
            r.body = Some(body.clone());
            assert!(prepare(&r).is_ok(), "{body:?}");
        }
        // The last value's commas are inside a quoted string, so its only
        // expectation is `x-note`.
        for value in [
            "foo",
            "foo=100-continue",
            "",
            r#"x-note="alpha, 100-continue, beta""#,
        ] {
            assert!(
                prepare(&with_headers(&[("Expect", value)])).is_ok(),
                "{value:?}"
            );
        }
        assert!(prepare(&with_headers(&[("X-Expect", "100-continue")])).is_ok());
    }

    #[test]
    fn repeated_headers_keep_their_order() {
        let p = prepare(&with_headers(&[("x-a", "1"), ("x-b", "2"), ("x-a", "3")])).unwrap();
        let all: Vec<_> = p.headers.get_all("x-a").iter().collect();
        assert_eq!(all, ["1", "3"]);
    }

    #[test]
    fn the_prepared_body_is_the_encoded_body() {
        let value = JsonValue::Object(vec![(
            "k".into(),
            JsonValue::Number(JsonNumber::UInt(u64::MAX)),
        )]);
        let mut want = String::new();
        value.write_compact(&mut want).unwrap();
        let mut r = absolute("https://h/");
        r.body = Some(HttpBody::Json(value));
        assert_eq!(prepare(&r).unwrap().body.as_ref(), want.as_bytes());

        r.body = Some(HttpBody::Text("héllo".into()));
        assert_eq!(prepare(&r).unwrap().body.as_ref(), "héllo".as_bytes());
        assert!(prepare(&absolute("https://h/")).unwrap().body.is_empty());
    }

    #[test]
    fn a_json_body_with_a_non_finite_number_is_invalid() {
        for n in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut r = absolute("https://h/");
            r.body = Some(HttpBody::Json(JsonValue::Array(vec![JsonValue::Object(
                vec![("k".into(), JsonValue::Number(JsonNumber::Float(n)))],
            )])));
            assert_eq!(
                prepare(&r).err().unwrap(),
                invalid("the JSON body holds a number that isn't finite"),
                "{n}"
            );
        }
    }

    /// Ruling R97. A JSON body nests up to 128 levels: one more is invalid,
    /// and so is one far deeper, which fails at the limit without walking
    /// its levels. A NaN that comes first in the body fails first.
    #[test]
    fn a_json_body_nested_deeper_than_128_levels_is_invalid() {
        let too_deep = invalid("the JSON body is nested deeper than 128 levels");
        let mut r = absolute("https://h/");
        r.body = Some(HttpBody::Json(crate::json::nested(128, false)));
        assert_eq!(prepare(&r).unwrap().body.len(), 128 * 2 + 1);
        for levels in [129, 100_000] {
            r.body = Some(HttpBody::Json(crate::json::nested(levels, true)));
            assert_eq!(prepare(&r).err().unwrap(), too_deep, "{levels}");
            if let Some(HttpBody::Json(value)) = r.body.take() {
                crate::json::take_apart(value);
            }
        }

        r.body = Some(HttpBody::Json(JsonValue::Array(vec![
            JsonValue::Number(JsonNumber::Float(f64::NAN)),
            crate::json::nested(129, false),
        ])));
        assert_eq!(
            prepare(&r).err().unwrap(),
            invalid("the JSON body holds a number that isn't finite")
        );
    }
}
