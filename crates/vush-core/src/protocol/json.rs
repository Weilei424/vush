//! A resolved JSON value.

use std::fmt;

use crate::plan::JsonNumber;

/// The most levels of arrays and objects a [`JsonText`] holds, and so the
/// most a `json` body may nest: 128, the outermost counting as one. So `1`
/// nests 0 levels, `[1]` nests 1, and `[[1]]` nests 2. It is `vush-config`'s
/// own limit of 128 levels for a file, and a body sits inside the file's
/// levels, so no body from a file reaches it.
///
/// [`JsonValue::write_compact`], [`JsonText::from_value`] and
/// [`WorkloadPlan::new`](crate::plan::WorkloadPlan::new), for a `json` body
/// template, refuse more. Dropping a [`JsonValue`] still walks every level it
/// has, wherever it drops, so a caller must bound what it builds.
pub const MAX_JSON_DEPTH: usize = 128;

/// A JSON value with every template resolved.
///
/// It mirrors `plan::JsonTemplate`, with each template replaced by its
/// result. An object keeps its members in order, and keeps repeated keys.
/// Only one nested at most [`MAX_JSON_DEPTH`] levels can be written as JSON.
///
/// `Debug` shows only the kind of a value and, for a list or an object, how
/// many members it has: `null`, `<boolean>`, `<number>`, `<string>`,
/// `<list of 2>` and `<object of 3>`. A value can come from a response, so
/// no data, and no object key, is shown.
#[derive(Clone, PartialEq)]
pub enum JsonValue {
    /// `null`.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A number.
    Number(JsonNumber),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<JsonValue>),
    /// An object, as members in their given order.
    Object(Vec<(String, JsonValue)>),
}

impl fmt::Debug for JsonValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("null"),
            Self::Bool(_) => f.write_str("<boolean>"),
            Self::Number(_) => f.write_str("<number>"),
            Self::String(_) => f.write_str("<string>"),
            Self::Array(items) => write!(f, "<list of {}>", items.len()),
            Self::Object(members) => write!(f, "<object of {}>", members.len()),
        }
    }
}

/// Why a value can't be written as JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unencodable {
    /// A `Float` that is NaN or an infinity, which JSON has no way to write.
    NonFinite,
    /// Arrays and objects nested deeper than [`MAX_JSON_DEPTH`].
    TooDeep,
}

impl JsonValue {
    /// Appends the value to `out` as compact JSON.
    ///
    /// Members keep their order. Strings escape `"`, `\` and every character
    /// below U+0020, and write everything else as UTF-8. `Int` and `UInt` are
    /// written exactly. A `Float` is written with the shortest digits that
    /// read back as the same `f64`: with Rust's `Display` below 2^53 in
    /// size, and with an exponent from 2^53 in size, positive or negative, so
    /// its text reads back as the same number, not as another integer.
    ///
    /// A `Float` that is NaN or an infinity, at any depth, fails with
    /// [`Unencodable::NonFinite`], and an array or object past
    /// [`MAX_JSON_DEPTH`] levels with [`Unencodable::TooDeep`], whichever
    /// comes first in the value. `out` is then left part written. It
    /// recurses once for each array or object it enters, and enters none
    /// past the limit, so it never recurses deeper than that, however deep
    /// the value is.
    pub fn write_compact(&self, out: &mut String) -> Result<(), Unencodable> {
        write_within(self, MAX_JSON_DEPTH, out)
    }

    /// The length in bytes of the text [`JsonValue::write_compact`] would
    /// write, or the error it would fail with, worked out without building
    /// the text. It walks the value as `write_compact` does, through the
    /// same code, so the two can't disagree.
    pub(crate) fn written_len(&self) -> Result<u64, Unencodable> {
        let mut count = Count(0);
        write_within(self, MAX_JSON_DEPTH, &mut count)?;
        Ok(count.0)
    }

    /// How many levels of arrays and objects the value nests. It recurses
    /// once for each, so the value's nesting must be bounded first.
    pub(crate) fn depth(&self) -> usize {
        let deepest = match self {
            JsonValue::Array(items) => items.iter().map(JsonValue::depth).max(),
            JsonValue::Object(members) => members.iter().map(|(_, item)| item.depth()).max(),
            _ => return 0,
        };
        1 + deepest.unwrap_or(0)
    }

    /// Whether the value nests at most [`MAX_JSON_DEPTH`] levels of arrays
    /// and objects, as [`JsonValue::write_compact`] counts them. It recurses
    /// once for each array or object it enters, and enters none past the
    /// limit, so it never recurses deeper than that, however deep the value
    /// is.
    pub fn within_depth(&self) -> bool {
        self.nests_within(MAX_JSON_DEPTH)
    }

    /// Whether the value nests at most `levels` levels of arrays and objects,
    /// counted as [`JsonValue::within_depth`] counts them. It recurses once
    /// for each array or object it enters, and enters none past `levels`, so
    /// it never recurses deeper than that, however deep the value is.
    pub(crate) fn nests_within(&self, levels: usize) -> bool {
        match self {
            JsonValue::Array(items) => levels
                .checked_sub(1)
                .is_some_and(|inner| items.iter().all(|item| item.nests_within(inner))),
            JsonValue::Object(members) => levels
                .checked_sub(1)
                .is_some_and(|inner| members.iter().all(|(_, item)| item.nests_within(inner))),
            _ => true,
        }
    }
}

/// One JSON value as compact text, nested at most [`MAX_JSON_DEPTH`] levels,
/// with no number that isn't finite.
///
/// The text holds no whitespace outside its strings. It knows its depth: a
/// scalar nests 0 levels, `[]` 1 and `[[1]]` 2. Every `JsonText` keeps these
/// rules, so an executor can send one as it is.
///
/// `Debug` shows only the length of the text, since it can come from a
/// response.
#[derive(Clone, PartialEq, Eq)]
pub struct JsonText {
    text: String,
    depth: usize,
}

impl JsonText {
    /// `value` written as [`JsonValue::write_compact`] writes it, and failing
    /// as it does.
    pub fn from_value(value: &JsonValue) -> Result<JsonText, Unencodable> {
        let mut text = String::new();
        value.write_compact(&mut text)?;
        Ok(JsonText::trusted(text, value.depth()))
    }

    /// The text `text`, which nests `depth` levels. For core's own writers,
    /// which keep the type's rules.
    pub(crate) fn trusted(text: String, depth: usize) -> JsonText {
        debug_assert!(depth <= MAX_JSON_DEPTH);
        JsonText { text, depth }
    }

    /// The JSON text.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// How many levels of arrays and objects the value nests.
    pub fn depth(&self) -> usize {
        self.depth
    }
}

impl fmt::Debug for JsonText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JsonText(<{} bytes>)", self.text.len())
    }
}

/// Where JSON text goes: a string that keeps it, or a [`Count`] of its
/// bytes.
trait Out {
    fn push_str(&mut self, text: &str);
    fn push(&mut self, c: char);
}

impl Out for String {
    fn push_str(&mut self, text: &str) {
        String::push_str(self, text);
    }

    fn push(&mut self, c: char) {
        String::push(self, c);
    }
}

/// The bytes of the text written to it, which it doesn't keep.
struct Count(u64);

impl Out for Count {
    fn push_str(&mut self, text: &str) {
        self.0 = self.0.saturating_add(text.len() as u64);
    }

    fn push(&mut self, c: char) {
        self.0 = self.0.saturating_add(c.len_utf8() as u64);
    }
}

/// The length in bytes of `text` as a JSON string writes it, escaped, and
/// without its quotes.
pub(crate) fn escaped_len(text: &str) -> u64 {
    let mut count = Count(0);
    escaped(text, &mut count);
    count.0
}

/// 2^53: a float of this magnitude or more is written with an exponent.
const EXPONENT_FROM: f64 = 9_007_199_254_740_992.0;

/// [`JsonValue::write_compact`], with `levels` the arrays and objects
/// `value` may still nest, writing to `out`.
fn write_within(value: &JsonValue, levels: usize, out: &mut impl Out) -> Result<(), Unencodable> {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(true) => out.push_str("true"),
        JsonValue::Bool(false) => out.push_str("false"),
        JsonValue::Number(JsonNumber::Int(n)) => out.push_str(&n.to_string()),
        JsonValue::Number(JsonNumber::UInt(n)) => out.push_str(&n.to_string()),
        JsonValue::Number(JsonNumber::Float(n)) if !n.is_finite() => {
            return Err(Unencodable::NonFinite);
        }
        // From 2^53 up every float is an integer, and `Display`'s digits
        // would read back as an integer that may be another one.
        JsonValue::Number(JsonNumber::Float(n)) if n.abs() >= EXPONENT_FROM => {
            out.push_str(&format!("{n:e}"));
        }
        JsonValue::Number(JsonNumber::Float(n)) => out.push_str(&n.to_string()),
        JsonValue::String(text) => string(text, out),
        JsonValue::Array(items) => {
            let inner = levels.checked_sub(1).ok_or(Unencodable::TooDeep)?;
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_within(item, inner, out)?;
            }
            out.push(']');
        }
        JsonValue::Object(members) => {
            let inner = levels.checked_sub(1).ok_or(Unencodable::TooDeep)?;
            out.push('{');
            for (i, (key, item)) in members.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                string(key, out);
                out.push(':');
                write_within(item, inner, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Appends `text` to `out` as a JSON string, quoted and escaped.
pub(crate) fn write_string(text: &str, out: &mut String) {
    string(text, out);
}

/// Writes `text` to `out` as a JSON string, quoted.
fn string(text: &str, out: &mut impl Out) {
    out.push('"');
    escaped(text, out);
    out.push('"');
}

/// Writes `text` to `out` escaped, as inside a JSON string's quotes:
/// `"`, `\` and every character below U+0020 are escaped, and everything
/// else is written as UTF-8.
fn escaped(text: &str, out: &mut impl Out) {
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `1` inside `levels` arrays, or objects with the key `a`, built with a
    /// loop.
    fn nested(levels: usize, object: bool) -> JsonValue {
        let mut value = JsonValue::Number(JsonNumber::Int(1));
        for _ in 0..levels {
            value = if object {
                JsonValue::Object(vec![("a".to_owned(), value)])
            } else {
                JsonValue::Array(vec![value])
            };
        }
        value
    }

    /// Drops `value`, which [`nested`] built, one level at a time, with a
    /// loop, since dropping it whole recurses once per level.
    fn take_apart(mut value: JsonValue) {
        loop {
            let inner = match &mut value {
                JsonValue::Array(items) => items.pop(),
                JsonValue::Object(members) => members.pop().map(|(_, item)| item),
                _ => None,
            };
            match inner {
                Some(inner) => value = inner,
                None => return,
            }
        }
    }

    fn int(n: i64) -> JsonValue {
        JsonValue::Number(JsonNumber::Int(n))
    }

    fn string(text: &str) -> JsonValue {
        JsonValue::String(text.to_owned())
    }

    #[test]
    fn json_text_is_compact_with_its_depth() {
        let value = JsonValue::Array(vec![
            JsonValue::Array(vec![int(1)]),
            JsonValue::Object(vec![("a".into(), JsonValue::Array(vec![string("x")]))]),
        ]);
        let text = JsonText::from_value(&value).unwrap();
        assert_eq!(text.as_str(), r#"[[1],{"a":["x"]}]"#);
        assert_eq!(text.depth(), 3);
        assert_eq!(JsonText::from_value(&int(5)).unwrap().depth(), 0);
    }

    #[test]
    fn json_text_refuses_what_write_compact_refuses() {
        let nan = JsonValue::Array(vec![JsonValue::Number(JsonNumber::Float(f64::NAN))]);
        assert_eq!(JsonText::from_value(&nan), Err(Unencodable::NonFinite));
        assert_eq!(
            JsonText::from_value(&nested(129, false)),
            Err(Unencodable::TooDeep)
        );
        let deepest = JsonText::from_value(&nested(128, false)).unwrap();
        assert_eq!(deepest.depth(), 128);
    }

    #[test]
    fn json_text_debug_shows_only_its_length() {
        let text = JsonText::from_value(&string("CANARY-91")).unwrap();
        assert_eq!(format!("{text:?}"), "JsonText(<11 bytes>)");
    }

    #[test]
    fn json_is_compact_with_exact_numbers_and_escapes() {
        let s = |t: &str| JsonValue::String(t.to_owned());
        let value = JsonValue::Object(vec![
            ("s".into(), s("\"\\/\u{8}\u{c}\n\r\t\u{1}\u{1f}é")),
            ("i".into(), JsonValue::Number(JsonNumber::Int(i64::MIN))),
            ("u".into(), JsonValue::Number(JsonNumber::UInt(u64::MAX))),
            ("f".into(), JsonValue::Number(JsonNumber::Float(1.5))),
            ("z".into(), JsonValue::Number(JsonNumber::Float(-0.0))),
            (
                "a".into(),
                JsonValue::Array(vec![
                    JsonValue::Null,
                    JsonValue::Bool(true),
                    JsonValue::Object(vec![]),
                ]),
            ),
        ]);
        let mut out = String::new();
        value.write_compact(&mut out).unwrap();
        assert_eq!(
            out,
            r#"{"s":"\"\\/\b\f\n\r\t\u0001\u001fé","i":-9223372036854775808,"u":18446744073709551615,"f":1.5,"z":-0,"a":[null,true,{}]}"#
        );
    }

    #[test]
    fn non_finite_numbers_fail_at_any_depth() {
        let float = |n: f64| JsonValue::Number(JsonNumber::Float(n));
        for n in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let nested = [
                float(n),
                JsonValue::Array(vec![JsonValue::Null, float(n)]),
                JsonValue::Object(vec![("a".into(), float(1.0)), ("b".into(), float(n))]),
                JsonValue::Object(vec![(
                    "a".into(),
                    JsonValue::Array(vec![JsonValue::Object(vec![("b".into(), float(n))])]),
                )]),
            ];
            for value in nested {
                assert_eq!(
                    value.write_compact(&mut String::new()),
                    Err(Unencodable::NonFinite),
                    "{n} {value:?}"
                );
            }
        }
        let mut out = String::new();
        float(f64::MAX).write_compact(&mut out).unwrap();
        assert_eq!(out, "1.7976931348623157e308");
    }

    /// The text of the float `n`.
    fn written(n: f64) -> String {
        let value = JsonValue::Number(JsonNumber::Float(n));
        let mut out = String::new();
        value.write_compact(&mut out).unwrap();
        assert_eq!(value.written_len(), Ok(out.len() as u64), "{n:e}");
        out
    }

    /// A float's text reads back as the same number, by exact value.
    #[test]
    fn a_floats_text_reads_back_as_the_same_number() {
        let two_53 = 9_007_199_254_740_992.0_f64;
        let numbers = [
            0.0,
            -0.0,
            1.0,
            1.5,
            0.1,
            1e-7,
            1e-300,
            5e-324,
            two_53 - 1.0,
            two_53,
            two_53 + 2.0,
            1000000000000000128.0,
            (1_u64 << 60) as f64,
            1e20,
            u64::MAX as f64,
            f64::MAX,
            f64::MIN,
            -1e20,
        ];
        let mut changed = vec![];
        for n in numbers {
            let text = written(n);
            let same = match JsonNumber::parse(&text) {
                Some(Ok(JsonNumber::Float(back))) => back == n,
                // An integer's text: `n` is integral and below 2^53 then, so
                // it converts exactly.
                Some(Ok(JsonNumber::Int(back))) => {
                    n.fract() == 0.0 && i128::from(back) == n as i128
                }
                Some(Ok(JsonNumber::UInt(back))) => {
                    n.fract() == 0.0 && i128::from(back) == n as i128
                }
                _ => false,
            };
            if !same {
                changed.push((n, text));
            }
        }
        assert!(changed.is_empty(), "{changed:?}");
    }

    /// From 2^53 up, a float is written with an exponent, and below it as
    /// `Display` writes it.
    #[test]
    fn a_float_from_2_to_the_53_up_is_written_with_an_exponent() {
        let rows = [
            (1.0, "1"),
            (1.5, "1.5"),
            (9_007_199_254_740_991.0, "9007199254740991"),
            (-9_007_199_254_740_991.0, "-9007199254740991"),
            (9_007_199_254_740_992.0, "9.007199254740992e15"),
            (-9_007_199_254_740_992.0, "-9.007199254740992e15"),
            (1000000000000000128.0, "1.0000000000000001e18"),
            (1e20, "1e20"),
            (-1e20, "-1e20"),
            (f64::MAX, "1.7976931348623157e308"),
        ];
        for (n, want) in rows {
            assert_eq!(written(n), want);
        }
    }

    /// `written_len` counts what `write_compact` writes, byte for byte, and
    /// fails as it does. `escaped_len` counts a string's escaped text
    /// without its quotes.
    #[test]
    fn written_len_matches_write_compact() {
        let s = |t: &str| JsonValue::String(t.to_owned());
        let number = JsonValue::Number;
        let values = [
            JsonValue::Null,
            JsonValue::Bool(true),
            JsonValue::Bool(false),
            number(JsonNumber::Int(i64::MIN)),
            number(JsonNumber::UInt(u64::MAX)),
            number(JsonNumber::Float(1e308)),
            number(JsonNumber::Float(5e-324)),
            number(JsonNumber::Float(-0.0)),
            s(""),
            s("\"\\\n\u{1}\u{e9}"),
            JsonValue::Array(vec![]),
            JsonValue::Object(vec![]),
            JsonValue::Array(vec![
                JsonValue::Null,
                s("a\"b"),
                JsonValue::Array(vec![number(JsonNumber::Float(1.5))]),
                JsonValue::Object(vec![("k\n".into(), JsonValue::Bool(false))]),
            ]),
            JsonValue::Object(vec![
                ("\u{1}".into(), JsonValue::Array(vec![s("\\")])),
                ("é".into(), JsonValue::Object(vec![("".into(), s("x"))])),
                ("a".into(), number(JsonNumber::Int(-7))),
            ]),
            nested(MAX_JSON_DEPTH, false),
            nested(MAX_JSON_DEPTH, true),
        ];
        for value in values {
            let mut out = String::new();
            value.write_compact(&mut out).unwrap();
            assert_eq!(value.written_len(), Ok(out.len() as u64), "{value:?}");
        }

        let rows = [
            (number(JsonNumber::Float(f64::NAN)), Unencodable::NonFinite),
            (
                JsonValue::Array(vec![s("a"), number(JsonNumber::Float(f64::INFINITY))]),
                Unencodable::NonFinite,
            ),
            (nested(MAX_JSON_DEPTH + 1, false), Unencodable::TooDeep),
            (nested(MAX_JSON_DEPTH + 1, true), Unencodable::TooDeep),
        ];
        for (value, error) in rows {
            assert_eq!(value.write_compact(&mut String::new()), Err(error));
            assert_eq!(value.written_len(), Err(error), "{value:?}");
        }

        assert_eq!(escaped_len("a\"\n\u{1}"), 2 + 2 + 6 + 1);
        assert_eq!(escaped_len(""), 0);
        assert_eq!(escaped_len("é"), 2);
    }

    /// Ruling R97. Arrays and objects nest up to 128 levels, the outermost
    /// counting as one, and `write_compact` and `within_depth` count them
    /// alike: a scalar nests none, and 128 levels encode whole, while 129
    /// fail.
    #[test]
    fn json_nests_up_to_128_levels() {
        assert_eq!(MAX_JSON_DEPTH, 128);
        for object in [false, true] {
            assert!(nested(0, object).within_depth());
            let mut out = String::new();
            nested(128, object).write_compact(&mut out).unwrap();
            let (open, close) = if object { ("{\"a\":", "}") } else { ("[", "]") };
            let expected = format!("{}1{}", open.repeat(128), close.repeat(128));
            assert_eq!(out, expected, "{object}");
            assert!(nested(128, object).within_depth(), "{object}");

            assert_eq!(
                nested(129, object).write_compact(&mut String::new()),
                Err(Unencodable::TooDeep),
                "{object}"
            );
            assert!(!nested(129, object).within_depth(), "{object}");
        }
    }

    /// A value far deeper than the limit fails at the limit, without
    /// recursing through all its levels, so the stack holds. The test builds
    /// it and takes it apart with loops.
    #[test]
    fn a_value_100_000_levels_deep_fails_without_overflowing() {
        for object in [false, true] {
            let deep = nested(100_000, object);
            assert_eq!(
                deep.write_compact(&mut String::new()),
                Err(Unencodable::TooDeep),
                "{object}"
            );
            assert!(!deep.within_depth(), "{object}");
            take_apart(deep);
        }
    }
}
