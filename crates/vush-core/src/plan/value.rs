//! Text-form value types: durations, rates, sizes and percentages, plus `JsonNumber`.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

/// A text value that does not match the syntax its position requires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueError {
    /// What the position accepts, e.g. `a duration such as 500ms, 5s, 5m or 1h30m`.
    pub expected: &'static str,
    /// The rejected text, verbatim. `Display` bounds and escapes it, because it
    /// can hold text that followed a typo, such as credentials or a whole body.
    pub input: String,
}

/// How many characters of [`ValueError::input`] `Display` prints.
const DISPLAY_INPUT_LIMIT: usize = 64;

impl fmt::Display for ValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid value \"")?;
        let mut chars = self.input.chars();
        for c in chars.by_ref().take(DISPLAY_INPUT_LIMIT) {
            write!(f, "{}", c.escape_debug())?;
        }
        if chars.next().is_some() {
            f.write_str("…")?;
        }
        write!(f, "\": expected {}", self.expected)
    }
}

impl std::error::Error for ValueError {}

fn invalid(expected: &'static str, input: &str) -> ValueError {
    ValueError {
        expected,
        input: input.to_owned(),
    }
}

/// Splits leading ASCII digits off `text` and parses them as a `u64`.
///
/// Returns `None` when there are no leading digits or the value overflows.
/// Only ASCII digits are ever handed to `u64::from_str`, because it also
/// accepts a leading `+`.
fn split_digits(text: &str) -> Option<(u64, &str)> {
    let end = text
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, rest) = text.split_at(end);
    if digits.is_empty() {
        return None;
    }
    Some((digits.parse().ok()?, rest))
}

/// Parses `text` as a `u64` made only of ASCII digits.
fn parse_whole(text: &str) -> Option<u64> {
    match split_digits(text)? {
        (value, "") => Some(value),
        _ => None,
    }
}

/// Parses a duration such as `500ms`, `5m` or `1h30m`.
///
/// The text is one or more `<integer><unit>` parts with units `h`, `m`, `s`
/// and `ms`, in strictly descending order. The total must fit in a `u64`
/// number of milliseconds.
pub fn parse_duration(text: &str) -> Result<Duration, ValueError> {
    duration_millis(text)
        .map(Duration::from_millis)
        .ok_or_else(|| invalid("a duration such as 500ms, 5s, 5m or 1h30m", text))
}

/// Splits a leading duration unit off `text`.
///
/// Returns the unit's rank (`h` first, `ms` last), its size in milliseconds and
/// the remaining text. `ms` is tried before `m` so that `5ms` is not read as `5m`
/// followed by `s`.
fn split_duration_unit(text: &str) -> Option<(u8, u64, &str)> {
    let units = [
        ("ms", 3, 1),
        ("h", 0, 3_600_000),
        ("m", 1, 60_000),
        ("s", 2, 1_000),
    ];
    units.into_iter().find_map(|(suffix, rank, millis)| {
        text.strip_prefix(suffix).map(|rest| (rank, millis, rest))
    })
}

fn duration_millis(text: &str) -> Option<u64> {
    let mut rest = text;
    let mut total: u64 = 0;
    // Units rank h < m < s < ms; each part must rank after the previous one.
    let mut min_rank = 0;
    loop {
        let (count, after) = split_digits(rest)?;
        let (rank, factor, after) = split_duration_unit(after)?;
        if rank < min_rank {
            return None;
        }
        min_rank = rank + 1;
        total = total.checked_add(count.checked_mul(factor)?)?;
        if after.is_empty() {
            return Some(total);
        }
        rest = after;
    }
}

/// The longest duration a plan accepts: 30 days.
pub const MAX_DURATION: Duration = Duration::from_secs(2_592_000);

/// The time unit a [`Rate`] is counted per.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateUnit {
    Second,
    Minute,
    Hour,
}

/// A whole-number rate such as `20/s`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate {
    pub count: u64,
    pub per: RateUnit,
}

impl FromStr for Rate {
    type Err = ValueError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let rate = || {
            let (count, unit) = text.split_once('/')?;
            let per = match unit {
                "s" => RateUnit::Second,
                "m" => RateUnit::Minute,
                "h" => RateUnit::Hour,
                _ => return None,
            };
            Some(Rate {
                count: parse_whole(count)?,
                per,
            })
        };
        rate().ok_or_else(|| invalid("a rate such as 20/s, 300/m or 5/h", text))
    }
}

/// A size in bytes, such as `1MiB` or `500KB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSize(pub u64);

impl FromStr for ByteSize {
    type Err = ValueError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let size = || {
            let (count, unit) = split_digits(text)?;
            let factor: u64 = match unit {
                "B" => 1,
                "KB" => 1_000,
                "MB" => 1_000_000,
                "GB" => 1_000_000_000,
                "KiB" => 1 << 10,
                "MiB" => 1 << 20,
                "GiB" => 1 << 30,
                _ => return None,
            };
            count.checked_mul(factor).map(ByteSize)
        };
        size().ok_or_else(|| invalid("a size such as 512B, 500KB, 2MB or 1MiB", text))
    }
}

/// A percentage from 0 to 100, stored as integer parts per million.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ratio {
    ppm: u32,
}

impl Ratio {
    /// The ratio in parts per million: `1%` is `10_000`, `100%` is `1_000_000`.
    pub fn parts_per_million(self) -> u32 {
        self.ppm
    }
}

impl FromStr for Ratio {
    type Err = ValueError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let ratio = || {
            let body = text.strip_suffix('%')?;
            let (whole, fraction) = match body.split_once('.') {
                Some((whole, fraction)) => (whole, Some(fraction)),
                None => (body, None),
            };
            // Up to four decimals, so the value is a whole number of parts per million.
            let fraction_ppm = match fraction {
                None => 0,
                Some(digits) if (1..=4).contains(&digits.len()) => {
                    parse_whole(digits)? * 10u64.pow(4 - digits.len() as u32)
                }
                Some(_) => return None,
            };
            let ppm = parse_whole(whole)?
                .checked_mul(10_000)?
                .checked_add(fraction_ppm)?;
            if ppm > 1_000_000 {
                return None;
            }
            Some(Ratio { ppm: ppm as u32 })
        };
        ratio().ok_or_else(|| {
            invalid(
                "a percentage from 0% to 100% with up to 4 decimals, such as 1% or 0.5%",
                text,
            )
        })
    }
}

/// A JSON number, keeping integers exact.
///
/// Adapters build these the same way so equal files give equal plans: `Int`
/// when an integer fits `i64`, `UInt` only above `i64::MAX`, `Float` for a
/// number written with a fraction or exponent. An integer too large for `u64`
/// is rejected, never stored as `Float`.
///
/// Equality is structural, for comparing plans. Comparing a response value
/// against a `JsonNumber` must be numeric.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JsonNumber {
    Int(i64),
    UInt(u64),
    Float(f64),
}

impl JsonNumber {
    /// `None` when `text` isn't a JSON number. `Err` when it is one, but
    /// can't be held exactly: see [`NumberProblem`]. A number with a
    /// fraction or an exponent is read as the nearest `f64`, however many
    /// digits it has.
    pub fn parse(text: &str) -> Option<Result<JsonNumber, NumberProblem>> {
        let (length, is_float) = Self::scan(text.as_bytes())?;
        if length != text.len() {
            return None;
        }
        if is_float {
            return Some(float(text));
        }
        if let Ok(value) = text.parse::<i64>() {
            return Some(Ok(JsonNumber::Int(value)));
        }
        Some(match text.parse::<u64>() {
            Ok(value) => Ok(JsonNumber::UInt(value)),
            Err(_) => Err(NumberProblem::OutOfRange),
        })
    }

    /// Checks JSON's number grammar without converting the number: how many
    /// bytes the number at the start of `bytes` takes, and whether it has a
    /// fraction or an exponent. `None` when no number starts there. It stops
    /// where the number ends, whatever comes next.
    pub(crate) fn scan(bytes: &[u8]) -> Option<(usize, bool)> {
        // One optional minus sign. JSON's grammar has no leading plus.
        let mut i = usize::from(bytes.first() == Some(&b'-'));
        match bytes.get(i)? {
            b'0' => i += 1,
            b'1'..=b'9' => i += digits(&bytes[i..]),
            _ => return None,
        }
        let mut is_float = false;
        if bytes.get(i) == Some(&b'.') {
            let n = digits(&bytes[i + 1..]);
            if n == 0 {
                return None;
            }
            i += 1 + n;
            is_float = true;
        }
        if matches!(bytes.get(i), Some(b'e' | b'E')) {
            let mut j = i + 1;
            if matches!(bytes.get(j), Some(b'+' | b'-')) {
                j += 1;
            }
            let n = digits(&bytes[j..]);
            if n == 0 {
                return None;
            }
            i = j + n;
            is_float = true;
        }
        Some((i, is_float))
    }
}

/// Length of the run of ASCII digits at the start of `bytes`.
fn digits(bytes: &[u8]) -> usize {
    bytes.iter().take_while(|b| b.is_ascii_digit()).count()
}

/// The JSON number `text`, which has a fraction or an exponent, as the
/// nearest `f64`, or `TooLarge` when that isn't finite.
///
/// Rust's parser reads such text exactly when its exponent, without leading
/// zeros, is below 100,000, so that text goes to it as it is. It stops
/// reading a larger exponent at about 655,360, but the digits before it can
/// make up for more: `0.`, 699,999 zeros and `1e700000` is exactly 1. So
/// for those, the value is first written as `0.d…d` times 10 to the power
/// `scale`, with a first digit that isn't 0. At a `scale` of 310 or more it
/// is at least 10^309, too large; at -324 or less it is below 10^-324,
/// which rounds to zero. Between, that form, with its small exponent, goes
/// to Rust's parser.
fn float(text: &str) -> Result<JsonNumber, NumberProblem> {
    let (significand, exponent) = text.split_once(['e', 'E']).unwrap_or((text, ""));
    let (minus, exponent) = match exponent.strip_prefix('-') {
        Some(exponent) => (true, exponent),
        None => (false, exponent.strip_prefix('+').unwrap_or(exponent)),
    };
    let exponent = exponent.trim_start_matches('0');
    if exponent.len() < 6 {
        return nearest(text);
    }
    // Saturating at `i64::MAX`, which is far past both limits, whatever a
    // text's length adds to it below.
    let magnitude = exponent.bytes().fold(0_i64, |sum, digit| {
        sum.saturating_mul(10)
            .saturating_add(i64::from(digit - b'0'))
    });
    let exponent = if minus { -magnitude } else { magnitude };
    let (negative, significand) = match significand.strip_prefix('-') {
        Some(significand) => (true, significand),
        None => (false, significand),
    };
    let zero = Ok(JsonNumber::Float(if negative { -0.0 } else { 0.0 }));
    let (whole, fraction) = significand.split_once('.').unwrap_or((significand, ""));
    let digits = whole.bytes().chain(fraction.bytes());
    let Some(first) = digits.clone().position(|digit| digit != b'0') else {
        return zero;
    };
    // Where the point goes, counted from just before the first digit that
    // isn't 0. A text's length fits `i64`.
    let point = whole.len() as i64 - first as i64;
    let scale = exponent.saturating_add(point);
    if scale >= 310 {
        return Err(NumberProblem::TooLarge);
    }
    if scale <= -324 {
        return zero;
    }
    // The digits from the first that isn't 0 to the last that isn't 0:
    // zeros past the last change nothing, so they are neither copied nor
    // counted in the space the copy takes.
    let significant = digits
        .clone()
        .skip(first)
        .enumerate()
        .filter(|&(_, digit)| digit != b'0')
        .last()
        .map_or(0, |(at, _)| at + 1);
    let mut normal = String::with_capacity(significant + 24);
    if negative {
        normal.push('-');
    }
    normal.push_str("0.");
    normal.extend(digits.skip(first).take(significant).map(char::from));
    normal.push('e');
    normal.push_str(&scale.to_string());
    nearest(&normal)
}

/// `text`, which Rust's parser reads exactly, as the nearest `f64`, or
/// `TooLarge` when that isn't finite.
fn nearest(text: &str) -> Result<JsonNumber, NumberProblem> {
    match text.parse::<f64>() {
        Ok(value) if value.is_finite() => Ok(JsonNumber::Float(value)),
        _ => Err(NumberProblem::TooLarge),
    }
}

/// Why a well-formed number can't be kept exactly.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NumberProblem {
    /// An integer outside what `i64` and `u64` hold.
    OutOfRange,
    /// A number too large for a finite `f64`.
    TooLarge,
}

impl NumberProblem {
    /// Plain text for a number that [`JsonNumber::parse`] gave `Err` for,
    /// which is a JSON number that can't be held exactly. Text that isn't a
    /// JSON number gives `None` there, and has no problem to describe.
    pub fn message(self) -> &'static str {
        match self {
            NumberProblem::OutOfRange => "integer outside the supported range",
            NumberProblem::TooLarge => "number too large",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use JsonNumber::{Float, Int, UInt};
    use std::time::Duration;

    #[test]
    fn value_error_display_is_bounded_and_escaped() {
        let short = ValueError {
            expected: "x",
            input: "5".to_string(),
        };
        assert_eq!(short.to_string(), "invalid value \"5\": expected x");

        let exact = ValueError {
            expected: "x",
            input: "a".repeat(64),
        };
        assert!(!exact.to_string().contains('…'));

        let long = ValueError {
            expected: "x",
            input: "a\nb".repeat(1000),
        };
        let text = long.to_string();
        assert!(!text.contains('\n'));
        assert!(text.contains('…'));
        assert!(text.chars().count() < 200);
    }

    #[test]
    fn max_duration_is_thirty_days() {
        assert_eq!(MAX_DURATION, Duration::from_secs(2_592_000));
        assert_eq!(parse_duration("720h").unwrap(), MAX_DURATION);
    }

    #[test]
    fn durations_parse_to_exact_values() {
        let cases = [
            ("500ms", Duration::from_millis(500)),
            ("5s", Duration::from_secs(5)),
            ("5m", Duration::from_secs(300)),
            ("2h", Duration::from_secs(7200)),
            ("1h30m", Duration::from_secs(5400)),
            ("1s500ms", Duration::from_millis(1500)),
            ("1m5ms", Duration::from_millis(60_005)),
            ("0s", Duration::ZERO),
            ("18446744073709551615ms", Duration::from_millis(u64::MAX)),
            ("5124095576030h25m51s615ms", Duration::from_millis(u64::MAX)),
            ("05m", Duration::from_secs(300)),
        ];
        for (text, want) in cases {
            assert_eq!(parse_duration(text), Ok(want), "{text}");
        }
    }

    #[test]
    fn invalid_durations_are_rejected() {
        for text in [
            "",
            "5",
            "s",
            "ms",
            "1.5s",
            "5 m",
            " 5m",
            "5m ",
            "+5m",
            "-5m",
            "５m",
            "5d",
            "5M",
            "5mss",
            "30m1h",
            "1ms5m",
            "1m1m",
            "1h30",
            "18446744073709551616ms",
            "5124095576031h",
            "5124095576030h26m",
        ] {
            assert!(parse_duration(text).is_err(), "{text}");
        }
    }

    #[test]
    fn rates_parse_to_count_and_unit() {
        let cases = [
            ("20/s", 20, RateUnit::Second),
            ("300/m", 300, RateUnit::Minute),
            ("5/h", 5, RateUnit::Hour),
            ("0/s", 0, RateUnit::Second),
            ("18446744073709551615/s", u64::MAX, RateUnit::Second),
        ];
        for (text, count, per) in cases {
            assert_eq!(text.parse::<Rate>(), Ok(Rate { count, per }), "{text}");
        }
    }

    #[test]
    fn invalid_rates_are_rejected() {
        for text in [
            "",
            "20",
            "/s",
            "20/",
            "0.5/s",
            "20/d",
            "20/S",
            "20 /s",
            "20/ s",
            "+20/s",
            "-20/s",
            "２０/s",
            "18446744073709551616/s",
        ] {
            assert!(text.parse::<Rate>().is_err(), "{text}");
        }
    }

    #[test]
    fn sizes_parse_to_bytes() {
        let cases = [
            ("0B", 0),
            ("512B", 512),
            ("500KB", 500_000),
            ("2MB", 2_000_000),
            ("1GB", 1_000_000_000),
            ("64KiB", 65_536),
            ("1MiB", 1_048_576),
            ("1GiB", 1_073_741_824),
            ("18446744073709551615B", u64::MAX),
            ("17179869183GiB", 17_179_869_183 << 30),
        ];
        for (text, want) in cases {
            assert_eq!(text.parse::<ByteSize>(), Ok(ByteSize(want)), "{text}");
        }
    }

    #[test]
    fn invalid_sizes_are_rejected() {
        for text in [
            "",
            "1024",
            "MB",
            "1.5MB",
            "1 MB",
            "1mb",
            "1Mb",
            "+1MB",
            "-1B",
            "18446744073709551616B",
            "17179869184GiB",
        ] {
            assert!(text.parse::<ByteSize>().is_err(), "{text}");
        }
    }

    #[test]
    fn percentages_parse_to_parts_per_million() {
        let cases = [
            ("0%", 0),
            ("1%", 10_000),
            ("0.5%", 5_000),
            ("12.25%", 122_500),
            ("99.9999%", 999_999),
            ("0.0001%", 1),
            ("100%", 1_000_000),
            ("100.0000%", 1_000_000),
        ];
        for (text, want) in cases {
            assert_eq!(
                text.parse::<Ratio>().unwrap().parts_per_million(),
                want,
                "{text}"
            );
        }
    }

    #[test]
    fn invalid_percentages_are_rejected() {
        for text in [
            "",
            "%",
            "1",
            "0.01",
            "101%",
            "100.0001%",
            "0.00001%",
            "-1%",
            "+1%",
            ".5%",
            "1.%",
            "1 %",
            "１%",
            "99999999999%",
            "1844674407370956%",
        ] {
            assert!(text.parse::<Ratio>().is_err(), "{text}");
        }
    }

    #[test]
    fn numbers_keep_their_exact_variant() {
        for (text, want) in [
            ("0", Int(0)),
            ("-0", Int(0)),
            ("2", Int(2)),
            ("-3", Int(-3)),
            ("9223372036854775807", Int(i64::MAX)),
            ("-9223372036854775808", Int(i64::MIN)),
            ("9223372036854775808", UInt(1 << 63)),
            ("18446744073709551615", UInt(u64::MAX)),
            ("2.5", Float(2.5)),
            ("-2.5", Float(-2.5)),
            ("0.15", Float(0.15)),
            ("1e3", Float(1000.0)),
            ("1E+2", Float(100.0)),
            ("1e-2", Float(0.01)),
            ("1e-400", Float(0.0)),
        ] {
            assert_eq!(JsonNumber::parse(text), Some(Ok(want)), "{text}");
        }
        // -0.0 compares equal to 0.0, so check the sign separately.
        let Some(Ok(Float(value))) = JsonNumber::parse("-0.0") else {
            panic!("not a float")
        };
        assert!(value == 0.0 && value.is_sign_negative());
    }

    #[test]
    fn numbers_out_of_range_are_problems_never_floats() {
        for text in [
            "18446744073709551616",
            "-9223372036854775809",
            "123456789012345678901234567890",
        ] {
            assert_eq!(
                JsonNumber::parse(text),
                Some(Err(NumberProblem::OutOfRange)),
                "{text}"
            );
        }
        for text in ["1e999", "-1e999", "1.5e400"] {
            assert_eq!(
                JsonNumber::parse(text),
                Some(Err(NumberProblem::TooLarge)),
                "{text}"
            );
        }
        assert!(
            NumberProblem::OutOfRange
                .message()
                .contains("outside the supported range")
        );
        assert!(NumberProblem::TooLarge.message().contains("too large"));
    }

    /// Codex's first review of P3.3. Rust's parser stops reading an
    /// exponent at about 655,360, so a long number whose digits make up for
    /// a larger exponent read wrongly: `0.`, 699,999 zeros and `1e700000`,
    /// which is exactly 1, read as 0. A float now reads as its nearest
    /// `f64`, however many digits it has.
    #[test]
    fn a_long_number_reads_as_its_nearest_f64() {
        let zeros = "0".repeat(699_999);
        let some = "0".repeat(100_000);
        let too_large = Err(NumberProblem::TooLarge);
        let rows = [
            (format!("0.{zeros}1e700000"), Ok(Float(1.0))),
            (format!("-0.{zeros}1e700000"), Ok(Float(-1.0))),
            (format!("1{zeros}e-699999"), Ok(Float(1.0))),
            (format!("0.{zeros}1e699999"), Ok(Float(0.1))),
            (format!("1e0{zeros}1"), Ok(Float(10.0))),
            ("1e700000".to_owned(), too_large),
            ("1e-700000".to_owned(), Ok(Float(0.0))),
            ("1e99999999999999999999999".to_owned(), too_large),
            ("1e-99999999999999999999999".to_owned(), Ok(Float(0.0))),
            ("0e99999999999999999999999".to_owned(), Ok(Float(0.0))),
            // The edges of a finite `f64`, reached through a long exponent.
            (
                format!("0.{some}17976931348623157e100309"),
                Ok(Float(f64::MAX)),
            ),
            (format!("0.{some}18e100309"), too_large),
            (format!("0.{some}1e100310"), too_large),
            (format!("5{some}e-100324"), Ok(Float(f64::from_bits(1)))),
            (format!("1{some}e-100325"), Ok(Float(0.0))),
            // Ordinary numbers read as they did.
            ("0.1".to_owned(), Ok(Float(0.1))),
            ("1e-400".to_owned(), Ok(Float(0.0))),
            ("1.7976931348623157e308".to_owned(), Ok(Float(f64::MAX))),
            ("1.8e308".to_owned(), too_large),
        ];
        for (row, (text, want)) in rows.into_iter().enumerate() {
            assert_eq!(JsonNumber::parse(&text), Some(want), "row {row}");
        }
        // A zero keeps its sign.
        for text in ["-0e99999999999999999999999", "-1e-700000"] {
            let Some(Ok(Float(value))) = JsonNumber::parse(text) else {
                panic!("{text} is a float");
            };
            assert!(value == 0.0 && value.is_sign_negative(), "{text}");
        }
    }

    #[test]
    fn text_outside_the_json_grammar_is_not_a_number() {
        for text in [
            "", "-", "+5", "010", "-010", "00", ".5", "5.", "1e", "1e+", "1.e3", "0x10", "1_000",
            ".inf", "NaN", "Infinity", "1 ", " 1", "1.2.3", "٣", "５",
        ] {
            assert_eq!(JsonNumber::parse(text), None, "{text:?}");
        }
    }
}
