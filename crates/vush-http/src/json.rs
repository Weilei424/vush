//! Test helpers for deep JSON values.

use vush_core::plan::JsonNumber;
use vush_core::protocol::JsonValue;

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
