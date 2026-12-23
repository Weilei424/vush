//! Judging an `if` step's `when` against the values of an iteration or
//! a hook run.

use std::borrow::Cow;
use std::slice;

use crate::plan::{Comparison, Condition, VarRef};

use super::compare::{Expected, Judged, Seen};
use super::render::{Budget, Unset, Values};

/// A condition opened on the way down to a comparison, still to be decided.
enum Open<'c> {
    /// A `not`, which turns its condition's answer over.
    Not,
    /// An `all`, with the conditions after the one being judged.
    All(slice::Iter<'c, Condition>),
    /// An `any`, with the conditions after the one being judged.
    Any(slice::Iter<'c, Condition>),
}

/// Whether `when` holds, against `values` as they are now. `Err(Unset)`
/// means it can't be judged: a comparison it reaches reads a variable with
/// no value and isn't `exists`, or has a `${...}` in its value that can't be
/// filled. That ends the whole `when`, wherever the comparison sits.
///
/// Every text its comparisons fill counts toward `budget`, the `when`'s
/// own, and none is given back as the `when` goes on. A text that would go
/// over it is refused before it is built, and is `Unset` too.
///
/// `all` and `any` judge their conditions left to right, and stop at the
/// first that decides them: a false one for `all`, a true one for `any`. A
/// condition past it is never read, so it can't fail the `when`. An `all`
/// with no conditions is true, and an `any` with none is false, though a
/// plan holds neither.
///
/// A comparison it repeats with a large value is judged once (see
/// [`Judged`]).
///
/// It loops with a stack of its own, never calling itself, so a `when`
/// nested however deep costs no call stack, and its walk is linear in the
/// size of the `when`.
pub(super) fn decide(
    when: &Condition,
    values: &Values<'_>,
    budget: &mut Budget,
) -> Result<bool, Unset> {
    let mut open = Vec::new();
    let mut judged = Judged::default();
    let mut current = when;
    'judge: loop {
        // Down to the first comparison of `current`, opening each condition
        // on the way.
        let mut answer = loop {
            match current {
                Condition::Compare { var, op } => {
                    break compare(var, op, values, budget, &mut judged)?;
                }
                Condition::Not(inner) => {
                    open.push(Open::Not);
                    current = inner;
                }
                Condition::All(list) => match list.split_first() {
                    Some((first, rest)) => {
                        open.push(Open::All(rest.iter()));
                        current = first;
                    }
                    None => break true,
                },
                Condition::Any(list) => match list.split_first() {
                    Some((first, rest)) => {
                        open.push(Open::Any(rest.iter()));
                        current = first;
                    }
                    None => break false,
                },
            }
        };
        // Up through the open conditions, until one has a condition left to
        // judge or none is open.
        while let Some(innermost) = open.last_mut() {
            match innermost {
                Open::Not => answer = !answer,
                Open::All(rest) if answer => {
                    if let Some(next) = rest.next() {
                        current = next;
                        continue 'judge;
                    }
                }
                Open::Any(rest) if !answer => {
                    if let Some(next) = rest.next() {
                        current = next;
                        continue 'judge;
                    }
                }
                // A false condition decides an `all`, and a true one an
                // `any`.
                Open::All(_) | Open::Any(_) => {}
            }
            open.pop();
        }
        return Ok(answer);
    }
}

/// Judges `var` with `op`, filling its value within `budget`. Only `exists`
/// judges a variable with no value; any other comparison of one can't be
/// judged. The variable is looked up first, so a comparison of a missing one
/// fills nothing unless it is `exists`. `judged` is the `when`'s own.
fn compare(
    var: &VarRef,
    op: &Comparison,
    values: &Values<'_>,
    budget: &mut Budget,
    judged: &mut Judged<'_>,
) -> Result<bool, Unset> {
    let seen = values.get(var);
    if seen.is_err() && !matches!(op, Comparison::Exists(_)) {
        return Err(Unset);
    }
    let expected = Expected::fill(op, values, budget)?;
    Ok(match seen {
        // A stored value is known by its address. One made anew, such as
        // `vu.id`, isn't remembered.
        Ok(Cow::Borrowed(value)) => {
            let id = std::ptr::from_ref(value) as usize;
            judged.holds_owned(Some(id), Seen::Value(value), expected)
        }
        Ok(Cow::Owned(value)) => judged.holds_owned(None, Seen::Value(&value), expected),
        Err(Unset) => judged.holds_owned(None, Seen::Missing, expected),
    })
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;
    use crate::plan::JsonNumber::{self, Float, Int};
    use crate::plan::{Scalar, Template};
    use crate::protocol::JsonValue;
    use crate::runner::compare::take_compared;
    use crate::runner::inputs::{Scopes, Variables, Vu};
    use crate::runner::render::take_vetted;

    const T: Result<bool, Unset> = Ok(true);
    const F: Result<bool, Unset> = Ok(false);
    const U: Result<bool, Unset> = Err(Unset);

    fn tpl(text: &str) -> Template {
        text.parse().unwrap()
    }

    fn s(text: &str) -> JsonValue {
        JsonValue::String(text.to_owned())
    }

    fn int(n: i64) -> JsonValue {
        JsonValue::Number(Int(n))
    }

    fn float(x: f64) -> JsonValue {
        JsonValue::Number(Float(x))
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

    /// A comparison of the variable `var` names, such as `x` or `env.PORT`.
    fn when(var: &str, op: Comparison) -> Condition {
        Condition::Compare {
            var: var.parse().unwrap(),
            op,
        }
    }

    /// `equals: text`, where `text` is a template.
    fn equals(text: &str) -> Comparison {
        Comparison::Equals(Scalar::String(tpl(text)))
    }

    /// `not_equals: text`, where `text` is a template.
    fn not_equals(text: &str) -> Comparison {
        Comparison::NotEquals(Scalar::String(tpl(text)))
    }

    /// `contains: text`, where `text` is a template.
    fn has(text: &str) -> Comparison {
        Comparison::Contains(tpl(text))
    }

    /// `equals: number`.
    fn equals_number(number: JsonNumber) -> Comparison {
        Comparison::Equals(Scalar::Number(number))
    }

    fn not(inner: Condition) -> Condition {
        Condition::Not(Box::new(inner))
    }

    /// A store that holds `pairs`.
    fn store(pairs: &[(&str, JsonValue)]) -> Variables {
        let mut variables = Variables::new();
        for (name, value) in pairs {
            variables.set(*name, value.clone());
        }
        variables
    }

    /// Judges `when` with `user` as the user's variables and `env` as the
    /// `env.` scope, in user 1's first iteration, with nothing in the other
    /// scopes.
    fn judge_in(user: &Variables, env: &Variables, when: &Condition) -> Result<bool, Unset> {
        judge_within(user, env, when, &mut Budget::new())
    }

    /// The same, within `budget`.
    fn judge_within(
        user: &Variables,
        env: &Variables,
        when: &Condition,
        budget: &mut Budget,
    ) -> Result<bool, Unset> {
        let empty = Variables::new();
        decide(
            when,
            &Values {
                vu: Some(Vu {
                    id: NonZeroU32::MIN,
                    iteration: 0,
                }),
                user,
                scopes: Scopes {
                    env,
                    global: &empty,
                    scenario: &empty,
                },
            },
            budget,
        )
    }

    /// Judges `when` with `pairs` as the user's variables, in user 1's first
    /// iteration, with empty scopes.
    fn judge(pairs: &[(&str, JsonValue)], when: &Condition) -> Result<bool, Unset> {
        judge_in(&store(pairs), &Variables::new(), when)
    }

    /// Every row of the spec's table for a variable `x`. Each row puts the
    /// comparisons `exists: true`, `exists: false`, `equals: same`, `equals:
    /// other`, `not_equals: same`, `not_equals: other`, `gt: 4` and
    /// `contains: "a"` to `x`, with `y` set where `same` is a whole
    /// `"${y}"`.
    #[test]
    fn the_table_judges_a_variable() {
        let whole = || Scalar::String(tpl("${y}"));
        let one = || Scalar::Number(Int(1));
        let rows = [
            (
                None,
                None,
                Scalar::String(tpl("a")),
                one(),
                [F, T, U, U, U, U, U, U],
            ),
            (
                Some(JsonValue::Null),
                None,
                Scalar::Null,
                one(),
                [T, F, T, F, F, T, F, F],
            ),
            (
                Some(JsonValue::Bool(true)),
                None,
                Scalar::Bool(true),
                Scalar::Bool(false),
                [T, F, T, F, F, T, F, F],
            ),
            (
                Some(int(5)),
                None,
                Scalar::Number(Float(5.0)),
                Scalar::String(tpl("5")),
                [T, F, T, F, F, T, T, F],
            ),
            (
                Some(s("abc")),
                None,
                Scalar::String(tpl("abc")),
                Scalar::String(tpl("ABC")),
                [T, F, T, F, F, T, F, T],
            ),
            (
                Some(list(vec![int(1), int(2)])),
                Some(list(vec![int(1), int(2)])),
                whole(),
                one(),
                [T, F, T, F, F, T, F, F],
            ),
            (
                Some(object(vec![("a", int(1)), ("b", int(2))])),
                Some(object(vec![("b", int(2)), ("a", int(1))])),
                whole(),
                one(),
                [T, F, T, F, F, T, F, F],
            ),
        ];
        for (row, (x, y, same, other, want)) in rows.into_iter().enumerate() {
            let mut pairs = Vec::new();
            pairs.extend(x.map(|x| ("x", x)));
            pairs.extend(y.map(|y| ("y", y)));
            let ops = [
                Comparison::Exists(true),
                Comparison::Exists(false),
                Comparison::Equals(same.clone()),
                Comparison::Equals(other.clone()),
                Comparison::NotEquals(same),
                Comparison::NotEquals(other),
                Comparison::Gt(Int(4)),
                has("a"),
            ];
            let got = ops.map(|op| judge(&pairs, &when("x", op)));
            assert_eq!(got, want, "row {row}");
        }
    }

    /// `gt`, `gte`, `lt` and `lte` on every row of the spec's table for a
    /// variable `x`: each compares a number by value, either side of its
    /// bound, and is false for every other type. On a missing `x` none can
    /// be judged.
    #[test]
    fn every_order_comparison_judges_a_number() {
        let rows = [
            (None, [U, U, U, U, U, U, U, U]),
            (Some(JsonValue::Null), [F, F, F, F, F, F, F, F]),
            (Some(JsonValue::Bool(true)), [F, F, F, F, F, F, F, F]),
            (Some(int(5)), [T, F, T, F, T, F, T, F]),
            (Some(float(5.0)), [T, F, T, F, T, F, T, F]),
            (Some(s("5")), [F, F, F, F, F, F, F, F]),
            (Some(list(vec![int(5)])), [F, F, F, F, F, F, F, F]),
            (Some(object(vec![("a", int(5))])), [F, F, F, F, F, F, F, F]),
        ];
        for (row, (x, want)) in rows.into_iter().enumerate() {
            let pairs: Vec<_> = x.into_iter().map(|x| ("x", x)).collect();
            let ops = [
                Comparison::Gt(Int(4)),
                Comparison::Gt(Int(5)),
                Comparison::Gte(Int(5)),
                Comparison::Gte(Int(6)),
                Comparison::Lt(Int(6)),
                Comparison::Lt(Int(5)),
                Comparison::Lte(Int(5)),
                Comparison::Lte(Int(4)),
            ];
            let got = ops.map(|op| judge(&pairs, &when("x", op)));
            assert_eq!(got, want, "row {row}");
        }
    }

    #[test]
    fn a_stored_null_exists_and_equals_only_null() {
        let pairs = [("x", JsonValue::Null)];
        assert_eq!(
            judge(&pairs, &when("x", Comparison::Equals(Scalar::Null))),
            T
        );
        assert_eq!(judge(&pairs, &when("x", equals(""))), F);
        let no = Comparison::Equals(Scalar::Bool(false));
        assert_eq!(judge(&pairs, &when("x", no)), F);
        assert_eq!(judge(&pairs, &when("x", has(""))), F);
    }

    #[test]
    fn vu_numbers_are_never_missing() {
        assert_eq!(judge(&[], &when("vu.id", equals_number(Int(1)))), T);
        assert_eq!(judge(&[], &when("vu.iteration", equals_number(Int(0)))), T);
        assert_eq!(judge(&[], &when("vu.iteration", Comparison::Gt(Int(0)))), F);
        assert_eq!(judge(&[], &when("vu.id", Comparison::Exists(false))), F);
    }

    #[test]
    fn scopes_are_read_by_their_prefix() {
        let env = store(&[("PORT", s("8080"))]);
        let user = Variables::new();
        let port = |op| judge_in(&user, &env, &when("env.PORT", op));
        assert_eq!(port(equals_number(Int(8080))), F);
        assert_eq!(port(equals("8080")), T);
        for var in ["env.NONE", "global.g", "scenario.s"] {
            let missing = |op| judge_in(&user, &env, &when(var, op));
            assert_eq!(missing(Comparison::Exists(false)), T, "{var}");
            assert_eq!(missing(equals("x")), U, "{var}");
        }
    }

    #[test]
    fn a_nan_follows_the_comparison_rule() {
        let pairs = [("x", float(f64::NAN))];
        let x = |op| judge(&pairs, &when("x", op));
        assert_eq!(x(Comparison::Exists(true)), T);
        assert_eq!(x(equals_number(Int(5))), F);
        assert_eq!(x(Comparison::NotEquals(Scalar::Number(Int(5)))), F);
        assert_eq!(x(Comparison::Gt(Int(4))), F);
        assert_eq!(x(not_equals("a")), T);
    }

    #[test]
    fn values_are_filled_when_judged() {
        let x_is = |x: JsonValue, y: JsonValue, op| judge(&[("x", x), ("y", y)], &when("x", op));
        assert_eq!(x_is(int(5), int(5), equals("${y}")), T);
        assert_eq!(x_is(s("5"), int(5), equals("${y}")), F);
        assert_eq!(x_is(s("abc"), s("b"), has("${y}")), T);
        assert_eq!(x_is(s("id-5"), int(5), equals("id-${y}")), T);
        assert_eq!(judge(&[("x", int(5))], &when("x", equals("${none}"))), U);
        let with_z = |x: JsonValue, op| judge(&[("x", x), ("z", JsonValue::Null)], &when("x", op));
        assert_eq!(with_z(s("abc"), has("${z}")), U);
        assert_eq!(with_z(s("abc"), equals("a${z}")), U);
        assert_eq!(with_z(JsonValue::Null, equals("${z}")), T);
    }

    /// The result is the same in either order, so this only pins it. A
    /// missing variable is unset before the value is filled, which keeps
    /// 1,024 copies of a 64 KiB string from being built.
    #[test]
    fn a_missing_variable_is_unset_before_its_value_is_filled() {
        let big = [("big", s(&"a".repeat(64 * 1024)))];
        let many = "${big}".repeat(1024);
        assert_eq!(judge(&big, &when("token", has(&many))), U);
        assert_eq!(judge(&big, &when("token", equals(&many))), U);
        assert_eq!(judge(&big, &when("token", Comparison::Exists(false))), T);
    }

    #[test]
    fn a_whole_reference_too_deep_or_not_finite_is_unset() {
        let mut deep = s("y");
        for _ in 0..129 {
            deep = list(vec![deep]);
        }
        let pairs = [("x", int(1)), ("y", deep)];
        assert_eq!(judge(&pairs, &when("x", equals("${y}"))), U);
        let pairs = [("x", int(1)), ("y", float(f64::INFINITY))];
        assert_eq!(judge(&pairs, &when("x", not_equals("${y}"))), U);
    }

    /// The texts a `when` fills count toward its budget, and one that goes
    /// over can't be judged.
    #[test]
    fn a_when_past_its_budget_is_unset() {
        let user = store(&[("x", s("abcd"))]);
        let env = Variables::new();
        let condition = when("x", has("abcd"));
        let within = |bytes| judge_within(&user, &env, &condition, &mut Budget::of(bytes));
        assert_eq!(within(3), U);
        assert_eq!(within(4), T);
    }

    #[test]
    fn all_and_any_stop_at_their_decision() {
        let t = || when("x", Comparison::Exists(true));
        let f = || when("x", Comparison::Exists(false));
        let u = || when("none", equals("a"));
        let all = Condition::All;
        let any = Condition::Any;
        let pairs = [("x", int(1))];
        let cases = [
            (all(vec![f(), u()]), F),
            (all(vec![t(), u()]), U),
            (any(vec![t(), u()]), T),
            (any(vec![f(), u()]), U),
            (all(vec![u(), f()]), U),
            (any(vec![u(), t()]), U),
            (not(u()), U),
            (not(f()), T),
            (all(vec![t(), t()]), T),
            (any(vec![f(), f()]), F),
            (all(vec![t(), any(vec![f(), not(f())])]), T),
        ];
        for (index, (condition, want)) in cases.into_iter().enumerate() {
            assert_eq!(judge(&pairs, &condition), want, "case {index}");
        }
    }

    #[test]
    fn a_deep_condition_judges_on_a_small_stack() {
        let judged = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let t = || when("vu.id", Comparison::Exists(true));
                let mut nots = t();
                let mut alls = t();
                let mut anys = t();
                for _ in 0..1000 {
                    nots = not(nots);
                    alls = Condition::All(vec![alls]);
                    anys = Condition::Any(vec![anys]);
                }
                [nots, alls, anys].map(|condition| judge(&[], &condition))
            })
            .expect("the thread starts")
            .join()
            .expect("no stack overflow");
        assert_eq!(judged, [T, T, T]);
    }

    /// An `all` whose comparisons all name one stored list walks it once to
    /// vet it.
    #[test]
    fn a_stored_value_named_by_many_comparisons_is_vetted_once() {
        let pairs = [("x", list(vec![int(1); 1_000])), ("y", int(1))];
        let all = Condition::All(vec![when("y", not_equals("${x}")); 2_048]);
        take_vetted();
        assert_eq!(judge(&pairs, &all), T);
        assert_eq!(take_vetted(), 1);
    }

    /// An `all` or `any` that its first condition decides never vets the
    /// value a later one names, however bad it is.
    #[test]
    fn a_decided_condition_vets_no_later_value() {
        let pairs = [
            ("bad", list(vec![float(f64::NAN)])),
            ("good", int(1)),
            ("y", int(1)),
        ];
        let first = |name: &str| when("y", equals(name));
        let bad = when("y", not_equals("${bad}"));
        let any = Condition::Any(vec![first("${good}"), bad.clone()]);
        let all = Condition::All(vec![when("y", not_equals("${good}")), bad.clone()]);
        take_vetted();
        assert_eq!(judge(&pairs, &any), T);
        assert_eq!(judge(&pairs, &all), F);
        assert_eq!(take_vetted(), 2);
        assert_eq!(judge(&pairs, &bad), U);
    }

    /// Two lists of 1,000 numbers, equal but stored apart.
    fn two_lists() -> [(&'static str, JsonValue); 2] {
        let numbers = list(vec![int(1); 1_000]);
        [("x", numbers.clone()), ("y", numbers)]
    }

    /// An `all` that repeats one comparison with a large value computes it
    /// once.
    #[test]
    fn a_repeated_comparison_is_computed_once() {
        let all = Condition::All(vec![when("x", equals("${y}")); 2_048]);
        take_compared();
        assert_eq!(judge(&two_lists(), &all), T);
        assert_eq!(take_compared(), 1);

        let pairs = [("x", s(&"a".repeat(64 * 1024)))];
        let all = Condition::All(vec![when("x", has("a")); 2_048]);
        assert_eq!(judge(&pairs, &all), T);
        assert_eq!(take_compared(), 1);
    }

    /// `equals` and `not_equals` of one pair share what is remembered, and
    /// still give opposite answers.
    #[test]
    fn equals_and_not_equals_of_one_pair_are_opposite() {
        let eq = || when("x", equals("${y}"));
        let ne = || when("x", not_equals("${y}"));
        for (y, want) in [(int(1), T), (int(2), F)] {
            let pairs = [("x", int(1)), ("y", y)];
            take_compared();
            let both = Condition::All(vec![eq(), not(ne()), eq(), not(ne())]);
            assert_eq!(judge(&pairs, &both), want);
            let both = Condition::All(vec![not(eq()), ne(), not(eq()), ne()]);
            assert_eq!(judge(&pairs, &both), want.map(|answer| !answer));
            // Once in each `when`: nothing is remembered between them.
            assert_eq!(take_compared(), 2);
        }
    }

    /// A pair that can't be judged, for a NaN, fails `equals` and
    /// `not_equals` each time it is named.
    #[test]
    fn a_remembered_nan_fails_both() {
        let pairs = [
            ("x", list(vec![float(f64::NAN)])),
            ("y", list(vec![int(1)])),
        ];
        let eq = || when("x", equals("${y}"));
        let ne = || when("x", not_equals("${y}"));
        take_compared();
        let any = Condition::Any(vec![eq(), ne(), eq(), ne()]);
        assert_eq!(judge(&pairs, &any), F);
        assert_eq!(take_compared(), 1);
    }

    /// A comparison of another variable, or with another value or text, is
    /// computed for itself, and so is each one of a value made anew.
    #[test]
    fn different_comparisons_are_each_computed() {
        let pairs = [
            ("x", s("ab")),
            ("z", s("ab")),
            ("y", s("ab")),
            ("w", s("ab")),
            ("one", int(1)),
        ];
        let all = Condition::All(vec![
            when("x", equals("${y}")),
            when("z", equals("${y}")),
            when("x", equals("${w}")),
            when("x", has("a")),
            when("z", has("a")),
            when("x", has("b")),
            when("vu.id", equals("${one}")),
            when("vu.id", equals("${one}")),
        ]);
        take_compared();
        assert_eq!(judge(&pairs, &all), T);
        assert_eq!(take_compared(), 8);
    }

    /// A remembered answer decides an `all` or `any` where a computed one
    /// would, so neither reads further or stops sooner.
    #[test]
    fn a_remembered_answer_stops_all_and_any_where_a_new_one_would() {
        let eq = || when("x", equals("${y}"));
        let ne = || when("x", not_equals("${y}"));
        let u = || when("none", equals("a"));
        let pairs = two_lists();
        let cases = [
            (Condition::All(vec![eq(), eq(), u()]), U),
            (Condition::All(vec![eq(), ne(), ne(), u()]), F),
            (Condition::Any(vec![ne(), ne(), u()]), U),
            (Condition::Any(vec![ne(), eq(), u()]), T),
        ];
        for (index, (condition, want)) in cases.into_iter().enumerate() {
            assert_eq!(judge(&pairs, &condition), want, "case {index}");
        }
    }
}
