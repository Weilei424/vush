//! Steps: what one iteration, hook or `repeat` body does.

use std::net::Ipv6Addr;
use std::num::NonZeroU32;
use std::str::FromStr;
use std::time::Duration;

use super::json_path::JsonPath;
use super::template::{Template, VarRef};
use super::value::{JsonNumber, ValueError};

/// The deadline of a `repeat` that does not set one.
pub const DEFAULT_REPEAT_DEADLINE: Duration = Duration::from_secs(60);

/// The fixed delay between retry attempts when `backoff` is not set.
pub const DEFAULT_RETRY_BACKOFF: Duration = Duration::from_millis(100);

/// The most attempts one request step may make, the first included.
pub const MAX_RETRY_ATTEMPTS: u32 = 10;

/// The most header names one request may set, counted ignoring ASCII case.
pub const MAX_REQUEST_HEADERS: usize = 256;

/// The longest header name, in bytes. It is the HTTP library's own limit, so
/// a name `vush validate` passes can be sent.
pub const MAX_HEADER_NAME_BYTES: usize = 65_535;

/// Whether `url` starts with `http://` or `https://`, in any letter case,
/// as a `url` and a `base_url` must. The plan checks a literal URL with it,
/// and the HTTP executor a URL as a request resolves it, before a URL parser
/// can read a spelling such as `https:host` or `http:/host` as
/// `https://host/` or `http://host/`.
pub fn has_http_scheme_prefix(url: &str) -> bool {
    ["http://", "https://"].iter().any(|prefix| {
        url.as_bytes()
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
    })
}

/// Whether `value` is a host with an optional port, as a request's `Host`
/// header must be. `value` is already trimmed of leading and trailing spaces
/// and tabs. `vush validate` and the HTTP client both check a `Host` with
/// this, so they agree on every value.
///
/// The host follows RFC 3986 §3.2.2. It is either `[`, an IPv6 address that
/// [`std::net::Ipv6Addr`] parses, and `]`, so a zone ID or an IPvFuture
/// literal is refused; or a non-empty reg-name of unreserved bytes
/// (`A-Z a-z 0-9 - . _ ~`) and sub-delims (`! $ & ' ( ) * + , ; =`). An IPv4
/// address is such a reg-name. RFC 3986 also lets a reg-name hold `%` and two
/// hex digits, but `%` is refused here: the HTTP client can't send it as an
/// HTTP/2 `:authority`, and a `Host` must work on every version. With no `@`,
/// a `Host` can't hold a user name or password.
///
/// The host is followed by nothing, or by `:` and one or more ASCII digits
/// whose value is at most 65,535.
pub fn is_host_and_port(value: &str) -> bool {
    let rest = match value.strip_prefix('[') {
        Some(literal) => {
            let Some((address, rest)) = literal.split_once(']') else {
                return false;
            };
            if address.parse::<Ipv6Addr>().is_err() {
                return false;
            }
            rest
        }
        None => {
            let (host, rest) = value.split_at(value.find(':').unwrap_or(value.len()));
            if host.is_empty() || !host.bytes().all(is_reg_name_byte) {
                return false;
            }
            rest
        }
    };
    match rest.strip_prefix(':') {
        None => rest.is_empty(),
        // Digits only: `u16`'s parse alone takes a leading `+`.
        Some(port) => {
            !port.is_empty()
                && port.bytes().all(|byte| byte.is_ascii_digit())
                && port.parse::<u16>().is_ok()
        }
    }
}

/// Whether a byte may appear in a [`is_host_and_port`] reg-name: an RFC 3986
/// unreserved byte or sub-delim.
fn is_reg_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=".contains(&byte)
}

/// Whether an `Expect` header value holds a `100-continue` expectation,
/// which RFC 9110 §10.1.1 says a request without content must not send.
/// `vush validate` and the HTTP client both check an `Expect` with this, so
/// they agree on every value.
///
/// The value is a comma-separated list (RFC 9110 §5.6.1), whose members
/// split only at commas outside a quoted string (§5.6.4). Inside one, a
/// backslash escapes the next byte, so `\"` doesn't end the string, and a
/// string with no closing quote runs to the end of the value. A member is a
/// `100-continue` expectation when its part before any `=` or `;`, trimmed
/// of spaces and tabs, is `100-continue` in any letter case. So
/// `x-note="a, 100-continue"` holds none.
pub fn expects_100_continue(value: &str) -> bool {
    let is_100_continue = |member: &str| {
        let token = member.split(['=', ';']).next().unwrap_or(member);
        token
            .trim_matches([' ', '\t'])
            .eq_ignore_ascii_case("100-continue")
    };
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (at, byte) in value.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if quoted {
            match byte {
                b'\\' => escaped = true,
                b'"' => quoted = false,
                _ => {}
            }
        } else if byte == b'"' {
            quoted = true;
        } else if byte == b',' {
            // A comma is ASCII, so `at` is a char boundary.
            if is_100_continue(&value[start..at]) {
                return true;
            }
            start = at + 1;
        }
    }
    is_100_continue(&value[start..])
}

const METHOD_EXPECTED: &str = "an HTTP method such as GET, POST or M-SEARCH (uppercase A-Z, 0-9 and -, starting with a letter)";

/// One step of a step list.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Boxed because a request is much larger than the other variants.
    Request(Box<RequestStep>),
    Wait(Duration),
    If(IfStep),
    Repeat(RepeatStep),
}

/// An HTTP method: `[A-Z][A-Z0-9-]*`. Any method is allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpMethod(String);

impl HttpMethod {
    /// The method as written, e.g. `GET`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the method is GET, HEAD, PUT, DELETE, OPTIONS or TRACE.
    pub fn is_idempotent(&self) -> bool {
        matches!(
            self.0.as_str(),
            "GET" | "HEAD" | "PUT" | "DELETE" | "OPTIONS" | "TRACE"
        )
    }
}

impl FromStr for HttpMethod {
    type Err = ValueError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut bytes = text.bytes();
        let valid = bytes.next().is_some_and(|b| b.is_ascii_uppercase())
            && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-');
        if valid {
            Ok(HttpMethod(text.to_owned()))
        } else {
            Err(ValueError {
                expected: METHOD_EXPECTED,
                input: text.to_owned(),
            })
        }
    }
}

/// Where a request goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestTarget {
    /// Joined to `base_url`.
    Path(Template),
    /// Used as written.
    Url(Template),
}

/// A request body.
#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    Json(JsonTemplate),
    Text(Template),
    Form(Vec<(String, Template)>),
}

/// A JSON value whose string values (not keys) may contain variable references.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonTemplate {
    Null,
    Bool(bool),
    Number(JsonNumber),
    String(Template),
    Array(Vec<JsonTemplate>),
    /// Member order is kept.
    Object(Vec<(String, JsonTemplate)>),
}

/// An HTTP request step. Every default is already applied.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestStep {
    /// A static metrics label.
    pub name: Option<String>,
    pub method: HttpMethod,
    pub target: RequestTarget,
    pub query: Vec<(String, Template)>,
    pub headers: Vec<(String, Template)>,
    pub body: Option<Body>,
    /// The timeout of one physical attempt.
    pub timeout: Duration,
    /// Whether a failure of this step ends the iteration.
    pub required: bool,
    pub retry: Option<RetryPolicy>,
    pub expect: Expect,
    pub extract: Vec<Extraction>,
}

/// Retries of one request step. Every attempt counts as a physical attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts, including the first: 2 to `MAX_RETRY_ATTEMPTS`.
    pub attempts: u32,
    /// A fixed delay between attempts.
    pub backoff: Duration,
    /// Allow retrying any method other than GET, HEAD, PUT, DELETE, OPTIONS and TRACE.
    pub allow_non_idempotent: bool,
}

/// What a response must satisfy for the step to pass.
#[derive(Debug, Clone, PartialEq)]
pub struct Expect {
    pub status: StatusMatch,
    pub body_contains: Option<Template>,
    pub json: Vec<JsonAssertion>,
}

impl Default for Expect {
    fn default() -> Self {
        Self {
            status: StatusMatch::AnySuccess,
            body_contains: None,
            json: Vec::new(),
        }
    }
}

/// Which status codes pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusMatch {
    /// Any 2xx or 3xx.
    AnySuccess,
    OneOf(Vec<u16>),
}

/// A check on one value in a JSON response body.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonAssertion {
    pub path: JsonPath,
    pub op: Comparison,
}

/// A value taken from a response and stored in a variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extraction {
    /// A bare variable name. The scope is decided by where the step runs.
    pub var: String,
    pub source: ExtractSource,
}

/// Where an extracted value comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtractSource {
    JsonPath(JsonPath),
    Header(String),
}

/// A conditional step.
#[derive(Debug, Clone, PartialEq)]
pub struct IfStep {
    pub when: Condition,
    pub then: Vec<Step>,
    /// The `else` steps.
    pub otherwise: Vec<Step>,
}

/// A bounded loop over steps.
#[derive(Debug, Clone, PartialEq)]
pub struct RepeatStep {
    /// How many times the steps run, 1 or more.
    pub count: NonZeroU32,
    /// A time limit for the whole loop.
    pub deadline: Duration,
    pub steps: Vec<Step>,
}

/// A condition on variables, for [`IfStep`].
#[derive(Debug, Clone, PartialEq)]
pub enum Condition {
    Compare { var: VarRef, op: Comparison },
    All(Vec<Condition>),
    Any(Vec<Condition>),
    Not(Box<Condition>),
}

/// A comparison of one value.
#[derive(Debug, Clone, PartialEq)]
pub enum Comparison {
    Exists(bool),
    Equals(Scalar),
    NotEquals(Scalar),
    Gt(JsonNumber),
    Gte(JsonNumber),
    Lt(JsonNumber),
    Lte(JsonNumber),
    Contains(Template),
}

/// A JSON scalar, with variable references allowed in strings.
#[derive(Debug, Clone, PartialEq)]
pub enum Scalar {
    Null,
    Bool(bool),
    Number(JsonNumber),
    String(Template),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ruling R114. The plan and the HTTP executor share this check, so a
    /// URL a request resolves to passes only as its literal spelling would.
    #[test]
    fn a_url_needs_an_http_or_https_prefix_in_any_case() {
        for url in [
            "http://h",
            "https://h/p",
            "HTTP://H",
            "Https://h",
            "http://",
        ] {
            assert!(has_http_scheme_prefix(url), "{url:?}");
        }
        for url in [
            "https:h",
            "https:/h",
            "http:\\\\h",
            " http://h",
            "\thttps://h",
            "ftp://h",
            "h",
            "",
            "http:",
        ] {
            assert!(!has_http_scheme_prefix(url), "{url:?}");
        }
    }

    #[test]
    fn step_defaults_match_schema() {
        assert_eq!(
            Expect::default(),
            Expect {
                status: StatusMatch::AnySuccess,
                body_contains: None,
                json: vec![]
            }
        );
        assert_eq!(DEFAULT_REPEAT_DEADLINE, Duration::from_secs(60));
        assert_eq!(DEFAULT_RETRY_BACKOFF, Duration::from_millis(100));
    }

    #[test]
    fn idempotent_methods_are_the_six() {
        for text in ["GET", "HEAD", "PUT", "DELETE", "OPTIONS", "TRACE"] {
            assert!(
                text.parse::<HttpMethod>().unwrap().is_idempotent(),
                "{text}"
            );
        }
        for text in ["POST", "PATCH", "PURGE", "M-SEARCH"] {
            assert!(
                !text.parse::<HttpMethod>().unwrap().is_idempotent(),
                "{text}"
            );
        }
    }

    #[test]
    fn http_methods_parse() {
        for text in ["GET", "POST", "PURGE", "M-SEARCH", "A1"] {
            assert_eq!(text.parse::<HttpMethod>().unwrap().as_str(), text);
        }
    }

    #[test]
    fn invalid_http_methods_are_rejected() {
        for text in ["", "get", "Get", "G T", "1GET", "-GET", "GÉT"] {
            assert!(text.parse::<HttpMethod>().is_err(), "{text}");
        }
    }

    /// Hosts with an optional port: names, IPv4 and bracketed IPv6.
    const VALID_HOSTS: [&str; 16] = [
        "[::1]",
        "[::1]:8080",
        "[::ffff:1.2.3.4]",
        "[1:2:3:4:5:6:7::]:80",
        "[FE80::1]",
        "127.0.0.1:80",
        "example.test",
        "Example.TEST:8443",
        "h:0",
        "h:65535",
        "h:00080",
        "*",
        "a,b",
        "a-b.c_d~e",
        "!$&'()*+,;=",
        "0",
    ];

    #[test]
    fn hosts_with_an_optional_port_pass() {
        for host in VALID_HOSTS {
            assert!(is_host_and_port(host), "{host:?}");
        }
    }

    #[test]
    fn malformed_hosts_are_refused() {
        for host in [
            // Brackets hold exactly one IPv6 address and sit only at the ends.
            "[]",
            "[example.test]",
            "[1.2.3.4]",
            "a[bc]",
            "[::1",
            "::1]",
            "[::1]x",
            "[::1]]",
            "[[::1]]",
            "[::1]:",
            "[::1]:abc",
            "x[::1]",
            // No zone ID, and no IPvFuture.
            "[fe80::1%25eth0]",
            "[fe80::1%eth0]",
            "[v1.x]",
            // `%` is refused, even with two hex digits.
            "a%2",
            "a%zz",
            "a%2Fb",
            "a%20b",
            "%41",
            // Other bytes a reg-name can't hold.
            "a b",
            "a/b",
            "h?q",
            "h#f",
            "user@host",
            "u:p@h",
            "é",
            "a\"b",
            // The host is never empty.
            ":80",
            "",
            // The port is digits only, and fits a u16.
            "h:",
            "h:abc",
            "h:99999",
            "h:65536",
            "h:-1",
            "h:+80",
            "h:8 0",
            "h:80:80",
            "h::80",
        ] {
            assert!(!is_host_and_port(host), "{host:?}");
        }
    }

    #[test]
    fn a_100_continue_member_is_found_in_any_case_and_place() {
        for value in [
            "100-continue",
            "100-Continue",
            "100-CONTINUE",
            " \t100-continue\t ",
            "foo, 100-Continue",
            "100-continue,foo",
            "foo,,100-continue",
            "100-continue=1",
            "100-continue ; x=1",
            "foo=bar, 100-continue;q",
        ] {
            assert!(expects_100_continue(value), "{value:?}");
        }
        for value in [
            "",
            "foo",
            "foo=100-continue",
            "foo; 100-continue",
            "x100-continue",
            "100-continuex",
            "100 continue",
            "\"100-continue\"",
            "100-continue\r",
        ] {
            assert!(!expects_100_continue(value), "{value:?}");
        }
    }

    /// RFC 9110 §5.6.1 and §5.6.4: a comma inside a quoted string doesn't
    /// end a member, and a backslash there escapes the next byte.
    #[test]
    fn a_comma_inside_a_quoted_string_doesnt_split_the_list() {
        for value in [
            // A genuine member after the closing quote.
            r#"x-note="alpha", 100-continue"#,
            // An escaped backslash, then the closing quote, then a member.
            r#"x-note="a\\", 100-continue"#,
        ] {
            assert!(expects_100_continue(value), "{value:?}");
        }
        for value in [
            r#"x-note="alpha, 100-continue, beta""#,
            // Escaped quotes don't end the string.
            r#"x-note="a \"b, 100-continue\" c""#,
            // An unterminated quoted string runs to the end.
            r#"x-note="a, 100-continue"#,
            // So does one whose only closing quote is escaped.
            r#"x-note="a\", 100-continue"#,
        ] {
            assert!(!expects_100_continue(value), "{value:?}");
        }
    }

    /// Every ASCII byte, between two letters, passes exactly when it is an
    /// RFC 3986 unreserved byte or sub-delim.
    #[test]
    fn reg_names_hold_unreserved_bytes_and_sub_delims_only() {
        let allowed = |byte: u8| {
            byte.is_ascii_alphanumeric()
                || b"-._~".contains(&byte)
                || b"!$&'()*+,;=".contains(&byte)
        };
        for byte in 0u8..=0x7f {
            let host = format!("a{}b", char::from(byte));
            assert_eq!(is_host_and_port(&host), allowed(byte), "byte {byte:#04x}");
            let alone = char::from(byte).to_string();
            assert_eq!(is_host_and_port(&alone), allowed(byte), "byte {byte:#04x}");
        }
        for byte in 0x80u8..=0xff {
            let host = format!("a{}b", char::from(byte));
            assert!(!is_host_and_port(&host), "byte {byte:#04x}");
        }
    }

    #[test]
    fn ports_run_from_0_to_65535() {
        for port in [0u32, 1, 80, 8443, 65_535] {
            assert!(is_host_and_port(&format!("h:{port}")), "{port}");
            assert!(is_host_and_port(&format!("[::1]:{port}")), "{port}");
        }
        for port in [65_536u32, 99_999, 1_000_000] {
            assert!(!is_host_and_port(&format!("h:{port}")), "{port}");
            assert!(!is_host_and_port(&format!("[::1]:{port}")), "{port}");
        }
    }
}
