//! The redirect rules: which responses are followed, and what the next
//! request is.

use url::Url;
use vush_core::protocol::http::{HttpBody, HttpRequest, HttpResponse, RequestUrl};
use vush_core::protocol::{Failure, FailureKind, FailureStage};

use crate::prepare::{fits_with_host, request_url, wire_uri};
use crate::text;

/// Headers dropped when a redirect changes the origin, in lowercase.
const CROSS_ORIGIN_DROPPED: [&str; 4] = ["authorization", "proxy-authorization", "cookie", "host"];

/// Whether `name` is a header about the request's body, dropped with the
/// body when a redirect drops it, in any letter case:
///
/// - every name that starts with `content-`, and `digest`, `repr-digest`
///   and `last-modified` (RFC 9110 §15.4, whose list is "including but not
///   limited to");
/// - `expect`, since a client must not send `100-continue` on a request
///   without content (RFC 9110 §10.1.1).
fn about_the_body(name: &str) -> bool {
    const PREFIX: &str = "content-";
    const NAMES: [&str; 4] = ["digest", "repr-digest", "last-modified", "expect"];
    name.get(..PREFIX.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(PREFIX))
        || NAMES
            .iter()
            .any(|dropped| name.eq_ignore_ascii_case(dropped))
}

/// Whether `location`, a redirect's `Location`, writes its authority empty
/// as the URL parser reads it. The parser drops the leading and trailing C0
/// control characters and spaces, and every tab, LF and CR. Then, wherever
/// it takes the host from the text, after an `http:` or `https:` in any
/// letter case or at the start of one without a scheme, it skips the run of
/// `/` and `\` and reads the next segment as the host. One without a scheme
/// that starts with a literal `//` is the exception: it takes just those
/// two, so a third leaves the host empty, and the parser refuses it. So with
/// three or more, the authority between the first two and the next is
/// empty, and
/// `http:///evil.com/x` or `\\\evil.com` would go to `evil.com`, a host the
/// `Location` never named. The check on the resolved target can't see this,
/// because by then the parser has found a host. Two, as in `//evil.com`,
/// name the host. A `Location` with another scheme is left to the scheme
/// check. `prepare` checks a request's URL the same way before parsing it.
fn empty_authority(location: &str) -> bool {
    let text: String = location
        .trim_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let rest = ["http:", "https:"]
        .iter()
        .find(|scheme| {
            text.get(..scheme.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
        })
        .map_or(text.as_str(), |scheme| &text[scheme.len()..]);
    rest.chars().take_while(|c| matches!(c, '/' | '\\')).count() >= 3
}

fn invalid(message: &'static str) -> Failure {
    Failure {
        kind: FailureKind::InvalidRedirect,
        stage: FailureStage::Prepare,
        message,
    }
}

/// The request that follows `response`, or `None` when `response` isn't a
/// redirect to follow. Pure: nothing is read but the arguments.
///
/// A redirect that keeps the body refuses to keep a JSON one nested deeper
/// than [`MAX_JSON_DEPTH`] levels, before it clones it, as `send` refuses to
/// send one. Only a caller that calls `follow` without `send` can get there.
///
/// [`MAX_JSON_DEPTH`]: vush_core::protocol::MAX_JSON_DEPTH
pub(crate) fn follow(
    request: &HttpRequest,
    response: &HttpResponse,
) -> Result<Option<HttpRequest>, Failure> {
    // Only these five redirect. 300, 304 and the rest of 3xx are final.
    if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    let mut locations = response
        .headers
        .iter()
        .filter(|(name, _)| name == "location");
    let Some((_, location)) = locations.next() else {
        return Ok(None);
    };
    if locations.next().is_some() {
        return Err(invalid(text::REDIRECT_MANY_LOCATIONS));
    }
    let location = std::str::from_utf8(location).map_err(|_| invalid(text::REDIRECT_UNPARSABLE))?;
    if empty_authority(location) {
        return Err(invalid(text::REDIRECT_NO_HOST));
    }

    // A request that was sent always rebuilds, so a failure here is not expected.
    let sent = request_url(request).map_err(|failure| invalid(failure.message))?;
    // `http://` fails to parse with `EmptyHost`, which is the no-host case.
    let mut target: Url = sent.join(location).map_err(|error| match error {
        url::ParseError::EmptyHost => invalid(text::REDIRECT_NO_HOST),
        _ => invalid(text::REDIRECT_UNPARSABLE),
    })?;
    if !matches!(target.scheme(), "http" | "https") {
        return Err(invalid(text::REDIRECT_UNSUPPORTED_SCHEME));
    }
    if !target.username().is_empty() || target.password().is_some() {
        return Err(invalid(text::REDIRECT_CREDENTIALS));
    }
    if target.host_str().is_none_or(str::is_empty) {
        return Err(invalid(text::REDIRECT_NO_HOST));
    }
    target.set_fragment(None);
    // The next hop sends the target as an `http::Uri`. One it can't hold, such
    // as one past its length limit, fails here, so the attempt ends on this
    // hop instead of recording a next one that fails in `prepare`. So does
    // one too long with the `Host` it keeps, below.
    let Some(uri) = wire_uri(&target) else {
        return Err(invalid(text::REDIRECT_UNPARSABLE));
    };

    let method = request.method.as_str();
    let (method, drop_body) = match response.status {
        303 if method == "HEAD" => ("HEAD", true),
        303 => ("GET", true),
        301 | 302 if method == "POST" => ("GET", true),
        _ => (method, false),
    };
    // A kept body is cloned, which walks every level of a JSON one, so one
    // that `send` would refuse is refused before the clone.
    if !drop_body
        && let Some(HttpBody::Json(value)) = &request.body
        && !value.within_depth()
    {
        return Err(invalid(text::REDIRECT_JSON_TOO_DEEP));
    }
    let mut headers = request.headers.clone();
    if drop_body {
        headers.retain(|(name, _)| !about_the_body(name));
    }
    if target.origin() != sent.origin() {
        headers.retain(|(name, _)| {
            !CROSS_ORIGIN_DROPPED
                .iter()
                .any(|dropped| name.eq_ignore_ascii_case(dropped))
        });
    }
    // The next hop sends a `Host` it keeps as its HTTP/2 authority, so
    // `prepare` counts the target with it, and this counts it the same way.
    if let Some((_, host)) = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("host"))
        && !fits_with_host(&target, &uri, host)
    {
        return Err(invalid(text::REDIRECT_UNPARSABLE));
    }
    Ok(Some(HttpRequest {
        method: method
            .parse()
            .map_err(|_| invalid(text::REDIRECT_UNPARSABLE))?,
        url: RequestUrl::Absolute(target.into()),
        query: Vec::new(),
        headers,
        body: if drop_body {
            None
        } else {
            request.body.clone()
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vush_core::protocol::JsonValue;
    use vush_core::protocol::http::{HttpBody, WireVersion};

    fn response(status: u16, headers: &[(&str, &[u8])]) -> HttpResponse {
        HttpResponse {
            status,
            version: WireVersion::Http11,
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), value.to_vec()))
                .collect(),
            body: Vec::new(),
            truncated: false,
            encoded: false,
        }
    }

    fn located(status: u16, location: &str) -> HttpResponse {
        response(status, &[("location", location.as_bytes())])
    }

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    }

    fn base(method: &str) -> HttpRequest {
        HttpRequest {
            method: method.parse().unwrap(),
            url: RequestUrl::Joined {
                base: "https://api.test/v1".to_owned(),
                path: "/a/b".to_owned(),
            },
            query: pairs(&[("q", "1")]),
            headers: pairs(&[("Content-Type", "application/json"), ("X-Keep", "1")]),
            body: Some(HttpBody::Json(JsonValue::Null)),
        }
    }

    fn next(request: &HttpRequest, response: &HttpResponse) -> HttpRequest {
        follow(request, response).unwrap().unwrap()
    }

    fn url_of(request: &HttpRequest) -> &str {
        match &request.url {
            RequestUrl::Absolute(url) => url,
            RequestUrl::Joined { .. } => panic!("the next URL must be absolute"),
        }
    }

    fn names(request: &HttpRequest) -> Vec<&str> {
        request.headers.iter().map(|(n, _)| n.as_str()).collect()
    }

    #[test]
    fn only_redirect_statuses_with_a_location_are_followed() {
        let request = base("GET");
        assert_eq!(follow(&request, &located(300, "/next")).unwrap(), None);
        assert_eq!(follow(&request, &located(304, "/next")).unwrap(), None);
        assert_eq!(follow(&request, &response(302, &[])).unwrap(), None);
        assert_eq!(follow(&request, &response(200, &[])).unwrap(), None);
        for status in [301, 302, 303, 307, 308] {
            assert!(
                follow(&request, &located(status, "/next"))
                    .unwrap()
                    .is_some(),
                "{status}"
            );
        }
    }

    #[test]
    fn method_and_body_follow_the_status() {
        let cases = [
            (303, "POST", "GET", false),
            (303, "HEAD", "HEAD", false),
            (303, "PUT", "GET", false),
            (301, "POST", "GET", false),
            (302, "POST", "GET", false),
            (302, "PUT", "PUT", true),
            (301, "DELETE", "DELETE", true),
            (307, "POST", "POST", true),
            (308, "PATCH", "PATCH", true),
        ];
        for (status, method, want, keeps) in cases {
            let got = next(&base(method), &located(status, "/next"));
            assert_eq!(got.method.as_str(), want, "{status} {method}");
            assert_eq!(got.body.is_some(), keeps, "{status} {method}");
            if keeps {
                assert_eq!(names(&got), ["Content-Type", "X-Keep"], "{status} {method}");
            } else {
                assert_eq!(names(&got), ["X-Keep"], "{status} {method}");
            }
        }
    }

    /// Codex's case. RFC 9110 §15.4: a redirect that drops the body drops
    /// the headers about it too, in any letter case, and keeps the rest,
    /// on the same origin. One that keeps the body keeps them all.
    #[test]
    fn headers_about_a_dropped_body_drop_with_it() {
        let headers = pairs(&[
            ("Content-Encoding", "gzip"),
            ("content-language", "en"),
            ("CONTENT-LOCATION", "/doc"),
            ("Content-type", "application/json"),
            ("DIGEST", "sha-256=x"),
            ("Repr-Digest", "sha-256=:x:"),
            ("last-Modified", "Tue, 01 Dec 2026 00:00:00 GMT"),
            ("X-Other", "1"),
            ("Accept", "*/*"),
            ("Authorization", "a"),
            ("X-Content-Type-Options", "nosniff"),
        ]);
        let kept = [
            "X-Other",
            "Accept",
            "Authorization",
            "X-Content-Type-Options",
        ];
        for (status, method) in [
            (303, "POST"),
            (303, "PUT"),
            (303, "HEAD"),
            (301, "POST"),
            (302, "POST"),
        ] {
            let mut request = base(method);
            request.headers = headers.clone();
            let got = next(&request, &located(status, "/next"));
            assert_eq!(got.body, None, "{status} {method}");
            assert_eq!(names(&got), kept, "{status} {method}");
        }
        for status in [307, 308] {
            let mut request = base("POST");
            request.headers = headers.clone();
            let got = next(&request, &located(status, "/next"));
            assert!(got.body.is_some(), "{status}");
            assert_eq!(got.headers, headers, "{status}");
        }
    }

    /// Codex's case. A client must not send `Expect: 100-continue` on a
    /// request without content (RFC 9110 §10.1.1), so a redirect that drops
    /// the body drops `Expect` too, in any letter case, and keeps the rest.
    /// `307` and `308` keep the body, and `Expect` with it.
    #[test]
    fn expect_drops_with_a_dropped_body() {
        for (status, method) in [(303, "POST"), (301, "POST"), (302, "POST")] {
            for name in ["Expect", "expect", "EXPECT"] {
                let mut request = base(method);
                request.headers = pairs(&[(name, "100-continue"), ("X-Keep", "1")]);
                let got = next(&request, &located(status, "/next"));
                assert_eq!(got.method.as_str(), "GET", "{status} {name}");
                assert_eq!(got.body, None, "{status} {name}");
                assert_eq!(names(&got), ["X-Keep"], "{status} {name}");
            }
        }
        for status in [307, 308] {
            let mut request = base("POST");
            request.headers = pairs(&[("Expect", "100-continue"), ("X-Keep", "1")]);
            let got = next(&request, &located(status, "/next"));
            assert!(got.body.is_some(), "{status}");
            assert_eq!(got.headers, request.headers, "{status}");
        }
    }

    /// Ruling R97. A redirect that keeps the body refuses to keep a JSON one
    /// nested deeper than 128 levels, before it clones it, as
    /// `invalid_redirect` in `prepare`, and keeps one at the limit whole. A
    /// redirect that drops the body never walks it.
    #[test]
    fn a_redirect_keeps_no_json_body_nested_deeper_than_128_levels() {
        let too_deep = invalid("the redirect would keep a JSON body nested deeper than 128 levels");
        for (method, status) in [("POST", 307), ("PUT", 308), ("PUT", 301)] {
            let mut request = base(method);
            request.body = Some(HttpBody::Json(crate::json::nested(128, false)));
            let got = next(&request, &located(status, "/next"));
            assert_eq!(got.body, request.body, "{method} {status}");
            for levels in [129, 100_000] {
                request.body = Some(HttpBody::Json(crate::json::nested(levels, true)));
                let refused = follow(&request, &located(status, "/next")).err();
                assert_eq!(refused, Some(too_deep), "{method} {status} {levels}");
                if let Some(HttpBody::Json(value)) = request.body.take() {
                    crate::json::take_apart(value);
                }
            }
        }

        let mut request = base("POST");
        request.body = Some(HttpBody::Json(crate::json::nested(100_000, false)));
        for status in [302, 303] {
            assert_eq!(next(&request, &located(status, "/next")).body, None);
        }
        if let Some(HttpBody::Json(value)) = request.body.take() {
            crate::json::take_apart(value);
        }
    }

    #[test]
    fn location_is_resolved_against_the_sent_url() {
        let request = base("GET");
        let cases = [
            ("c", "https://api.test/v1/a/c"),
            ("/root?x=1", "https://api.test/root?x=1"),
            ("//other.test/p", "https://other.test/p"),
            ("https://x.test/y#f", "https://x.test/y"),
        ];
        for (location, want) in cases {
            let got = next(&request, &located(302, location));
            assert_eq!(url_of(&got), want, "{location}");
            assert!(got.query.is_empty(), "{location}");
        }
    }

    #[test]
    fn locations_with_spaces_and_non_ascii_are_followed() {
        let got = next(&base("GET"), &located(302, "/a b/é"));
        assert_eq!(url_of(&got), "https://api.test/a%20b/%C3%A9");
    }

    #[test]
    fn bad_locations_are_invalid_redirects() {
        let request = base("GET");
        let two = response(302, &[("location", b"/a"), ("location", b"/b")]);
        let cases = [
            (two, "the redirect has more than one Location"),
            (
                response(302, &[("location", &[0xff])]),
                "the redirect's Location can't be parsed",
            ),
            (
                located(302, "ftp://h/x"),
                "the redirect goes to an unsupported scheme",
            ),
            (
                located(302, "https://u:p@h/"),
                "the redirect's URL holds a user name or password",
            ),
            (located(302, "http://"), "the redirect's URL has no host"),
        ];
        for (response, message) in cases {
            let failure = follow(&request, &response).unwrap_err();
            assert_eq!(failure.kind, FailureKind::InvalidRedirect, "{message}");
            assert_eq!(failure.stage, FailureStage::Prepare, "{message}");
            assert_eq!(failure.message, message);
        }
    }

    /// Codex's case. The parser skips the whole run of `/` and `\` before a
    /// `Location`'s authority, after dropping tabs, LFs and CRs, so with
    /// three or more the authority written is empty, and the parser would
    /// read the next segment as the host. That fails as having no host,
    /// before it is resolved. Two, or a path, is followed as before.
    #[test]
    fn a_location_with_an_empty_authority_has_no_host() {
        let mut request = base("GET");
        request.url = RequestUrl::Absolute("http://api.test/a/b".to_owned());
        for location in [
            "http:///evil.com/x",
            "HTTP:///evil.com",
            "https:///evil.com",
            r"http:\\\evil.com",
            r"http:/\/evil.com",
            "http:/\t//evil.com",
            r"\\\evil.com",
            r"/\/evil.com",
            "///evil.com/x",
        ] {
            let failure = follow(&request, &located(302, location)).unwrap_err();
            assert_eq!(failure, invalid(text::REDIRECT_NO_HOST), "{location:?}");
        }
        let cases = [
            ("http://evil.com/x", "http://evil.com/x"),
            ("//evil.com/x", "http://evil.com/x"),
            ("/x", "http://api.test/x"),
            ("x", "http://api.test/a/x"),
            ("?q", "http://api.test/a/b?q"),
            ("/a///b", "http://api.test/a///b"),
            ("http:x", "http://api.test/a/x"),
            ("https:evil.com/x", "https://evil.com/x"),
        ];
        for (location, want) in cases {
            let got = next(&request, &located(302, location));
            assert_eq!(url_of(&got), want, "{location:?}");
        }
    }

    #[test]
    fn a_target_too_long_to_send_is_an_invalid_redirect() {
        let request = base("GET");
        let origin = "https://api.test/";
        // `http::Uri` holds at most 65,534 bytes.
        let fits = format!("{origin}{}", "a".repeat(65_534 - origin.len()));
        assert_eq!(url_of(&next(&request, &located(302, &fits))), fits);
        for location in [format!("{fits}a"), format!("/{}", "a".repeat(70_000))] {
            let failure = follow(&request, &located(302, &location)).unwrap_err();
            assert_eq!(failure.kind, FailureKind::InvalidRedirect);
            assert_eq!(failure.stage, FailureStage::Prepare);
            assert_eq!(failure.message, "the redirect's Location can't be parsed");
        }
    }

    /// Codex's case. A same-origin redirect keeps `Host`, which the next hop
    /// sends as its HTTP/2 authority, so the target counts with the `Host`
    /// in place of its host and port, without the `Host`'s outer spaces and
    /// tabs, as `prepare` counts it. A target that fits alone but not with
    /// the `Host` is an invalid redirect here, not a next hop that fails in
    /// `prepare`. A `Host` no longer than the target's authority, or one
    /// dropped for another origin, changes nothing.
    #[test]
    fn a_kept_host_counts_toward_the_targets_length() {
        // 65,534 bytes, which fits alone.
        let target = |origin: &str| format!("{origin}{}", "a".repeat(65_534 - origin.len()));
        // `api.test`, 8 bytes, is the authority of both the sent URL and
        // `same`, and `other.test`, 10 bytes, of `other`.
        let same = target("https://api.test/");
        let other = target("https://other.test/");
        let too_long = Failure {
            kind: FailureKind::InvalidRedirect,
            stage: FailureStage::Prepare,
            message: "the redirect's Location can't be parsed",
        };
        // (name, `Host`, target, whether the next request keeps the `Host`)
        let cases = [
            ("one byte longer", "api.test9", &same, None),
            ("as long", "hhhhhhhh", &same, Some(true)),
            ("as long once trimmed", "\t hhhhhhhh \t", &same, Some(true)),
            ("shorter", "h", &same, Some(true)),
            ("another origin", "other.test9", &other, Some(false)),
        ];
        for (name, host, location, kept) in cases {
            let mut request = base("GET");
            request.headers = pairs(&[("Host", host)]);
            request.body = None;
            let got = follow(&request, &located(307, location));
            match kept {
                None => assert_eq!(got.err(), Some(too_long), "{name}"),
                Some(kept) => {
                    let next = got.ok().flatten().expect(name);
                    assert_eq!(url_of(&next).len(), 65_534, "{name}");
                    assert_eq!(next.headers.len(), usize::from(kept), "{name}");
                }
            }
        }
    }

    /// Codex's case. A target is at most 65,534 bytes as written, as well
    /// as with a kept `Host` in place of its host and port. So a 65,535-byte
    /// same-origin target is an invalid redirect even when its shorter kept
    /// `Host` would make it 65,524 bytes.
    #[test]
    fn a_shorter_kept_host_never_lets_a_target_too_long_through() {
        // `api.test:8443`, 13 bytes, is the authority of both the sent URL
        // and the target, and the `Host` is 2.
        let origin = "https://api.test:8443/";
        let location = format!("{origin}{}", "a".repeat(65_535 - origin.len()));
        assert_eq!(location.len() - 13 + 2, 65_524);
        let mut request = base("GET");
        request.url = RequestUrl::Absolute(format!("{origin}a"));
        request.headers = pairs(&[("Host", "hh")]);
        request.body = None;
        // One byte shorter, the target is followed, and keeps the `Host`.
        let fits = next(&request, &located(307, &location[..65_534]));
        assert_eq!(url_of(&fits).len(), 65_534);
        assert_eq!(fits.headers, request.headers);
        assert_eq!(
            follow(&request, &located(307, &location)).err(),
            Some(Failure {
                kind: FailureKind::InvalidRedirect,
                stage: FailureStage::Prepare,
                message: "the redirect's Location can't be parsed",
            })
        );
    }

    #[test]
    fn credentials_and_host_drop_on_an_origin_change() {
        let mut request = base("GET");
        request.headers = pairs(&[
            ("Authorization", "a"),
            ("proxy-authorization", "b"),
            ("COOKIE", "c"),
            ("Host", "d"),
            ("X-Keep", "1"),
        ]);
        request.body = None;
        for location in [
            "https://other.test/",
            "http://api.test/",
            "https://api.test:8443/",
        ] {
            let got = next(&request, &located(307, location));
            assert_eq!(names(&got), ["X-Keep"], "{location}");
        }
        let got = next(&request, &located(307, "/x"));
        assert_eq!(got.headers, request.headers);
    }

    #[test]
    fn default_ports_are_the_same_origin() {
        let mut request = base("GET");
        request.url = RequestUrl::Absolute("https://api.test:443/a".to_owned());
        request.headers = pairs(&[("Authorization", "a")]);
        let got = next(&request, &located(307, "https://api.test/b"));
        assert_eq!(names(&got), ["Authorization"]);
    }
}
