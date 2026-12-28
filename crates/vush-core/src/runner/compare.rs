//! Comparing a value with what a check expects.
//!
//! Types matter, and nothing is converted: a value equals only one of its
//! own type, so `"5"` isn't `5`, `0` isn't `false` and `null` isn't `""`.
//! Numbers compare by value, exactly, across integers and fractions, so `1`
//! equals `1.0`, and no integer is rounded to a `f64` to compare. Strings
//! compare as text, letter case included, with no Unicode normalization.
//!
//! The value compared can come from anywhere: a path in a body, or a
//! variable. A stored list or object is held as text, and is read back into
//! a tree only while a comparison with another list or object is judged,
//! then dropped.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;

use crate::plan::{Comparison, JsonNumber, Scalar};
use crate::protocol::{JsonText, JsonValue};

use super::read;
use super::render::{self, Budget, Got, Unset, Values, Weigh};

/// A comparison's expected side, with its references filled in. It can hold
/// values from variables, so it has no `Debug`. A whole `"${x}"` in
/// `equals` or `not_equals` borrows the stored value, a list's or object's
/// as its text, for `'v`.
pub(super) enum Expected<'v> {
    /// Whether there is a value at all. A `null` is one.
    Exists(bool),
    /// A value of the same type and the same value.
    Equals(Got<'v>),
    /// The opposite of `Equals`, wherever `Equals` can be judged.
    NotEquals(Got<'v>),
    /// A number greater than this one.
    Gt(JsonNumber),
    /// A number greater than or equal to this one.
    Gte(JsonNumber),
    /// A number less than this one.
    Lt(JsonNumber),
    /// A number less than or equal to this one.
    Lte(JsonNumber),
    /// A string that holds this text.
    Contains(String),
}

impl<'v> Expected<'v> {
    /// `op` with its references filled from `values`. In `equals` and
    /// `not_equals`, a string that is exactly one reference gives the value
    /// with its type, borrowed where it is stored, and any other string
    /// gives its text. `contains` is always text. A reference with no value,
    /// or with none that can be used there, is `Unset`.
    ///
    /// The text it fills counts toward `budget`, one per byte, and going
    /// over it is `Unset`. A borrowed value takes nothing.
    pub(super) fn fill(
        op: &Comparison,
        values: &Values<'v>,
        budget: &mut Budget,
    ) -> Result<Self, Unset> {
        Ok(match op {
            Comparison::Exists(exists) => Self::Exists(*exists),
            Comparison::Equals(scalar) => Self::Equals(filled(scalar, values, budget)?),
            Comparison::NotEquals(scalar) => Self::NotEquals(filled(scalar, values, budget)?),
            Comparison::Gt(bound) => Self::Gt(*bound),
            Comparison::Gte(bound) => Self::Gte(*bound),
            Comparison::Lt(bound) => Self::Lt(*bound),
            Comparison::Lte(bound) => Self::Lte(*bound),
            Comparison::Contains(text) => {
                Self::Contains(render::text(text, values, Weigh::Bytes, budget)?)
            }
        })
    }

    /// Whether this compares a whole list or object, so a list or object it
    /// meets must be given in full, as [`Seen::Value`], to be judged.
    pub(super) fn wants_whole(&self) -> bool {
        match self {
            Self::Equals(want) | Self::NotEquals(want) => Side::from(want).whole(),
            _ => false,
        }
    }
}

/// The value `scalar` stands for: as written, or, for a string, filled in
/// by [`render::typed`] within `budget`.
fn filled<'v>(scalar: &Scalar, values: &Values<'v>, budget: &mut Budget) -> Result<Got<'v>, Unset> {
    let value = match scalar {
        Scalar::Null => JsonValue::Null,
        Scalar::Bool(value) => JsonValue::Bool(*value),
        Scalar::Number(number) => JsonValue::Number(*number),
        Scalar::String(template) => return render::typed(template, values, budget),
    };
    Ok(Got::Value(Cow::Owned(value)))
}

/// What a comparison sees: at a path in a body, or in a variable. It can
/// hold a value from either, so it has no `Debug`.
#[derive(Clone, Copy)]
pub(super) enum Seen<'v> {
    /// Nothing there.
    Missing,
    /// A value. A list or object given here is compared in full.
    Value(&'v JsonValue),
    /// A list or object held in a variable, as its text, which is read back
    /// only to compare it in full with another list or object.
    Text(&'v JsonText),
    /// A list, not copied. It never equals a scalar, and can't be compared
    /// with a whole list or object, so `equals` and `not_equals` of one
    /// both fail.
    List,
    /// An object, not copied, which compares as `List` does.
    Object,
    /// A number or string that can't be held, or a list or object that can't
    /// be kept for a full comparison.
    Unheld,
}

/// Whether `seen` passes `expected`. Only `exists: false` passes on nothing
/// there, and only `exists: true` on a value that can't be held. `equals`
/// and `not_equals` compare a value of any type, `gt`, `gte`, `lt` and
/// `lte` only a number, and `contains` only a string: any other value fails
/// them. `contains` never looks inside a list for an item.
fn holds(seen: Seen<'_>, expected: &Expected<'_>) -> bool {
    match expected {
        Expected::Exists(exists) => *exists != matches!(seen, Seen::Missing),
        Expected::Equals(want) => {
            #[cfg(test)]
            if stored_at(want).is_some() {
                note_compared();
            }
            equal_to(seen, want) == Some(true)
        }
        Expected::NotEquals(want) => {
            #[cfg(test)]
            if stored_at(want).is_some() {
                note_compared();
            }
            equal_to(seen, want) == Some(false)
        }
        Expected::Gt(bound) => order_to(seen, *bound).is_some_and(Ordering::is_gt),
        Expected::Gte(bound) => order_to(seen, *bound).is_some_and(Ordering::is_ge),
        Expected::Lt(bound) => order_to(seen, *bound).is_some_and(Ordering::is_lt),
        Expected::Lte(bound) => order_to(seen, *bound).is_some_and(Ordering::is_le),
        Expected::Contains(text) => {
            matches!(seen, Seen::Value(JsonValue::String(found)) if search(found, text))
        }
    }
}

/// Whether `found` holds `text` anywhere.
fn search(found: &str, text: &str) -> bool {
    #[cfg(test)]
    note_compared();
    found.contains(text)
}

/// The answers to the comparisons of one scope, a step's checks or one
/// `when`, whose work a value's size sets and no budget pays for: `equals`
/// and `not_equals` against a borrowed stored value, and `contains`, which
/// searches the whole of the string seen. Each is computed the first time it
/// is reached, so a comparison repeated costs no more than its first.
///
/// Different comparisons are each computed, so many of them on large values
/// are bounded only by their count times those sizes.
///
/// A value seen is known by its `id`, a stored value expected by its
/// address, and a `contains` text by itself, so a `Judged` must not outlive
/// the values that ids and addresses stand for, which don't change while it
/// lives. It copies no text: it borrows one from a step's checks for `'t`,
/// and takes one over from a `when`'s comparison, whose fill budget has
/// already counted it.
#[derive(Default)]
pub(super) struct Judged<'t> {
    /// What [`equal_to`] gave for a value seen and a stored value.
    equal: HashMap<(usize, usize), Option<bool>>,
    /// Whether a string seen holds a text, for each string and each text.
    contains: HashMap<usize, HashMap<Cow<'t, str>, bool>>,
}

impl<'t> Judged<'t> {
    /// [`holds`], remembered. `id` is a number that stands for the value
    /// `seen` for as long as this lives, or `None` for a value made anew,
    /// which is small and isn't remembered. A `contains` text is borrowed.
    pub(super) fn holds(
        &mut self,
        id: Option<usize>,
        seen: Seen<'_>,
        expected: &'t Expected<'_>,
    ) -> bool {
        match (id, seen, expected) {
            (Some(id), Seen::Value(JsonValue::String(found)), Expected::Contains(text)) => {
                self.contains(id, found, Cow::Borrowed(text))
            }
            _ => self.compare(id, seen, expected),
        }
    }

    /// The same, for an `expected` that is dropped after this: a `contains`
    /// text is moved into the memo.
    pub(super) fn holds_owned(
        &mut self,
        id: Option<usize>,
        seen: Seen<'_>,
        expected: Expected<'_>,
    ) -> bool {
        match (id, seen, expected) {
            (Some(id), Seen::Value(JsonValue::String(found)), Expected::Contains(text)) => {
                self.contains(id, found, Cow::Owned(text))
            }
            (id, seen, expected) => self.compare(id, seen, &expected),
        }
    }

    /// Whether the string `found`, which `id` stands for, holds `text`.
    fn contains(&mut self, id: usize, found: &str, text: Cow<'t, str>) -> bool {
        let texts = self.contains.entry(id).or_default();
        *texts
            .entry(text)
            .or_insert_with_key(|text| search(found, text))
    }

    /// [`holds`] for all but a `contains` of a string seen with an `id`,
    /// remembering `equals` and `not_equals` against a stored value.
    fn compare(&mut self, id: Option<usize>, seen: Seen<'_>, expected: &Expected<'_>) -> bool {
        match (id, expected) {
            (Some(id), Expected::Equals(want)) => self.equal(id, seen, want) == Some(true),
            (Some(id), Expected::NotEquals(want)) => self.equal(id, seen, want) == Some(false),
            _ => holds(seen, expected),
        }
    }

    /// [`equal_to`] of the value `id` stands for and `want`, remembered when
    /// `want` is stored.
    fn equal(&mut self, id: usize, seen: Seen<'_>, want: &Got<'_>) -> Option<bool> {
        let Some(stored) = stored_at(want) else {
            return equal_to(seen, want);
        };
        *self.equal.entry((id, stored)).or_insert_with(|| {
            #[cfg(test)]
            note_compared();
            equal_to(seen, want)
        })
    }
}

/// The address of `want` where it is stored, or `None` for a value made
/// anew.
fn stored_at(want: &Got<'_>) -> Option<usize> {
    match want {
        Got::Value(Cow::Borrowed(value)) => Some(std::ptr::from_ref(*value).addr()),
        Got::Text(text) => Some(std::ptr::from_ref(*text).addr()),
        Got::Value(Cow::Owned(_)) => None,
    }
}

/// One side of `equals` or `not_equals`, as it is held.
#[derive(Clone, Copy)]
enum Side<'a> {
    /// A value, as a tree.
    Tree(&'a JsonValue),
    /// A stored list or object, as its text.
    Text(&'a JsonText),
}

impl<'a> From<&'a Got<'_>> for Side<'a> {
    fn from(got: &'a Got<'_>) -> Self {
        match got {
            Got::Value(value) => Side::Tree(value),
            Got::Text(text) => Side::Text(text),
        }
    }
}

impl Side<'_> {
    /// Whether this is a list or an object.
    fn whole(self) -> bool {
        match self {
            Side::Tree(value) => matches!(value, JsonValue::Array(_) | JsonValue::Object(_)),
            Side::Text(_) => true,
        }
    }
}

/// Whether `seen` equals `want`, or `None` when that can't be judged, so
/// `equals` and `not_equals` both fail: nothing there, a value that can't be
/// held, a list or object not given in full against a list or object, or a
/// NaN that [`equal`] meets.
fn equal_to(seen: Seen<'_>, want: &Got<'_>) -> Option<bool> {
    let want = Side::from(want);
    let seen = match seen {
        Seen::Missing | Seen::Unheld => return None,
        Seen::List | Seen::Object if want.whole() => return None,
        Seen::List | Seen::Object => return Some(false),
        Seen::Value(value) => Side::Tree(value),
        Seen::Text(text) => Side::Text(text),
    };
    equal_sides(seen, want)
}

/// [`equal`] of `seen` and `want`. A stored text is read back into a tree
/// only when both sides are lists or objects, so at most two trees exist,
/// and each is dropped before this returns. A list or object never equals a
/// scalar, so against one a text is unequal, read or not.
fn equal_sides(seen: Side<'_>, want: Side<'_>) -> Option<bool> {
    match (seen, want) {
        (Side::Tree(seen), Side::Tree(want)) => equal(seen, want),
        (seen, want) if !(seen.whole() && want.whole()) => Some(false),
        (Side::Text(seen), Side::Text(want)) => equal(&read::tree(seen), &read::tree(want)),
        (Side::Text(seen), Side::Tree(want)) => equal(&read::tree(seen), want),
        (Side::Tree(seen), Side::Text(want)) => equal(seen, &read::tree(want)),
    }
}

/// The order of `seen` against `bound`, when `seen` is a number.
fn order_to(seen: Seen<'_>, bound: JsonNumber) -> Option<Ordering> {
    match seen {
        Seen::Value(JsonValue::Number(number)) => order(*number, bound),
        _ => None,
    }
}

/// Whether `a` and `b` have the same type and the same value. A list's items
/// are equal in order, and an object's keys are the same, with equal values,
/// in any order. It recurses once for each level the two share, so no
/// deeper than the shallower of them.
///
/// `None` when a pair of numbers it meets, at any depth, can't be ordered,
/// because one is NaN. The pairs are the items at the same place in two
/// lists and the values of the same key in two objects, whether or not
/// the lengths or the keys match, and a pair that differs doesn't stop the
/// search, so where a paired NaN sits doesn't change the answer. A NaN with
/// no partner, past the end of the shorter list or under a key the other
/// object lacks, is never compared.
fn equal(a: &JsonValue, b: &JsonValue) -> Option<bool> {
    match (a, b) {
        (JsonValue::Null, JsonValue::Null) => Some(true),
        (JsonValue::Bool(a), JsonValue::Bool(b)) => Some(a == b),
        (JsonValue::Number(a), JsonValue::Number(b)) => order(*a, *b).map(Ordering::is_eq),
        (JsonValue::String(a), JsonValue::String(b)) => Some(a == b),
        (JsonValue::Array(a), JsonValue::Array(b)) => {
            let same = a
                .iter()
                .zip(b)
                .try_fold(true, |same, (a, b)| Some(equal(a, b)? && same))?;
            Some(same && a.len() == b.len())
        }
        (JsonValue::Object(a), JsonValue::Object(b)) => same_members(a, b),
        _ => Some(false),
    }
}

/// Whether two objects have the same keys with equal values, where a
/// repeated key counts once, the last one, on each side, or `None` as for
/// [`equal`]. The map of `b`'s keys makes this linear in the members, and
/// its hash is randomly keyed, so a server can't pick keys that make it
/// slow.
fn same_members(a: &[(String, JsonValue)], b: &[(String, JsonValue)]) -> Option<bool> {
    // The last value of each of `b`'s keys, and whether `a` has met it yet.
    let mut wanted: HashMap<&str, (&JsonValue, bool)> = HashMap::with_capacity(b.len());
    for (key, value) in b {
        wanted.insert(key, (value, false));
    }
    let mut same = true;
    let mut met = 0;
    // From the end, so the first of a key met is its last.
    for (key, value) in a.iter().rev() {
        let Some((other, done)) = wanted.get_mut(key.as_str()) else {
            same = false;
            continue;
        };
        if *done {
            continue;
        }
        same = equal(value, other)? && same;
        *done = true;
        met += 1;
    }
    Some(same && met == wanted.len())
}

/// The order of two numbers by value, exactly. Two integers compare as
/// `i128`, which holds every `Int` and `UInt`, and two floats as `f64`.
/// `None` when either is NaN. No plan, body or store holds one, but should
/// one ever be met, it is never judged: it has no order, and [`equal`] gives
/// `None` for it, so `equals` and `not_equals` both fail.
fn order(a: JsonNumber, b: JsonNumber) -> Option<Ordering> {
    match (Exact::from(a), Exact::from(b)) {
        (Exact::Integer(a), Exact::Integer(b)) => Some(a.cmp(&b)),
        (Exact::Float(a), Exact::Float(b)) => a.partial_cmp(&b),
        (Exact::Integer(n), Exact::Float(f)) => order_int(n, f),
        (Exact::Float(f), Exact::Integer(n)) => order_int(n, f).map(Ordering::reverse),
    }
}

/// A number as it is compared: an integer exactly, or a float.
enum Exact {
    Integer(i128),
    Float(f64),
}

impl From<JsonNumber> for Exact {
    fn from(number: JsonNumber) -> Self {
        match number {
            JsonNumber::Int(n) => Self::Integer(n.into()),
            JsonNumber::UInt(n) => Self::Integer(n.into()),
            JsonNumber::Float(f) => Self::Float(f),
        }
    }
}

/// The order of integer `n` against float `f`, or `None` when `f` is NaN.
fn order_int(n: i128, f: f64) -> Option<Ordering> {
    (!f.is_nan()).then(|| order_int_float(n, f))
}

/// The order of integer `n` against float `f`, which isn't NaN. Below
/// -2^127, or at 2^127 and up, which takes in both infinities, `f` is
/// outside every i64 and u64. Otherwise its integer part converts to i128
/// exactly, and when that ties with `n`, the fraction decides.
fn order_int_float(n: i128, f: f64) -> Ordering {
    const EDGE: f64 = 170141183460469231731687303715884105728.0; // 2^127
    if f < -EDGE {
        return Ordering::Greater;
    }
    if f >= EDGE {
        return Ordering::Less;
    }
    let whole = f.trunc();
    n.cmp(&(whole as i128))
        .then_with(|| 0.0_f64.partial_cmp(&(f - whole)).unwrap_or(Ordering::Equal))
}

#[cfg(test)]
thread_local! {
    static COMPARED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_compared() {
    COMPARED.with(|compared| compared.set(compared.get() + 1));
}

/// The comparisons computed on this thread since the last call, of the kinds
/// whose work a value's size sets: `equals` and `not_equals` against a
/// borrowed value, and `contains`.
#[cfg(test)]
pub(super) fn take_compared() -> usize {
    COMPARED.with(|compared| compared.replace(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::JsonNumber::{Float, Int, UInt};

    fn int(n: i64) -> JsonValue {
        JsonValue::Number(Int(n))
    }

    fn float(x: f64) -> JsonValue {
        JsonValue::Number(Float(x))
    }

    fn string(text: &str) -> JsonValue {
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

    /// Whether `seen` passes `equals: want`, and whether it passes
    /// `not_equals: want`.
    fn equality(seen: Seen<'_>, want: &JsonValue) -> (bool, bool) {
        (
            holds(seen, &Expected::Equals(Got::Value(Cow::Borrowed(want)))),
            holds(seen, &Expected::NotEquals(Got::Value(Cow::Borrowed(want)))),
        )
    }

    /// The comparisons [`the_comparison_table`] puts to each value, in its
    /// columns' order: `exists: true`, `exists: false`, `equals: same`,
    /// `equals: other`, `not_equals: same`, `not_equals: other`, `gt: 4` and
    /// `contains: "a"`.
    fn columns<'v>(same: &'v JsonValue, other: &'v JsonValue) -> [Expected<'v>; 8] {
        [
            Expected::Exists(true),
            Expected::Exists(false),
            Expected::Equals(Got::Value(Cow::Borrowed(same))),
            Expected::Equals(Got::Value(Cow::Borrowed(other))),
            Expected::NotEquals(Got::Value(Cow::Borrowed(same))),
            Expected::NotEquals(Got::Value(Cow::Borrowed(other))),
            Expected::Gt(Int(4)),
            Expected::Contains("a".to_owned()),
        ]
    }

    /// Every cell of the spec's comparison table. Each row puts two expected
    /// values to what is seen, `same` and `other`. When a value is seen,
    /// `same` equals it and `other`, of the same type where the value has
    /// one, doesn't. When nothing, only a kind or a value that can't be held
    /// is seen, neither equals it, and the row's answers show whether
    /// `not_equals` can judge it.
    #[test]
    fn the_comparison_table() {
        const T: bool = true;
        const F: bool = false;
        let null = JsonValue::Null;
        let yes = JsonValue::Bool(true);
        let five = int(5);
        let ab = string("ab");
        // A list and an object that hold `"a"`, which `contains` never finds.
        let items = list(vec![string("a")]);
        let members = object(vec![("a", string("a"))]);
        let rows: Vec<(&str, Seen<'_>, JsonValue, JsonValue, [bool; 8])> = vec![
            (
                "nothing there",
                Seen::Missing,
                int(5),
                int(6),
                [F, T, F, F, F, F, F, F],
            ),
            (
                "null",
                Seen::Value(&null),
                JsonValue::Null,
                JsonValue::Bool(false),
                [T, F, T, F, F, T, F, F],
            ),
            (
                "a boolean",
                Seen::Value(&yes),
                JsonValue::Bool(true),
                JsonValue::Bool(false),
                [T, F, T, F, F, T, F, F],
            ),
            (
                "a number",
                Seen::Value(&five),
                int(5),
                int(6),
                [T, F, T, F, F, T, T, F],
            ),
            (
                "a string",
                Seen::Value(&ab),
                string("ab"),
                string("ba"),
                [T, F, T, F, F, T, F, T],
            ),
            (
                "a list, against a scalar",
                Seen::List,
                int(1),
                string("a"),
                [T, F, F, F, T, T, F, F],
            ),
            (
                "an object, against a scalar",
                Seen::Object,
                JsonValue::Null,
                string("a"),
                [T, F, F, F, T, T, F, F],
            ),
            (
                "a list, in full",
                Seen::Value(&items),
                list(vec![string("a")]),
                list(vec![string("b")]),
                [T, F, T, F, F, T, F, F],
            ),
            (
                "an object, in full",
                Seen::Value(&members),
                object(vec![("a", string("a"))]),
                object(vec![("a", string("b"))]),
                [T, F, T, F, F, T, F, F],
            ),
            // Only a caller that has the list can compare it in full.
            (
                "a list not kept, against a list",
                Seen::List,
                list(vec![string("a")]),
                list(vec![]),
                [T, F, F, F, F, F, F, F],
            ),
            (
                "a value that can't be held",
                Seen::Unheld,
                int(1),
                string("a"),
                [T, F, F, F, F, F, F, F],
            ),
        ];
        for (row, seen, same, other, answers) in rows {
            for (column, (expected, answer)) in
                columns(&same, &other).iter().zip(answers).enumerate()
            {
                assert_eq!(holds(seen, expected), answer, "{row}, column {column}");
            }
        }
    }

    #[test]
    fn types_never_mix() {
        let pairs = [
            (string("5"), int(5)),
            (int(0), JsonValue::Bool(false)),
            (JsonValue::Null, string("")),
        ];
        for (row, (a, b)) in pairs.iter().enumerate() {
            assert_eq!(equality(Seen::Value(a), b), (false, true), "row {row}");
            assert_eq!(equality(Seen::Value(b), a), (false, true), "row {row}");
        }
        let text = string("5");
        assert!(!holds(Seen::Value(&text), &Expected::Gt(Int(4))));
        assert!(!holds(Seen::Value(&text), &Expected::Lte(Int(5))));
        let five = int(5);
        assert!(!holds(
            Seen::Value(&five),
            &Expected::Contains("5".to_owned())
        ));
    }

    /// Which of `gt`, `gte`, `lt` and `lte` of `bound` `seen` passes.
    fn order_of(seen: &JsonValue, bound: JsonNumber) -> [bool; 4] {
        [
            Expected::Gt(bound),
            Expected::Gte(bound),
            Expected::Lt(bound),
            Expected::Lte(bound),
        ]
        .map(|expected| holds(Seen::Value(seen), &expected))
    }

    #[test]
    fn numbers_compare_by_value_exactly() {
        let parsed = JsonNumber::parse("1e0")
            .expect("`1e0` is a number")
            .expect("`1e0` can be held");
        assert_eq!(parsed, Float(1.0));
        let ones = [int(1), float(1.0), JsonValue::Number(parsed)];
        for a in &ones {
            for b in &ones {
                assert_eq!(equality(Seen::Value(a), b), (true, false), "{a:?}");
            }
        }
        let zeros = [int(0), float(-0.0), float(0.0)];
        for a in &zeros {
            for b in &zeros {
                assert_eq!(equality(Seen::Value(a), b), (true, false));
            }
        }

        // 2^53 + 1 has no `f64`, so rounding it would make it equal 2^53.
        let odd = int(9_007_199_254_740_993);
        let even = Float(9_007_199_254_740_992.0);
        let even_value = JsonValue::Number(even);
        assert_eq!(equality(Seen::Value(&odd), &even_value), (false, true));
        assert_eq!(order_of(&odd, even), [true, true, false, false]);
        assert_eq!(
            order_of(&even_value, Int(9_007_199_254_740_993)),
            [false, false, true, true]
        );

        let largest = JsonValue::Number(UInt(u64::MAX));
        let two_to_64 = Float(18_446_744_073_709_551_616.0);
        assert_eq!(order_of(&largest, two_to_64), [false, false, true, true]);
        assert_eq!(
            equality(Seen::Value(&largest), &JsonValue::Number(two_to_64)),
            (false, true)
        );

        let smallest = int(i64::MIN);
        let minus_two_to_63 = float(-9_223_372_036_854_775_808.0);
        assert_eq!(
            equality(Seen::Value(&smallest), &minus_two_to_63),
            (true, false)
        );

        // A fraction decides a tie of whole parts, on either side of zero.
        let rows = [
            (int(0), Float(0.5), [false, false, true, true]),
            (int(0), Float(-0.5), [true, true, false, false]),
            (int(-1), Float(-0.5), [false, false, true, true]),
            (float(0.5), Int(0), [true, true, false, false]),
            (float(2.5), Int(2), [true, true, false, false]),
            (float(-2.5), Int(-2), [false, false, true, true]),
            (float(0.1), Float(0.1), [false, true, false, true]),
            (int(3), UInt(3), [false, true, false, true]),
            (int(-1), UInt(u64::MAX), [false, false, true, true]),
            (largest.clone(), Float(1e300), [false, false, true, true]),
            (smallest.clone(), Float(-1e300), [true, true, false, false]),
            (
                smallest.clone(),
                Float(f64::MAX),
                [false, false, true, true],
            ),
        ];
        for (row, (seen, bound, want)) in rows.iter().enumerate() {
            assert_eq!(order_of(seen, *bound), *want, "row {row}");
        }
    }

    #[test]
    fn strings_compare_as_text() {
        let a = string("a");
        assert_eq!(equality(Seen::Value(&a), &string("A")), (false, true));
        let composed = string("\u{e9}");
        let decomposed = string("e\u{301}");
        assert_eq!(equality(Seen::Value(&composed), &decomposed), (false, true));
        let abc = string("abc");
        assert!(holds(
            Seen::Value(&abc),
            &Expected::Contains("bc".to_owned())
        ));
        assert!(!holds(
            Seen::Value(&abc),
            &Expected::Contains("BC".to_owned())
        ));
        let empty = string("");
        assert!(holds(
            Seen::Value(&empty),
            &Expected::Contains(String::new())
        ));
        assert!(!holds(
            Seen::Value(&empty),
            &Expected::Contains("a".to_owned())
        ));
    }

    #[test]
    fn lists_and_objects_compare_in_full() {
        let rows = [
            (
                list(vec![int(1), string("a")]),
                list(vec![float(1.0), string("a")]),
                true,
            ),
            (
                list(vec![int(1), int(2)]),
                list(vec![int(2), int(1)]),
                false,
            ),
            (list(vec![int(1)]), list(vec![int(1), int(1)]), false),
            (list(vec![]), object(vec![]), false),
            (
                object(vec![("a", int(1)), ("b", list(vec![int(2)]))]),
                object(vec![("b", list(vec![float(2.0)])), ("a", int(1))]),
                true,
            ),
            (
                object(vec![("a", int(1))]),
                object(vec![("a", int(1)), ("b", int(2))]),
                false,
            ),
            (
                object(vec![("a", int(1)), ("b", int(2))]),
                object(vec![("a", int(1))]),
                false,
            ),
            (
                object(vec![("a", int(1))]),
                object(vec![("b", int(1))]),
                false,
            ),
            // A repeated key counts once, the last one, on either side.
            (
                object(vec![("a", int(1)), ("a", int(2))]),
                object(vec![("a", int(2))]),
                true,
            ),
            (
                object(vec![("a", int(1)), ("a", int(2))]),
                object(vec![("a", int(1))]),
                false,
            ),
            (
                object(vec![("a", int(2))]),
                object(vec![("a", int(1)), ("b", int(3)), ("a", int(2))]),
                false,
            ),
            (
                object(vec![("b", int(3)), ("a", int(2))]),
                object(vec![("a", int(1)), ("b", int(3)), ("a", int(2))]),
                true,
            ),
        ];
        for (row, (seen, want, equal)) in rows.iter().enumerate() {
            assert_eq!(
                equality(Seen::Value(seen), want),
                (*equal, !*equal),
                "row {row}"
            );
        }
        assert_eq!(equality(Seen::List, &int(1)), (false, true));
        assert_eq!(equality(Seen::Object, &int(1)), (false, true));
        let items = list(vec![int(1)]);
        assert_eq!(equality(Seen::Unheld, &items), (false, false));
        let members = object(vec![("a", int(1))]);
        assert_eq!(equality(Seen::Unheld, &members), (false, false));
    }

    /// Codex's first review of P3.3. `equals` and `not_equals` of a whole
    /// `"${x}"` hold the stored value itself, not a copy, so a check that
    /// names a large value many times holds it once. A list is held as its
    /// stored text.
    #[test]
    fn a_whole_reference_is_expected_where_it_is_stored() {
        use std::num::NonZeroU32;

        use super::super::inputs::{Scopes, Stored, Variables, Vu};

        let mut user = Variables::new();
        user.set("x", list(vec![int(1), string("a")])).unwrap();
        let Some(Stored::Text(stored)) = user.get("x") else {
            panic!("`x` is held as its text");
        };
        let empty = Variables::new();
        let values = Values {
            vu: Some(Vu {
                id: NonZeroU32::MIN,
                iteration: 0,
            }),
            user: &user,
            scopes: Scopes {
                env: &empty,
                global: &empty,
                scenario: &empty,
            },
        };
        let whole = || Scalar::String("${x}".parse().expect("a template"));
        let Ok(Expected::Equals(Got::Text(want))) =
            Expected::fill(&Comparison::Equals(whole()), &values, &mut Budget::new())
        else {
            panic!("`equals` borrows `x`");
        };
        assert!(std::ptr::eq(want, stored));
        let Ok(Expected::NotEquals(Got::Text(want))) =
            Expected::fill(&Comparison::NotEquals(whole()), &values, &mut Budget::new())
        else {
            panic!("`not_equals` borrows `x`");
        };
        assert!(std::ptr::eq(want, stored));
    }

    /// `value` as a store holds a list or object: its compact text.
    fn text_of(value: &JsonValue) -> JsonText {
        JsonText::from_value(value).unwrap()
    }

    /// `got` again, for a second comparison.
    fn again<'a>(got: &Got<'a>) -> Got<'a> {
        match got {
            Got::Value(Cow::Borrowed(value)) => Got::Value(Cow::Borrowed(value)),
            Got::Value(Cow::Owned(value)) => Got::Value(Cow::Owned(value.clone())),
            Got::Text(text) => Got::Text(text),
        }
    }

    /// A stored list or object, seen or expected as its text, gives the
    /// answers its tree gave. Its text is read back only to compare it with
    /// another list or object, and against a scalar, a kind not copied or
    /// any other comparison, it is judged from its kind alone.
    #[test]
    fn a_stored_text_compares_as_its_tree() {
        let a = object(vec![("a", int(1)), ("b", list(vec![int(2)]))]);
        let reordered = object(vec![("b", list(vec![float(2.0)])), ("a", int(1))]);
        let other = object(vec![("a", int(1))]);
        let (a_text, reordered_text) = (text_of(&a), text_of(&reordered));
        let one = int(1);
        let read_back = |seen: Seen<'_>, want: Got<'_>| {
            let before = read::trees();
            let answers = (
                holds(seen, &Expected::Equals(again(&want))),
                holds(seen, &Expected::NotEquals(want)),
            );
            (answers, read::trees() - before)
        };
        let rows = [
            (
                Seen::Text(&a_text),
                Got::Text(&reordered_text),
                (true, false),
                4,
            ),
            (
                Seen::Value(&a),
                Got::Text(&reordered_text),
                (true, false),
                2,
            ),
            (
                Seen::Text(&a_text),
                Got::Value(Cow::Borrowed(&reordered)),
                (true, false),
                2,
            ),
            (Seen::Value(&other), Got::Text(&a_text), (false, true), 2),
            (
                Seen::Text(&a_text),
                Got::Value(Cow::Owned(int(1))),
                (false, true),
                0,
            ),
            (Seen::Value(&one), Got::Text(&a_text), (false, true), 0),
            (Seen::Object, Got::Text(&a_text), (false, false), 0),
            (Seen::Missing, Got::Text(&a_text), (false, false), 0),
        ];
        for (row, (seen, want, answers, trees)) in rows.into_iter().enumerate() {
            assert_eq!(read_back(seen, want), (answers, trees), "row {row}");
        }
        let seen = Seen::Text(&a_text);
        assert!(holds(seen, &Expected::Exists(true)));
        assert!(!holds(seen, &Expected::Exists(false)));
        assert!(!holds(seen, &Expected::Gt(Int(0))));
        assert!(!holds(seen, &Expected::Lte(Int(0))));
        assert!(!holds(seen, &Expected::Contains("a".to_owned())));
    }

    /// No plan, body or store holds a NaN, but wherever one meets a number
    /// it is never judged: `equals` and `not_equals` both fail, at any depth
    /// and wherever it sits, and so does every order.
    #[test]
    fn a_nan_is_never_judged() {
        let nan = float(f64::NAN);
        let rows = [
            (nan.clone(), int(5)),
            (int(5), nan.clone()),
            (nan.clone(), nan.clone()),
            (list(vec![nan.clone()]), list(vec![int(5)])),
            (list(vec![int(5)]), list(vec![nan.clone()])),
            (
                object(vec![("a", nan.clone())]),
                object(vec![("a", int(5))]),
            ),
            (
                object(vec![("a", int(5))]),
                object(vec![("a", nan.clone())]),
            ),
            // Not even after a pair that differs, or when the lengths or
            // the keys differ.
            (list(vec![int(1), nan.clone()]), list(vec![int(2), int(5)])),
            (list(vec![nan.clone()]), list(vec![int(5), int(6)])),
            (
                object(vec![("a", nan.clone()), ("b", int(1))]),
                object(vec![("a", int(5)), ("c", int(1))]),
            ),
            (
                list(vec![object(vec![("a", list(vec![nan.clone()]))])]),
                list(vec![object(vec![("a", list(vec![int(5)]))])]),
            ),
        ];
        for (row, (seen, want)) in rows.iter().enumerate() {
            assert_eq!(
                equality(Seen::Value(seen), want),
                (false, false),
                "row {row}"
            );
        }
        for bound in [Int(5), UInt(5), Float(5.0), Float(f64::NAN)] {
            assert_eq!(order_of(&nan, bound), [false; 4], "{bound:?}");
        }
        for seen in [int(5), JsonValue::Number(UInt(5)), float(5.0)] {
            assert_eq!(order_of(&seen, Float(f64::NAN)), [false; 4], "{seen:?}");
        }
    }

    /// The memo keeps the one text it was given, borrowed or moved, and
    /// nothing for a `contains` of a value that isn't a string.
    #[test]
    fn a_memo_keeps_no_copy_of_a_text_and_none_for_a_non_string() {
        let string = JsonValue::String("abc".to_owned());
        let number = JsonValue::Number(JsonNumber::Int(1));
        let contains = || Expected::Contains("b".to_owned());
        let borrowed = contains();
        let owned = contains();
        let address = |expected: &Expected<'_>| match expected {
            Expected::Contains(text) => text.as_ptr(),
            _ => unreachable!(),
        };
        let (borrowed_at, owned_at) = (address(&borrowed), address(&owned));
        let mut judged = Judged::default();
        take_compared();
        for seen in [Seen::Value(&number), Seen::List, Seen::Missing] {
            assert!(!judged.holds(Some(1), seen, &borrowed));
            assert!(!judged.holds_owned(Some(1), seen, contains()));
        }
        assert!(judged.contains.is_empty());
        assert_eq!(take_compared(), 0);

        assert!(judged.holds(Some(2), Seen::Value(&string), &borrowed));
        assert!(judged.holds_owned(Some(3), Seen::Value(&string), owned));
        let kept = |id| judged.contains[&id].keys().next().unwrap().as_ptr();
        assert_eq!((kept(2), kept(3)), (borrowed_at, owned_at));
        assert_eq!(take_compared(), 2);
    }
}
