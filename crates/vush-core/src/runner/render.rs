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
//!
//! What a template copies or builds is taken from a [`Budget`] of
//! [`MAX_FILLED_SIZE`] bytes first, so a piece that would go over is refused
//! before it is built, and no text grows past the budget. The one exception is
//! a whole `${vu.id}` or `${vu.iteration}`, a number of at most 20 bytes: a
//! `json` body takes it once it is built, and a comparison takes nothing.
//!
//! The budget counts JSON as written. A value copied whole into a `json` body
//! is held as a tree, which can take up to about 16 times its written size.

use std::borrow::Cow;
use std::collections::HashSet;

use crate::plan::{JsonNumber, JsonTemplate, MAX_FILLED_SIZE, Template, TemplatePart, VarRef};
use crate::protocol::{JsonValue, MAX_JSON_DEPTH, escaped_len};

use super::inputs::{Scopes, Variables, Vu};

/// Where the references of one request step, or one `when`, read their
/// values.
pub(super) struct Values<'a> {
    /// The user's numbers in its iterations, `vu_setup` and `vu_teardown`,
    /// or `None` in a file or scenario hook run, where `vu.id` and
    /// `vu.iteration` have no value.
    pub vu: Option<Vu>,
    /// The user's own variables, which its iterations, `vu_setup` and
    /// `vu_teardown` read, or an empty store in a file or scenario hook run.
    pub user: &'a Variables,
    pub scopes: Scopes<'a>,
}

/// A reference has no value, or one with no text form, or one nested too
/// deep to send. In a `json` body, a value is too deep when it would nest
/// the body past [`MAX_JSON_DEPTH`] levels where it is placed. It is also
/// what filling past a [`Budget`] gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Unset;

/// What a step or an `if` may still fill in, in bytes.
///
/// A request step has one for its request and its checks together, and an
/// `if` one for its `when`. Each piece a template copies or appends is taken
/// from it first, and a piece that would go over is refused. So what is
/// filled, with JSON counted as written, never passes [`MAX_FILLED_SIZE`]. A
/// value copied whole into a `json` body is held as a tree, which can take up
/// to about 16 times its written size. A whole `${vu.id}` or
/// `${vu.iteration}`, at most 20 bytes, is built before any take.
///
/// It also remembers which stored values [`typed`] has vetted, so that a
/// step or an `if` walks each of them once. It must not outlive the stores it
/// reads, which don't change while it lives.
pub(super) struct Budget {
    left: u64,
    /// The address of each stored value that passed its vetting.
    vetted: HashSet<usize>,
}

impl Budget {
    /// A budget of [`MAX_FILLED_SIZE`].
    pub(super) fn new() -> Budget {
        Budget {
            left: MAX_FILLED_SIZE.0,
            vetted: HashSet::new(),
        }
    }

    /// A budget of `bytes`.
    #[cfg(test)]
    pub(super) fn of(bytes: u64) -> Budget {
        Budget {
            left: bytes,
            vetted: HashSet::new(),
        }
    }

    /// What is left of the budget.
    #[cfg(test)]
    pub(super) fn left(&self) -> u64 {
        self.left
    }

    /// Takes `bytes`, or refuses with `Unset` and takes nothing.
    pub(super) fn take(&mut self, bytes: u64) -> Result<(), Unset> {
        self.left = self.left.checked_sub(bytes).ok_or(Unset)?;
        Ok(())
    }

    /// Refuses with `Unset` a stored value nested past [`MAX_JSON_DEPTH`]
    /// levels or holding a number that isn't finite. A value that passed is
    /// not walked again.
    fn vet(&mut self, value: &JsonValue) -> Result<(), Unset> {
        let address = std::ptr::from_ref(value).addr();
        if self.vetted.contains(&address) {
            return Ok(());
        }
        #[cfg(test)]
        note_vetted();
        if !value.nests_within(MAX_JSON_DEPTH) || !finite(value) {
            return Err(Unset);
        }
        self.vetted.insert(address);
        Ok(())
    }

    /// Gives back the bytes of a temporary text once it is dropped.
    pub(super) fn give(&mut self, bytes: u64) {
        self.left = self.left.saturating_add(bytes);
    }
}

/// How a filled piece counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Weigh {
    /// One per byte appended.
    Bytes,
    /// Three per byte, the most the executor's percent-encoding makes of
    /// one: for `query` and `form` names and values.
    Tripled,
    /// The bytes it takes escaped in a JSON string: for text in a `json`
    /// body.
    Escaped,
}

impl Weigh {
    /// What `piece` counts, appended as it is.
    pub(super) fn of(self, piece: &str) -> u64 {
        match self {
            Weigh::Bytes => piece.len() as u64,
            Weigh::Tripled => (piece.len() as u64).saturating_mul(3),
            Weigh::Escaped => escaped_len(piece),
        }
    }

    /// What `piece` counts, appended percent-encoded, by its encoded bytes.
    /// The encoded form is ASCII that JSON doesn't escape, so `Escaped`
    /// counts each of its bytes once.
    fn of_encoded(self, piece: &str) -> u64 {
        let encoded = encoded_len(piece);
        match self {
            Weigh::Bytes | Weigh::Escaped => encoded,
            Weigh::Tripled => encoded.saturating_mul(3),
        }
    }
}

impl<'a> Values<'a> {
    /// The value `var` reads. `vu.id` and `vu.iteration` have one whenever
    /// `vu` is set, and none in a file or scenario hook run.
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
/// Each piece counts toward `budget` by `weigh`, literal text included.
pub(super) fn text(
    template: &Template,
    values: &Values<'_>,
    weigh: Weigh,
    budget: &mut Budget,
) -> Result<String, Unset> {
    fill(template, values, weigh, budget, |_, _| true)
}

/// For a request's `path`. A reference that is the template's first part
/// goes in as written, and every other value is percent-encoded. Each piece
/// counts toward `budget` by the bytes it appends.
pub(super) fn path(
    template: &Template,
    values: &Values<'_>,
    budget: &mut Budget,
) -> Result<String, Unset> {
    fill(template, values, Weigh::Bytes, budget, |index, _| {
        index == 0
    })
}

/// For a request's `url` and the plan's `base_url`. A value goes in as
/// written until the URL's path, query or fragment has started, at a `/`,
/// `\`, `?` or `#` after its `://`, and is percent-encoded from there on.
/// Each piece counts toward `budget` by the bytes it appends. It looks for
/// that start in each byte once, however many references there are.
pub(super) fn url(
    template: &Template,
    values: &Values<'_>,
    budget: &mut Budget,
) -> Result<String, Unset> {
    let mut authority = Authority::default();
    fill(template, values, Weigh::Bytes, budget, |_, so_far| {
        !authority.has_ended(so_far)
    })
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
///
/// The body takes from `budget` the bytes of its compact JSON, the text the
/// executor sends: its punctuation, keys and literals, a whole reference's
/// written length before the value is copied, and text at its escaped
/// length. A whole reference to a value that can't be written as JSON, one
/// holding a number that isn't finite, is `Unset`.
pub(super) fn json(
    template: &JsonTemplate,
    values: &Values<'_>,
    budget: &mut Budget,
) -> Result<JsonValue, Unset> {
    json_within(template, values, MAX_JSON_DEPTH, budget)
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
    budget: &mut Budget,
) -> Result<JsonValue, Unset> {
    let inner = levels.saturating_sub(1);
    Ok(match template {
        JsonTemplate::Null => literal(JsonValue::Null, budget)?,
        JsonTemplate::Bool(value) => literal(JsonValue::Bool(*value), budget)?,
        JsonTemplate::Number(number) => literal(JsonValue::Number(*number), budget)?,
        JsonTemplate::String(template) => match template.parts() {
            [TemplatePart::Var(var)] => {
                let value = values.get(var)?;
                if !value.nests_within(levels) {
                    return Err(Unset);
                }
                take_written(&value, budget)?;
                #[cfg(test)]
                note_cloned(&value);
                value.into_owned()
            }
            _ => {
                // Its two quotes.
                budget.take(2)?;
                JsonValue::String(text(template, values, Weigh::Escaped, budget)?)
            }
        },
        JsonTemplate::Array(items) => {
            budget.take(punctuation(items.len()))?;
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(json_within(item, values, inner, budget)?);
            }
            JsonValue::Array(out)
        }
        JsonTemplate::Object(members) => {
            budget.take(punctuation(members.len()))?;
            let mut out = Vec::with_capacity(members.len());
            for (key, value) in members {
                // The key, escaped, its two quotes and its colon.
                budget.take(escaped_len(key).saturating_add(3))?;
                out.push((key.clone(), json_within(value, values, inner, budget)?));
            }
            JsonValue::Object(out)
        }
    })
}

#[cfg(test)]
thread_local! {
    /// The longest text [`fill`] has built on this thread.
    static LONGEST: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The bytes, as written, of the values whole `json` references have
    /// copied on this thread.
    static CLONED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The bytes [`url`] has looked at on this thread, to see whether its
    /// authority has ended.
    static SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The stored values [`typed`] has walked on this thread to vet them.
    static VETTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Records that a stored value is walked to vet it.
#[cfg(test)]
fn note_vetted() {
    VETTED.with(|vetted| vetted.set(vetted.get() + 1));
}

/// The walks that have vetted stored values on this thread since the last
/// call.
#[cfg(test)]
pub(super) fn take_vetted() -> usize {
    VETTED.with(|vetted| vetted.replace(0))
}

/// Records that [`fill`]'s text is `len` bytes long.
#[cfg(test)]
fn note_filled(len: usize) {
    LONGEST.with(|longest| longest.set(longest.get().max(len)));
}

/// Records that [`url`] looked at `len` more bytes of its text.
#[cfg(test)]
fn note_scanned(len: usize) {
    SCANNED.with(|scanned| scanned.set(scanned.get() + len));
}

/// The bytes [`url`] has looked at on this thread since the last call.
#[cfg(test)]
fn take_scanned() -> usize {
    SCANNED.with(|scanned| scanned.replace(0))
}

/// Records that a whole `json` reference copies `value`.
#[cfg(test)]
fn note_cloned(value: &JsonValue) {
    let size = value.written_len().expect("a copied value can be written");
    CLONED.with(|cloned| cloned.set(cloned.get() + size));
}

/// The longest text [`fill`] has built on this thread since the last call.
#[cfg(test)]
fn take_longest() -> usize {
    LONGEST.with(|longest| longest.replace(0))
}

/// The bytes whole `json` references have copied on this thread since the
/// last call.
#[cfg(test)]
fn take_cloned() -> u64 {
    CLONED.with(|cloned| cloned.replace(0))
}

/// `value`, a literal of a `json` body, once its written length is taken
/// from `budget`.
fn literal(value: JsonValue, budget: &mut Budget) -> Result<JsonValue, Unset> {
    take_written(&value, budget)?;
    Ok(value)
}

/// Takes `value`'s written length from `budget`, and returns that length. A
/// value that can't be written as JSON is `Unset`.
fn take_written(value: &JsonValue, budget: &mut Budget) -> Result<u64, Unset> {
    let size = value.written_len().map_err(|_| Unset)?;
    budget.take(size)?;
    Ok(size)
}

/// The brackets or braces of a list or object of `members` members, and the
/// commas between them.
fn punctuation(members: usize) -> u64 {
    2 + members.saturating_sub(1) as u64
}

/// A value a check compares with, in `equals` and `not_equals`. A template
/// that is exactly one reference gives the value itself, with its type,
/// `null` included. Any other template gives its text as a string, by
/// [`text`]'s rules, counting its bytes toward `budget`.
///
/// A whole reference to a stored variable gives the stored value, borrowed,
/// not a copy, so checks that name one large value many times hold it once,
/// and it takes nothing from `budget`. Only `vu.id`, `vu.iteration` and text
/// are made anew.
///
/// A whole reference to a value nested past [`MAX_JSON_DEPTH`] levels, or
/// holding a number that isn't finite, is `Unset`, so comparing it can't
/// overflow the stack or meet a NaN. The check of its numbers walks no
/// deeper than that limit. `budget` remembers a stored value that passed, so
/// however many references name it, it is walked once.
pub(super) fn typed<'a>(
    template: &Template,
    values: &Values<'a>,
    budget: &mut Budget,
) -> Result<Cow<'a, JsonValue>, Unset> {
    match template.parts() {
        [TemplatePart::Var(var)] => {
            let value = values.get(var)?;
            // A value made anew is `vu.id` or `vu.iteration`, an integer,
            // which needs no vetting.
            if let Cow::Borrowed(stored) = value {
                budget.vet(stored)?;
            }
            Ok(value)
        }
        _ => text(template, values, Weigh::Bytes, budget)
            .map(|text| Cow::Owned(JsonValue::String(text))),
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
///
/// Each piece is taken from `budget` by `weigh` before it is appended, and
/// an encoded piece by its encoded bytes. A value that isn't a string first
/// takes the bytes of its text, while that text is held, and gives them back
/// once it is dropped. A piece that would go over is refused before it is
/// appended, so `out` never grows past the budget.
fn fill(
    template: &Template,
    values: &Values<'_>,
    weigh: Weigh,
    budget: &mut Budget,
    mut as_written: impl FnMut(usize, &str) -> bool,
) -> Result<String, Unset> {
    let mut out = String::new();
    for (index, part) in template.parts().iter().enumerate() {
        match part {
            TemplatePart::Text(literal) => {
                budget.take(weigh.of(literal))?;
                out.push_str(literal);
                #[cfg(test)]
                note_filled(out.len());
            }
            TemplatePart::Var(var) => {
                let value = values.get(var)?;
                let (text, held) = value_text(&value, budget)?;
                let appended = if as_written(index, &out) {
                    budget.take(weigh.of(&text)).map(|()| out.push_str(&text))
                } else {
                    budget
                        .take(weigh.of_encoded(&text))
                        .map(|()| push_encoded(&text, &mut out))
                };
                #[cfg(test)]
                note_filled(out.len());
                drop(text);
                budget.give(held);
                appended?;
            }
        }
    }
    Ok(out)
}

/// A value's text, and the bytes it took from `budget`: none for a string,
/// whose text is lent, and for any other value the length of its compact
/// JSON, taken before that text is built. The caller gives those bytes back
/// once the text is dropped. `null` has no text, and neither has a value
/// that can't be written as JSON.
fn value_text<'v>(value: &'v JsonValue, budget: &mut Budget) -> Result<(Cow<'v, str>, u64), Unset> {
    match value {
        JsonValue::Null => Err(Unset),
        JsonValue::String(text) => Ok((Cow::Borrowed(text), 0)),
        _ => {
            let held = take_written(value, budget)?;
            let mut text = String::new();
            value
                .write_compact(&mut text)
                .expect("a value with a written length can be written");
            Ok((Cow::Owned(text), held))
        }
    }
}

/// How far [`url`] has looked through its text for the end of the URL's
/// authority, so that each call looks only at what was appended since the
/// last one.
#[derive(Default)]
struct Authority {
    /// The bytes of the text looked at.
    scanned: usize,
    /// Whether the first `://` is among them.
    scheme: bool,
    /// Whether a `/`, `\`, `?` or `#` follows it.
    ended: bool,
}

impl Authority {
    /// Whether the path, query or fragment of the URL that starts with
    /// `so_far` has started: a `/`, `\`, `?` or `#` follows its first `://`.
    /// The URL parser reads `\` as `/` in an `http` or `https` URL, so it
    /// starts the path too. Each call's `so_far` must begin with the last
    /// one's.
    fn has_ended(&mut self, so_far: &str) -> bool {
        if self.ended {
            return true;
        }
        let bytes = so_far.as_bytes();
        let mut from = self.scanned;
        self.scanned = bytes.len();
        if !self.scheme {
            // A `://` may have begun in the last two bytes looked at.
            let start = from.saturating_sub(2);
            let found = bytes[start..].windows(3).position(|w| w == b"://");
            let Some(at) = found else {
                #[cfg(test)]
                note_scanned(bytes.len() - start);
                return false;
            };
            self.scheme = true;
            from = start + at + 3;
            #[cfg(test)]
            note_scanned(from - start);
        }
        let rest = &bytes[from..];
        #[cfg(test)]
        note_scanned(rest.len());
        self.ended = rest.iter().any(|byte| b"/\\?#".contains(byte));
        self.ended
    }
}

/// The rule [`Authority`] keeps, judged on the whole text at once.
#[cfg(test)]
fn past_authority(so_far: &str) -> bool {
    so_far
        .split_once("://")
        .is_some_and(|(_, rest)| rest.contains(['/', '\\', '?', '#']))
}

/// Whether [`push_encoded`] keeps `byte` as it is: `A-Z a-z 0-9 - . _ ~`,
/// the bytes a `query` keeps as they are.
fn kept(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~".contains(&byte)
}

/// The length in bytes of `text` as [`push_encoded`] writes it: one for a
/// byte it keeps, and three for any other.
fn encoded_len(text: &str) -> u64 {
    text.bytes()
        .map(|byte| if kept(byte) { 1 } else { 3 })
        .fold(0, u64::saturating_add)
}

/// Appends `text` to `out` with every byte percent-encoded, `%` included,
/// except `A-Z a-z 0-9 - . _ ~`, the bytes a `query` keeps as they are.
fn push_encoded(text: &str, out: &mut String) {
    const HEX: [char; 16] = [
        '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'A', 'B', 'C', 'D', 'E', 'F',
    ];
    for byte in text.bytes() {
        if kept(byte) {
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
                    text(&tpl("${x}"), values, Weigh::Bytes, &mut Budget::new()),
                    want.map(str::to_owned).ok_or(Unset),
                    "row {row}"
                );
                assert_eq!(
                    text(&tpl("<${x}>"), values, Weigh::Bytes, &mut Budget::new()),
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
                    path(&tpl(template), values, &mut Budget::new()).as_deref(),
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
                    url(&tpl(template), values, &mut Budget::new()).as_deref(),
                    Ok(want),
                    "{template}"
                );
            });
        }
    }

    /// However a URL's text is cut into literal parts and references, [`url`]
    /// fills it as judging the whole text before each reference does.
    #[test]
    fn a_url_cut_into_parts_is_judged_as_its_whole_text_is() {
        let texts = [
            "http://h:80/p?q#f",
            r"https://a\b/c",
            "http:/x://y/z",
            "http://h?x",
            "http://h#x",
            "http://user",
            r"h/p?q#f\g:/h",
            "a/b?c://h/d",
        ];
        for text in texts {
            // Three pieces cut anywhere, so a `://` also falls across two
            // or three of them, and one piece per byte.
            let mut cuts = vec![(0..=text.len()).collect::<Vec<_>>()];
            for i in 0..=text.len() {
                for j in i..=text.len() {
                    cuts.push(vec![0, i, j, text.len()]);
                }
            }
            for cut in cuts {
                let pieces: Vec<_> = cut.windows(2).map(|w| &text[w[0]..w[1]]).collect();
                // Which pieces are references: each choice for three, and
                // every other one, from either start, for more.
                let choices: Vec<Vec<bool>> = if pieces.len() == 3 {
                    (0..8)
                        .map(|mask| (0..3).map(|i| mask & (1 << i) != 0).collect())
                        .collect()
                } else {
                    [0, 1]
                        .map(|first| (0..pieces.len()).map(|i| i % 2 == first).collect())
                        .into()
                };
                for (references, probed) in choices.iter().flat_map(|c| [(c, false), (c, true)]) {
                    // A probe is a `%`, which shows how it was judged and
                    // adds no delimiter.
                    let mut user = Variables::new();
                    user.set("p", s("%"));
                    let mut template = String::new();
                    for (i, (piece, reference)) in pieces.iter().zip(references).enumerate() {
                        if *reference {
                            let name = format!("v{i}");
                            template.push_str(&format!("${{{name}}}"));
                            user.set(name, s(piece));
                        } else {
                            template.push_str(piece);
                        }
                        if probed {
                            template.push_str("${p}");
                        }
                    }
                    template.push_str("${p}");
                    let template = tpl(&template);
                    with_user(&user, |values| {
                        let want = fill(
                            &template,
                            values,
                            Weigh::Bytes,
                            &mut Budget::new(),
                            |_, so_far| !past_authority(so_far),
                        );
                        let got = url(&template, values, &mut Budget::new());
                        assert_eq!(got, want, "{text} {pieces:?} {references:?} {probed}");
                    });
                }
            }
        }
    }

    /// 32,000 references before the path, after the `://` and before any:
    /// [`url`] looks at each byte of its text once, and at most two again for
    /// each reference.
    #[test]
    fn a_url_with_many_references_in_its_authority_is_scanned_once() {
        const REFERENCES: usize = 32_000;
        let many = "${z}".repeat(REFERENCES);
        let filled = "h".repeat(REFERENCES);
        // Each template, its text once filled, and the bytes of that text up
        // to where the path's last reference goes, all of which are looked at.
        let rows = [
            (
                format!("http://h:{many}/p/${{z}}/${{x}}"),
                format!("http://h:{filled}/p/h/a%2Fb"),
                "http://h:".len() + REFERENCES + "/p/".len(),
            ),
            // The `://` arrives only after all of them.
            (
                format!("{many}://h/p/${{x}}"),
                format!("{filled}://h/p/a%2Fb"),
                REFERENCES + "://h/p/".len(),
            ),
        ];
        for (template, want, least) in rows {
            let template = tpl(&template);
            with_values(&[("z", s("h")), ("x", s("a/b"))], |values| {
                take_scanned();
                let got = url(&template, values, &mut Budget::new()).unwrap();
                let scanned = take_scanned();
                assert!(got == want, "the filled URL differs");
                assert!(scanned >= least, "{scanned} bytes scanned, under {least}");
                let most = got.len() + 2 * (REFERENCES + 2);
                assert!(scanned <= most, "{scanned} bytes scanned, over {most}");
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
                assert_eq!(
                    json(&body, values, &mut Budget::new()),
                    Ok(want),
                    "{as_text}"
                );
            });
        }
        with_values(&[("x", JsonValue::Null)], |values| {
            assert_eq!(
                json(&whole(), values, &mut Budget::new()),
                Ok(JsonValue::Null)
            );
            assert_eq!(json(&part(), values, &mut Budget::new()), Err(Unset));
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
                    let got = with_user(&user, |values| json(&whole, values, &mut Budget::new()));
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
            let got = with_user(&user, |values| json(&template, values, &mut Budget::new()));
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
                    let got =
                        with_user(&user, |values| json(&template, values, &mut Budget::new()));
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
                let got = typed(&tpl(template), values, &mut Budget::new()).map(Cow::into_owned);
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
            let Ok(Cow::Borrowed(got)) = typed(&tpl("${x}"), values, &mut Budget::new()) else {
                panic!("a whole reference to `x` is borrowed");
            };
            assert!(std::ptr::eq(got, stored));
            for template in ["${vu.id}", "${vu.iteration}", "x${x}"] {
                let got = typed(&tpl(template), values, &mut Budget::new());
                assert!(matches!(got, Ok(Cow::Owned(_))), "{template}");
            }
        });
    }

    /// The budget the tests below start from.
    const N: u64 = 1_000;

    #[test]
    fn text_takes_each_byte_once() {
        with_values(&[("x", s("cd"))], |values| {
            let mut budget = Budget::of(N);
            let got = text(&tpl("ab${x}"), values, Weigh::Bytes, &mut budget);
            assert_eq!(got.as_deref(), Ok("abcd"));
            assert_eq!(budget.left(), N - 4);
        });
    }

    #[test]
    fn tripled_takes_three_per_byte() {
        with_values(&[("x", s("cd"))], |values| {
            let mut budget = Budget::of(N);
            let got = text(&tpl("ab${x}"), values, Weigh::Tripled, &mut budget);
            assert_eq!(got.as_deref(), Ok("abcd"));
            assert_eq!(budget.left(), N - 12);
        });
    }

    #[test]
    fn url_takes_encoded_values_at_their_encoded_length() {
        with_values(&[("x", s("a/b"))], |values| {
            let mut budget = Budget::of(N);
            let got = url(&tpl("http://h/${x}"), values, &mut budget);
            assert_eq!(got.as_deref(), Ok("http://h/a%2Fb"));
            assert_eq!(budget.left(), N - "http://h/a%2Fb".len() as u64);

            let mut budget = Budget::of(N);
            let got = path(&tpl("/${x}"), values, &mut budget);
            assert_eq!(got.as_deref(), Ok("/a%2Fb"));
            assert_eq!(budget.left(), N - "/a%2Fb".len() as u64);
        });
    }

    /// A body with every kind of piece takes what it writes: its keys,
    /// quotes, colons, commas and brackets, its literals, a whole reference
    /// at its value's written size, and text at its escaped size, a list's
    /// text included.
    #[test]
    fn a_json_body_counts_its_written_size() {
        let whole = |text| JsonTemplate::String(tpl(text));
        let body = JsonTemplate::Object(vec![
            ("n".to_owned(), JsonTemplate::Number(Int(-12))),
            ("f".to_owned(), JsonTemplate::Number(Float(1.5))),
            ("b\"".to_owned(), JsonTemplate::Bool(true)),
            ("z".to_owned(), JsonTemplate::Null),
            (
                "l".to_owned(),
                JsonTemplate::Array(vec![
                    JsonTemplate::Number(UInt(u64::MAX)),
                    JsonTemplate::Array(vec![]),
                    JsonTemplate::Object(vec![("k".to_owned(), whole("v"))]),
                ]),
            ),
            ("o".to_owned(), JsonTemplate::Object(vec![])),
            ("w".to_owned(), whole("${list}")),
            ("t".to_owned(), whole("q\"\n${x}")),
            ("h".to_owned(), whole("list=${list}")),
        ]);
        let list_value = list(vec![s("a\"b"), JsonValue::Number(Int(1)), JsonValue::Null]);
        with_values(&[("x", s("é\\")), ("list", list_value)], |values| {
            let mut budget = Budget::of(N);
            let built = json(&body, values, &mut budget).expect("every value is set");
            let mut written = String::new();
            built.write_compact(&mut written).unwrap();
            assert_eq!(
                written,
                r#"{"n":-12,"f":1.5,"b\"":true,"z":null,"l":[18446744073709551615,[],{"k":"v"}],"o":{},"w":["a\"b",1,null],"t":"q\"\né\\","h":"list=[\"a\\\"b\",1,null]"}"#
            );
            assert_eq!(budget.left(), N - written.len() as u64);
        });
    }

    #[test]
    fn a_lent_value_takes_nothing() {
        with_values(&[("x", list(vec![s("abc")]))], |values| {
            let mut budget = Budget::of(N);
            let got = typed(&tpl("${x}"), values, &mut budget);
            assert!(matches!(got, Ok(Cow::Borrowed(_))));
            assert_eq!(budget.left(), N);
        });
    }

    /// The piece that would go over is refused before it is copied, so the
    /// text never grows past the budget, and it takes nothing.
    #[test]
    fn a_refused_piece_takes_nothing() {
        with_values(&[("x", s("abcdef"))], |values| {
            let mut budget = Budget::of(10);
            let got = text(&tpl("${x}${x}"), values, Weigh::Bytes, &mut budget);
            assert_eq!(got, Err(Unset));
            assert_eq!(budget.left(), 4);
        });
    }

    /// The budget's own count can't tell a take before the append from one
    /// after it, so this looks at how long the text ever got.
    #[test]
    fn no_text_grows_past_the_budget() {
        with_values(&[("x", s("abcdef"))], |values| {
            take_longest();
            let mut budget = Budget::of(10);
            let got = text(&tpl("${x}${x}"), values, Weigh::Bytes, &mut budget);
            assert_eq!(got, Err(Unset));
            let longest = take_longest();
            assert!((6..=10).contains(&longest), "{longest}");
        });
    }

    /// The same for the other two appends: an encoded value's and a literal's.
    /// Each template's second piece doesn't fit.
    #[test]
    fn no_encoded_or_literal_piece_grows_past_the_budget() {
        with_values(&[("x", s("abcdef"))], |values| {
            take_longest();
            let got = path(&tpl("${x}${x}"), values, &mut Budget::of(10));
            assert_eq!(got, Err(Unset));
            assert_eq!(take_longest(), 6);

            let got = path(&tpl("${x}ghijkl"), values, &mut Budget::of(10));
            assert_eq!(got, Err(Unset));
            assert_eq!(take_longest(), 6);
        });
    }

    /// A whole reference that doesn't fit is refused before its value is
    /// copied. One that fits shows the copy is counted.
    #[test]
    fn a_whole_reference_that_doesnt_fit_is_never_copied() {
        let value = list(vec![s("abcd")]);
        let written = r#"["abcd"]"#.len() as u64;
        let whole = JsonTemplate::String(tpl("${x}"));
        with_values(&[("x", value.clone())], |values| {
            take_cloned();
            let got = json(&whole, values, &mut Budget::of(written - 1));
            assert_eq!(got, Err(Unset));
            assert_eq!(take_cloned(), 0);

            let got = json(&whole, values, &mut Budget::of(written));
            assert_eq!(got, Ok(value));
            assert_eq!(take_cloned(), written);
        });
    }

    /// A list's text is built first, and is held while it is appended, so
    /// both count then. Once the text is dropped, its bytes come back.
    #[test]
    fn a_non_string_value_gives_its_temporary_back() {
        let value = list(vec![JsonValue::Number(Int(1)), s("a")]);
        let written = r#"[1,"a"]"#.len() as u64;
        with_values(&[("x", value)], |values| {
            let mut budget = Budget::of(N);
            let got = text(&tpl("${x}"), values, Weigh::Bytes, &mut budget);
            assert_eq!(got.as_deref(), Ok(r#"[1,"a"]"#));
            assert_eq!(budget.left(), N - written);

            let mut budget = Budget::of(2 * written);
            assert!(text(&tpl("${x}"), values, Weigh::Bytes, &mut budget).is_ok());
            assert_eq!(budget.left(), written);
            let mut budget = Budget::of(2 * written - 1);
            let got = text(&tpl("${x}"), values, Weigh::Bytes, &mut budget);
            assert_eq!(got, Err(Unset));
            assert_eq!(budget.left(), 2 * written - 1);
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
            let whole = |text| {
                json(
                    &JsonTemplate::String(tpl(text)),
                    &values,
                    &mut Budget::new(),
                )
            };
            assert_eq!(
                whole("${vu.id}"),
                Ok(JsonValue::Number(Int(u32::MAX.into())))
            );
            assert_eq!(whole("${vu.iteration}"), Ok(JsonValue::Number(want)));
        }
    }

    /// A value that fails its vetting fails each time it is named, and one
    /// that passed lets no other value through.
    #[test]
    fn each_stored_value_is_vetted_for_itself() {
        let pairs = [
            ("good", list(vec![s("x")])),
            ("deep", deep(MAX_JSON_DEPTH + 1)),
            ("nan", list(vec![JsonValue::Number(Float(f64::NAN))])),
        ];
        with_values(&pairs, |values| {
            let mut budget = Budget::new();
            let mut named = |name: &str| typed(&tpl(name), values, &mut budget).is_ok();
            for _ in 0..2 {
                assert!(named("${good}"));
                assert!(!named("${deep}"));
                assert!(!named("${nan}"));
            }
        });
    }
}
