//! Compact JSON encoding of a resolved [`JsonValue`].

use vush_core::plan::JsonNumber;
use vush_core::protocol::{JsonValue, MAX_JSON_DEPTH};

/// Why a value can't be sent as JSON.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unencodable {
    /// A `Float` that is NaN or an infinity, which JSON has no way to write.
    NonFinite,
    /// Arrays and objects nested deeper than [`MAX_JSON_DEPTH`].
    TooDeep,
}

/// Appends `value` to `out` as compact JSON.
///
/// Members keep their order. Strings escape `"`, `\` and every character
/// below U+0020, and write everything else as UTF-8. `Int` and `UInt` are
/// written exactly, and `Float` uses Rust's shortest round-trip `Display`.
///
/// A `Float` that is NaN or an infinity, at any depth, fails with
/// [`Unencodable::NonFinite`], and an array or object past
/// [`MAX_JSON_DEPTH`] levels with [`Unencodable::TooDeep`], whichever comes
/// first in the value. `out` is then left part written. It recurses once for
/// each array or object it enters, and enters none past the limit, so it
/// never recurses deeper than that, however deep `value` is.
pub(crate) fn encode(value: &JsonValue, out: &mut Vec<u8>) -> Result<(), Unencodable> {
    encode_within(value, MAX_JSON_DEPTH, out)
}

/// [`encode`], with `levels` the arrays and objects `value` may still nest.
fn encode_within(value: &JsonValue, levels: usize, out: &mut Vec<u8>) -> Result<(), Unencodable> {
    match value {
        JsonValue::Null => out.extend_from_slice(b"null"),
        JsonValue::Bool(true) => out.extend_from_slice(b"true"),
        JsonValue::Bool(false) => out.extend_from_slice(b"false"),
        JsonValue::Number(JsonNumber::Int(n)) => out.extend_from_slice(n.to_string().as_bytes()),
        JsonValue::Number(JsonNumber::UInt(n)) => out.extend_from_slice(n.to_string().as_bytes()),
        JsonValue::Number(JsonNumber::Float(n)) if !n.is_finite() => {
            return Err(Unencodable::NonFinite);
        }
        JsonValue::Number(JsonNumber::Float(n)) => out.extend_from_slice(n.to_string().as_bytes()),
        JsonValue::String(text) => string(text, out),
        JsonValue::Array(items) => {
            let inner = levels.checked_sub(1).ok_or(Unencodable::TooDeep)?;
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                encode_within(item, inner, out)?;
            }
            out.push(b']');
        }
        JsonValue::Object(members) => {
            let inner = levels.checked_sub(1).ok_or(Unencodable::TooDeep)?;
            out.push(b'{');
            for (i, (key, item)) in members.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                string(key, out);
                out.push(b':');
                encode_within(item, inner, out)?;
            }
            out.push(b'}');
        }
    }
    Ok(())
}

/// Whether `value` nests at most [`MAX_JSON_DEPTH`] levels of arrays and
/// objects, as [`encode`] counts them. It recurses once for each array or
/// object it enters, and enters none past the limit, so it never recurses
/// deeper than that, however deep `value` is.
pub(crate) fn within_depth(value: &JsonValue) -> bool {
    nests_within(value, MAX_JSON_DEPTH)
}

/// Whether `value` nests at most `levels` levels of arrays and objects.
fn nests_within(value: &JsonValue, levels: usize) -> bool {
    match value {
        JsonValue::Array(items) => levels
            .checked_sub(1)
            .is_some_and(|inner| items.iter().all(|item| nests_within(item, inner))),
        JsonValue::Object(members) => levels
            .checked_sub(1)
            .is_some_and(|inner| members.iter().all(|(_, item)| nests_within(item, inner))),
        _ => true,
    }
}

fn string(text: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    for c in text.chars() {
        match c {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\u{8}' => out.extend_from_slice(b"\\b"),
            '\u{c}' => out.extend_from_slice(b"\\f"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            c if c < ' ' => out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes()),
            c => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    out.push(b'"');
}

/// `1` inside `levels` arrays, or objects with the key `a`, built with a
/// loop.
#[cfg(test)]
pub(crate) fn nested(levels: usize, object: bool) -> JsonValue {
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
#[cfg(test)]
pub(crate) fn take_apart(mut value: JsonValue) {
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut out = Vec::new();
        encode(&value, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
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
                    encode(&value, &mut Vec::new()),
                    Err(Unencodable::NonFinite),
                    "{n} {value:?}"
                );
            }
        }
        let mut out = Vec::new();
        encode(&float(f64::MAX), &mut out).unwrap();
        assert_eq!(out, f64::MAX.to_string().as_bytes());
    }

    /// Ruling R97. Arrays and objects nest up to 128 levels, the outermost
    /// counting as one, and `encode` and `within_depth` count them alike: a
    /// scalar nests none, and 128 levels encode whole, while 129 fail.
    #[test]
    fn json_nests_up_to_128_levels() {
        assert_eq!(MAX_JSON_DEPTH, 128);
        for object in [false, true] {
            assert!(within_depth(&nested(0, object)));
            let mut out = Vec::new();
            encode(&nested(128, object), &mut out).unwrap();
            let (open, close) = if object { ("{\"a\":", "}") } else { ("[", "]") };
            let expected = format!("{}1{}", open.repeat(128), close.repeat(128));
            assert_eq!(String::from_utf8(out).unwrap(), expected, "{object}");
            assert!(within_depth(&nested(128, object)), "{object}");

            assert_eq!(
                encode(&nested(129, object), &mut Vec::new()),
                Err(Unencodable::TooDeep),
                "{object}"
            );
            assert!(!within_depth(&nested(129, object)), "{object}");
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
                encode(&deep, &mut Vec::new()),
                Err(Unencodable::TooDeep),
                "{object}"
            );
            assert!(!within_depth(&deep), "{object}");
            take_apart(deep);
        }
    }
}
