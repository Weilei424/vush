//! Filling a request's templates, and its checks', in from the values of an
//! iteration or a hook run.
//!
//! A string's text is the string itself, and any other value's is compact
//! JSON, except `null`, which has none. A value is data, so nothing in it is
//! read as a template. Inside a URL it is percent-encoded, so it can't add a
//! path segment or a query. A value goes in as written only when it starts a
//! `path`, or comes before a `url`'s or `base_url`'s path, query or fragment
//! has started, at a `/`, `\`, `?` or `#` after its `://`. The URL parser
//! reads `\` as `/` in an `http` or `https` URL, so it counts too. One limit
//! stays: a value of `.` or `..` that fills a whole segment still moves the
//! path, because URL rules read it as a dot segment even when encoded.

use std::borrow::Cow;

use crate::plan::{JsonNumber, JsonTemplate, Template, TemplatePart, VarRef};
use crate::protocol::{JsonValue, MAX_JSON_DEPTH};

use super::inputs::{Scopes, Variables, Vu};

/// Where the references of one request step, or one `when`, read their
/// values.
pub(super) struct Values<'a> {
    /// The user's numbers in an iteration, or `None` in a hook run, where
    /// `vu.id` and `vu.iteration` have no value.
    pub vu: Option<Vu>,
    /// The user's own variables, which an iteration reads, or an empty
    /// store in a hook run.
    pub user: &'a Variables,
    pub scopes: Scopes<'a>,
}

/// A reference has no value, or one with no text form, or one nested too
/// deep to send. In a `json` body, a value is too deep when it would nest
/// the body past [`MAX_JSON_DEPTH`] levels where it is placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Unset;

impl<'a> Values<'a> {
    /// The value `var` reads. `vu.id` and `vu.iteration` have one whenever
    /// `vu` is set, and none in a hook run.
    pub(super) fn get(&self, var: &VarRef) -> Result<Cow<'a, JsonValue>, Unset> {
        let (store, name) = match var {
            VarRef::Vu(name) => (self.user, name),
            VarRef::Scenario(name) => (self.scopes.scenario, name),
            VarRef::Global(name) => (self.scopes.global, name),
            VarRef::Env(name) => (self.scopes.env, name),
            VarRef::VuId => {
                let vu = self.vu.ok_or(Unset)?;
                return Ok(Cow::Owned(integer(vu.id.get().into())));
            }
            VarRef::VuIteration => {
                let vu = self.vu.ok_or(Unset)?;
                return Ok(Cow::Owned(integer(vu.iteration)));
            }
        };
        store.get(name).map(Cow::Borrowed).ok_or(Unset)
    }
}

/// `value` as a file's numbers are kept: `Int`, or `UInt` above `i64::MAX`.
fn integer(value: u64) -> JsonValue {
    JsonValue::Number(match i64::try_from(value) {
        Ok(value) => JsonNumber::Int(value),
        Err(_) => JsonNumber::UInt(value),
    })
}

/// The template's text, with every value as written: for `query`, `headers`,
/// `form`, a text body, and a `json` string that isn't exactly one reference.
pub(super) fn text(template: &Template, values: &Values<'_>) -> Result<String, Unset> {
    fill(template, values, |_, _| true)
}

/// For a request's `path`. A reference that is the template's first part
/// goes in as written, and every other value is percent-encoded.
pub(super) fn path(template: &Template, values: &Values<'_>) -> Result<String, Unset> {
    fill(template, values, |index, _| index == 0)
}

/// For a request's `url` and the plan's `base_url`. A value goes in as
/// written until the URL's path, query or fragment has started, at a `/`,
/// `\`, `?` or `#` after its `://`, and is percent-encoded from there on.
pub(super) fn url(template: &Template, values: &Values<'_>) -> Result<String, Unset> {
    fill(template, values, |_, so_far| !past_authority(so_far))
}

/// A `json` body. A string that is exactly one reference becomes the value
/// itself, with its type, `null` included. Any other string is text. It
/// recurses once for each list or object of the template, as the plan's own
/// checks did, so the plan's nesting bound covers it.
///
/// A value that would nest the body past [`MAX_JSON_DEPTH`] levels where it
/// is placed is too deep to send, so a whole reference to one is `Unset`.
/// It is refused before it is copied, since copying recurses once per
/// level, and the check walks no more levels than the body has left there.
/// So the template's levels and the value's together recurse no deeper than
/// the template alone or [`MAX_JSON_DEPTH`], whichever is deeper.
pub(super) fn json(template: &JsonTemplate, values: &Values<'_>) -> Result<JsonValue, Unset> {
    json_within(template, values, MAX_JSON_DEPTH)
}

/// [`json`], with `levels` the lists and objects the body may still nest
/// where `template` is placed: 0 once the template is [`MAX_JSON_DEPTH`]
/// levels deep, however much deeper it goes. Lists and objects are built
/// with plain loops, not `collect`, which in a debug build about doubles
/// each level's stack frame, so the 1,000 levels `WorkloadPlan::new` is
/// tested to still render on a 2 MiB stack.
fn json_within(
    template: &JsonTemplate,
    values: &Values<'_>,
    levels: usize,
) -> Result<JsonValue, Unset> {
    let inner = levels.saturating_sub(1);
    Ok(match template {
        JsonTemplate::Null => JsonValue::Null,
        JsonTemplate::Bool(value) => JsonValue::Bool(*value),
        JsonTemplate::Number(number) => JsonValue::Number(*number),
        JsonTemplate::String(template) => match template.parts() {
            [TemplatePart::Var(var)] => {
                let value = values.get(var)?;
                if !value.nests_within(levels) {
                    return Err(Unset);
                }
                value.into_owned()
            }
            _ => JsonValue::String(text(template, values)?),
        },
        JsonTemplate::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(json_within(item, values, inner)?);
            }
            JsonValue::Array(out)
        }
        JsonTemplate::Object(members) => {
            let mut out = Vec::with_capacity(members.len());
            for (key, value) in members {
                out.push((key.clone(), json_within(value, values, inner)?));
            }
            JsonValue::Object(out)
        }
    })
}

/// A value a check compares with, in `equals` and `not_equals`. A template
/// that is exactly one reference gives the value itself, with its type,
/// `null` included. Any other template gives its text as a string, by
/// [`text`]'s rules.
///
/// A whole reference to a stored variable gives the stored value, borrowed,
/// not a copy, so checks that name one large value many times hold it once.
/// Only `vu.id`, `vu.iteration` and text are made anew.
///
/// A whole reference to a value nested past [`MAX_JSON_DEPTH`] levels, or
/// holding a number that isn't finite, is `Unset`, so comparing it can't
/// overflow the stack or meet a NaN. The check of its numbers walks no
/// deeper than that limit.
pub(super) fn typed<'a>(
    template: &Template,
    values: &Values<'a>,
) -> Result<Cow<'a, JsonValue>, Unset> {
    match template.parts() {
        [TemplatePart::Var(var)] => {
            let value = values.get(var)?;
            if !value.nests_within(MAX_JSON_DEPTH) || !finite(&value) {
                return Err(Unset);
            }
            Ok(value)
        }
        _ => text(template, values).map(|text| Cow::Owned(JsonValue::String(text))),
    }
}

/// Whether every number in `value` is finite. It recurses once for each
/// list or object it enters, so `value`'s nesting must be bounded first.
fn finite(value: &JsonValue) -> bool {
    match value {
        JsonValue::Number(JsonNumber::Float(number)) => number.is_finite(),
        JsonValue::Array(items) => items.iter().all(finite),
        JsonValue::Object(members) => members.iter().all(|(_, item)| finite(item)),
        _ => true,
    }
}

/// Joins the template's literal text and its values' text. `as_written`
/// takes the index of a reference's part and the text built so far, and says
/// whether the value goes in as it is or percent-encoded.
fn fill(
    template: &Template,
    values: &Values<'_>,
    as_written: impl Fn(usize, &str) -> bool,
) -> Result<String, Unset> {
    let mut out = String::new();
    for (index, part) in template.parts().iter().enumerate() {
        match part {
            TemplatePart::Text(literal) => out.push_str(literal),
            TemplatePart::Var(var) => {
                let value = values.get(var)?;
                let text = value_text(&value)?;
                if as_written(index, &out) {
                    out.push_str(&text);
                } else {
                    push_encoded(&text, &mut out);
                }
            }
        }
    }
    Ok(out)
}

/// A value's text. `null` has none, and neither has a value that can't be
/// written as JSON.
fn value_text(value: &JsonValue) -> Result<Cow<'_, str>, Unset> {
    match value {
        JsonValue::Null => Err(Unset),
        JsonValue::String(text) => Ok(Cow::Borrowed(text)),
        _ => {
            let mut text = String::new();
            value.write_compact(&mut text).map_err(|_| Unset)?;
            Ok(Cow::Owned(text))
        }
    }
}

/// Whether the path, query or fragment of the URL that starts with `so_far`
/// has started: a `/`, `\`, `?` or `#` follows its `://`. The URL parser
/// reads `\` as `/` in an `http` or `https` URL, so it starts the path too.
fn past_authority(so_far: &str) -> bool {
    so_far
        .split_once("://")
        .is_some_and(|(_, rest)| rest.contains(['/', '\\', '?', '#']))
}

/// Appends `text` to `out` with every byte percent-encoded, `%` included,
/// except `A-Z a-z 0-9 - . _ ~`, the bytes a `query` keeps as they are.
fn push_encoded(text: &str, out: &mut String) {
    const HEX: [char; 16] = [
        '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'A', 'B', 'C', 'D', 'E', 'F',
    ];
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(HEX[usize::from(byte >> 4)]);
            out.push(HEX[usize::from(byte & 0xf)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;
    use crate::plan::JsonNumber::{Float, Int, UInt};

    fn s(text: &str) -> JsonValue {
        JsonValue::String(text.to_owned())
    }

    fn list(items: Vec<JsonValue>) -> JsonValue {
        JsonValue::Array(items)
    }

    fn object(members: Vec<(&str, JsonValue)>) -> JsonValue {
        JsonValue::Object(
            members
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
        )
    }

    fn tpl(text: &str) -> Template {
        text.parse().unwrap()
    }

    /// Calls `check` with `pairs` as the user's variables, in user 1's first
    /// iteration, with empty scopes.
    fn with_values<T>(pairs: &[(&str, JsonValue)], check: impl FnOnce(&Values<'_>) -> T) -> T {
        let mut user = Variables::new();
        for (name, value) in pairs {
            user.set(*name, value.clone());
        }
        with_user(&user, check)
    }

    /// The same, with `user` as the user's variables.
    fn with_user<T>(user: &Variables, check: impl FnOnce(&Values<'_>) -> T) -> T {
        let empty = Variables::new();
        check(&Values {
            vu: Some(Vu {
                id: NonZeroU32::MIN,
                iteration: 0,
            }),
            user,
            scopes: Scopes {
                env: &empty,
                global: &empty,
                scenario: &empty,
            },
        })
    }

    /// `"x"` inside `levels` lists, built with a loop.
    fn deep(levels: usize) -> JsonValue {
        let mut value = s("x");
        for _ in 0..levels {
            value = list(vec![value]);
        }
        value
    }

    /// Drops `value`, which [`deep`] built, one level at a time, with a
    /// loop, since dropping it whole recurses once per level.
    fn take_apart(mut value: JsonValue) {
        loop {
            let inner = match &mut value {
                JsonValue::Array(items) => items.pop(),
                _ => None,
            };
            match inner {
                Some(inner) => value = inner,
                None => return,
            }
        }
    }

    #[test]
    fn each_kind_of_value_has_its_text() {
        let rows = [
            (s("a b"), Some("a b")),
            (JsonValue::Number(Int(7)), Some("7")),
            (
                JsonValue::Number(UInt(u64::MAX)),
                Some("18446744073709551615"),
            ),
            (JsonValue::Number(Float(1.5)), Some("1.5")),
            (JsonValue::Number(Float(1.0)), Some("1")),
            (JsonValue::Bool(true), Some("true")),
            (JsonValue::Bool(false), Some("false")),
            (
                list(vec![JsonValue::Number(Int(1)), s("a"), JsonValue::Null]),
                Some(r#"[1,"a",null]"#),
            ),
            (
                object(vec![("b", JsonValue::Number(Int(1))), ("a", list(vec![]))]),
                Some(r#"{"b":1,"a":[]}"#),
            ),
            (JsonValue::Null, None),
            (JsonValue::Number(Float(f64::NAN)), None),
        ];
        for (row, (value, want)) in rows.into_iter().enumerate() {
            with_values(&[("x", value)], |values| {
                assert_eq!(
                    text(&tpl("${x}"), values),
                    want.map(str::to_owned).ok_or(Unset),
                    "row {row}"
                );
                assert_eq!(
                    text(&tpl("<${x}>"), values),
                    want.map(|want| format!("<{want}>")).ok_or(Unset),
                    "row {row}"
                );
            });
        }
    }

    #[test]
    fn a_path_encodes_every_value_but_a_first_one() {
        let rows = [
            ("/users/${x}", "a/b?c", "/users/a%2Fb%3Fc"),
            ("/search?q=${x}", "a&b=c", "/search?q=a%26b%3Dc"),
            ("/${x}", "é%~", "/%C3%A9%25~"),
            ("${x}", "/orders/17?full=1", "/orders/17?full=1"),
            ("${x}${x}", "a/b", "a/ba%2Fb"),
            ("${e}${x}", "a/b", "a%2Fb"),
        ];
        for (template, x, want) in rows {
            with_values(&[("e", s("")), ("x", s(x))], |values| {
                assert_eq!(
                    path(&tpl(template), values).as_deref(),
                    Ok(want),
                    "{template}"
                );
            });
        }
    }

    #[test]
    fn a_url_encodes_values_once_its_path_starts() {
        let rows = [
            (
                "${x}",
                vec![("x", "https://api.test/items?page=2")],
                "https://api.test/items?page=2",
            ),
            (
                "${b}/v1",
                vec![("b", "https://api.test")],
                "https://api.test/v1",
            ),
            (
                "https://${h}/v1/${x}",
                vec![("h", "api.test:8443"), ("x", "a/b")],
                "https://api.test:8443/v1/a%2Fb",
            ),
            (
                "https://${h}?q=${x}",
                vec![("h", "api.test"), ("x", "a/b")],
                "https://api.test?q=a%2Fb",
            ),
            (
                "https://${h}#${x}",
                vec![("h", "api.test"), ("x", "a/b")],
                "https://api.test#a%2Fb",
            ),
            // The URL parser reads `\` as `/` in an `http` or `https` URL.
            (
                r"http://127.0.0.1\items\${x}",
                vec![("x", "a/b?c")],
                r"http://127.0.0.1\items\a%2Fb%3Fc",
            ),
            (
                r"https://${h}\${x}",
                vec![("h", "api.test"), ("x", "a/b")],
                r"https://api.test\a%2Fb",
            ),
            (
                "${b}${x}",
                vec![("b", "https://api.test/v1/"), ("x", "a/b")],
                "https://api.test/v1/a%2Fb",
            ),
            (
                "https://${e}${h}/",
                vec![("e", ""), ("h", "api.test:8443")],
                "https://api.test:8443/",
            ),
        ];
        for (template, pairs, want) in rows {
            let pairs: Vec<_> = pairs
                .into_iter()
                .map(|(name, value)| (name, s(value)))
                .collect();
            with_values(&pairs, |values| {
                assert_eq!(
                    url(&tpl(template), values).as_deref(),
                    Ok(want),
                    "{template}"
                );
            });
        }
    }

    #[test]
    fn a_whole_reference_in_json_keeps_its_type() {
        let whole = || JsonTemplate::String(tpl("${x}"));
        let part = || JsonTemplate::String(tpl("n=${x}"));
        let body = JsonTemplate::Object(vec![
            ("a".to_owned(), whole()),
            ("b".to_owned(), JsonTemplate::Array(vec![whole()])),
            ("c".to_owned(), part()),
        ]);
        let rows = [
            (JsonValue::Number(Int(7)), "n=7"),
            // A string that looks like a number stays a string.
            (s("7"), "n=7"),
            (JsonValue::Bool(true), "n=true"),
            (list(vec![JsonValue::Number(Int(1))]), "n=[1]"),
            (
                object(vec![("k", JsonValue::Number(Int(1)))]),
                r#"n={"k":1}"#,
            ),
        ];
        for (value, as_text) in rows {
            let want = object(vec![
                ("a", value.clone()),
                ("b", list(vec![value.clone()])),
                ("c", s(as_text)),
            ]);
            with_values(&[("x", value)], |values| {
                assert_eq!(json(&body, values), Ok(want), "{as_text}");
            });
        }
        with_values(&[("x", JsonValue::Null)], |values| {
            assert_eq!(json(&whole(), values), Ok(JsonValue::Null));
            assert_eq!(json(&part(), values), Err(Unset));
        });
    }

    /// Codex's case. Copying a value recurses once per level, so a whole
    /// reference to one nested 3,000 levels aborted the process on a 2 MiB
    /// stack. A value nested past `MAX_JSON_DEPTH` can't be sent, so it is
    /// refused before it is copied, and one nested exactly that deep is
    /// kept. The values are built and taken apart with loops, so dropping
    /// them can't overflow either.
    #[test]
    fn a_whole_reference_too_deep_to_send_is_unset() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let whole = JsonTemplate::String(tpl("${x}"));
                for (levels, kept) in [(3_000, false), (MAX_JSON_DEPTH, true)] {
                    let mut user = Variables::new();
                    user.set("x", deep(levels));
                    let got = with_user(&user, |values| json(&whole, values));
                    let value = user.take("x").expect("`x` is set");
                    if kept {
                        assert_eq!(got.as_ref(), Ok(&value), "{levels} levels");
                    } else {
                        assert_eq!(got, Err(Unset), "{levels} levels");
                    }
                    take_apart(value);
                    if let Ok(copy) = got {
                        take_apart(copy);
                    }
                }
            })
            .expect("the thread starts")
            .join()
            .expect("no stack overflow");
    }

    /// The nesting `WorkloadPlan::new` documents as tested on a 2 MiB stack.
    const TESTED_NESTING: usize = 1_000;

    /// A whole `"${x}"` inside `levels` one-item lists, built with a loop.
    fn reference_in(levels: usize) -> JsonTemplate {
        let mut template = JsonTemplate::String(tpl("${x}"));
        for _ in 0..levels {
            template = JsonTemplate::Array(vec![template]);
        }
        template
    }

    /// Codex's second review. A value may nest only as many levels as the
    /// body has left where it is placed, so the body never nests past
    /// `MAX_JSON_DEPTH`. Each kept row's body is `"x"` inside 128 lists.
    #[test]
    fn a_whole_reference_may_nest_only_the_levels_left() {
        let rows = [
            (0, deep(128), true),
            (127, deep(1), true),
            (127, deep(2), false),
            (128, s("x"), true),
            (128, list(vec![]), false),
            (5, deep(3_000), false),
        ];
        for (row, (levels, value, kept)) in rows.into_iter().enumerate() {
            let template = reference_in(levels);
            let mut user = Variables::new();
            user.set("x", value);
            let got = with_user(&user, |values| json(&template, values));
            take_apart(user.take("x").expect("`x` is set"));
            let want = if kept {
                Ok(deep(MAX_JSON_DEPTH))
            } else {
                Err(Unset)
            };
            assert_eq!(got, want, "row {row}");
        }
    }

    /// Codex's second review. A whole reference inside 1,000 lists, to a
    /// value nested 128 levels, aborted the process on a 2 MiB stack: the
    /// template's levels and the value's were walked one on top of the
    /// other. No level is left there, so the value is refused at its first
    /// list, and a string is kept. The 1,000-level body is checked and
    /// taken apart with loops.
    #[test]
    fn a_whole_reference_deep_in_the_template_holds_on_a_small_stack() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let template = reference_in(TESTED_NESTING);
                for (value, kept) in [(deep(MAX_JSON_DEPTH), false), (s("x"), true)] {
                    let mut user = Variables::new();
                    user.set("x", value);
                    let got = with_user(&user, |values| json(&template, values));
                    take_apart(user.take("x").expect("`x` is set"));
                    let Ok(body) = got else {
                        assert!(!kept, "a string is kept");
                        continue;
                    };
                    assert!(kept, "a value nested 128 levels is unset");
                    let (mut at, mut levels) = (&body, 0);
                    while let JsonValue::Array(items) = at {
                        assert_eq!(items.len(), 1);
                        at = &items[0];
                        levels += 1;
                    }
                    assert_eq!((levels, at), (TESTED_NESTING, &s("x")));
                    take_apart(body);
                }
            })
            .expect("the thread starts")
            .join()
            .expect("the checks on the thread pass");
    }

    #[test]
    fn a_comparison_value_keeps_its_type_within_bounds() {
        let rows = [
            (
                "${x}",
                JsonValue::Number(Int(5)),
                Ok(JsonValue::Number(Int(5))),
            ),
            ("${x}", JsonValue::Null, Ok(JsonValue::Null)),
            ("${x}", s("5"), Ok(s("5"))),
            ("x${x}", JsonValue::Number(Int(5)), Ok(s("x5"))),
            ("x${x}", JsonValue::Null, Err(Unset)),
            ("${x}", deep(MAX_JSON_DEPTH), Ok(deep(MAX_JSON_DEPTH))),
            ("${x}", deep(MAX_JSON_DEPTH + 1), Err(Unset)),
            ("${x}", JsonValue::Number(Float(f64::NAN)), Err(Unset)),
            (
                "${x}",
                object(vec![(
                    "a",
                    list(vec![JsonValue::Number(Float(f64::INFINITY))]),
                )]),
                Err(Unset),
            ),
        ];
        for (row, (template, value, want)) in rows.into_iter().enumerate() {
            with_values(&[("x", value)], |values| {
                let got = typed(&tpl(template), values).map(Cow::into_owned);
                assert_eq!(got, want, "row {row}");
            });
        }
    }

    /// Codex's first review of P3.3. Every comparison that named a variable
    /// copied it, and all the copies lived through the request: 64 of one
    /// 65,535-byte list peaked at 67.5 MiB. A whole reference to a stored
    /// value now gives that value itself. Only a built-in value and text
    /// are made anew.
    #[test]
    fn a_whole_reference_to_a_stored_value_borrows_it() {
        let mut user = Variables::new();
        user.set("x", list(vec![JsonValue::Number(Int(1)), s("a")]));
        let stored = user.get("x").expect("`x` is set");
        with_user(&user, |values| {
            let Ok(Cow::Borrowed(got)) = typed(&tpl("${x}"), values) else {
                panic!("a whole reference to `x` is borrowed");
            };
            assert!(std::ptr::eq(got, stored));
            for template in ["${vu.id}", "${vu.iteration}", "x${x}"] {
                let got = typed(&tpl(template), values);
                assert!(matches!(got, Ok(Cow::Owned(_))), "{template}");
            }
        });
    }

    /// `vu.iteration` is `Int` while it fits, as a file's numbers are, and
    /// `UInt` above that.
    #[test]
    fn the_built_in_values_are_integers() {
        let largest = i64::MAX.unsigned_abs();
        let empty = Variables::new();
        for (iteration, want) in [
            (0, Int(0)),
            (largest, Int(i64::MAX)),
            (largest + 1, UInt(largest + 1)),
        ] {
            let values = Values {
                vu: Some(Vu {
                    id: NonZeroU32::MAX,
                    iteration,
                }),
                user: &empty,
                scopes: Scopes {
                    env: &empty,
                    global: &empty,
                    scenario: &empty,
                },
            };
            let whole = |text| json(&JsonTemplate::String(tpl(text)), &values);
            assert_eq!(
                whole("${vu.id}"),
                Ok(JsonValue::Number(Int(u32::MAX.into())))
            );
            assert_eq!(whole("${vu.iteration}"), Ok(JsonValue::Number(want)));
        }
    }
}
