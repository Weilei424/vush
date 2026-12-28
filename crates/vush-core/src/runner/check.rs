//! Judging a step's response past its status: its body checks, then its
//! `extract`.

use std::collections::HashMap;

use crate::plan::{Extraction, JsonPath};
use crate::protocol::http::HttpResponse;

use super::compare::{Expected, Judged, Seen};
use super::extract::{JsonFound, extract, json_paths};
use super::failure::StepFailure;
use super::inputs::Slot;
use super::read::{Found, NotJson, Want, read};

/// A step's `expect` past its status, with its references filled in before
/// the request is sent. It holds values from variables, so it has no
/// `Debug`. It borrows the step's paths, and the stored values a whole
/// `"${x}"` in `equals` or `not_equals` names, for `'s`.
pub(super) struct Checks<'s> {
    /// The text the body must contain.
    pub(super) body_contains: Option<String>,
    /// Each `expect.json` check, in order: the path it reads in the body,
    /// and what it expects there.
    pub(super) json: Vec<(&'s JsonPath, Expected<'s>)>,
}

impl Checks<'_> {
    /// Whether there is nothing to check past the status.
    pub(super) fn is_empty(&self) -> bool {
        self.body_contains.is_none() && self.json.is_empty()
    }
}

/// Judges `response`, whose status passed, by `checks`: `body_contains`
/// first, then each JSON check in order. Then it takes the values of
/// `extractions` from it. It gives those values, in order, or the first
/// failure: nothing after a failed check runs. `limit` is the run's
/// `max_variable_size`: the scenario's, or the file's in a file hook.
///
/// A step with a JSON check reads its body once, when the first JSON
/// check's turn comes, for its checks and its extractions together. One
/// with none leaves the reading to [`extract`].
pub(super) fn judge(
    response: &HttpResponse,
    checks: &Checks<'_>,
    extractions: &[Extraction],
    limit: u64,
) -> Result<Vec<Slot>, StepFailure> {
    if let Some(text) = &checks.body_contains {
        body_contains(response, text)?;
    }
    let read = if checks.json.is_empty() {
        None
    } else {
        Some(json(response, &checks.json, extractions, limit)?)
    };
    extract(extractions, response, limit, read)
}

/// Passes when `response`'s body holds `text`, and fails as
/// `body_contains` otherwise. A body still compressed can't be searched: it
/// fails as `body_contains`, or as `truncated` when it was also cut. A cut
/// body passes when the text is in the part kept, and fails as `truncated`
/// otherwise, since the rest might have held it.
fn body_contains(response: &HttpResponse, text: &str) -> Result<(), StepFailure> {
    match (response.encoded, response.truncated) {
        (true, true) => Err(StepFailure::Truncated),
        (true, false) => Err(StepFailure::BodyContains),
        (false, _) if contains(&response.body, text) => Ok(()),
        (false, true) => Err(StepFailure::Truncated),
        (false, false) => Err(StepFailure::BodyContains),
    }
}

/// Passes when every one of `checks` holds in `response`'s JSON body, and
/// fails as `json` at the first that doesn't. A cut body fails them all as
/// `truncated`, even when every value came before the cut, since the part
/// cut off could change the answer. A body still compressed isn't JSON,
/// even when its bytes would parse as JSON, so it fails as `json`, and so
/// does any other body that isn't JSON, even for `exists: false`.
///
/// It reads the body once, for `checks` and for each `json_path` of
/// `extractions`, and gives what those paths found, for [`extract`], which
/// copies none of it until every extraction has passed. Checks that want the
/// same of one path share one result, and so do extractions of one path.
/// Checks that repeat one comparison of a result share its answer (see
/// [`Judged`]). A check keeps nothing past this call, so it
/// copies a null, boolean, number or string whatever its size, but of a list
/// or object only the kind. Only a check that compares a list or object in
/// full gets a copy, when its text fits `limit`, and fails as `json`
/// otherwise.
fn json(
    response: &HttpResponse,
    checks: &[(&JsonPath, Expected<'_>)],
    extractions: &[Extraction],
    limit: u64,
) -> Result<JsonFound, StepFailure> {
    if response.truncated {
        return Err(StepFailure::Truncated);
    }
    if response.encoded {
        return Err(StepFailure::Json);
    }
    let wants: Vec<(&JsonPath, Want)> = checks
        .iter()
        .map(|(path, expected)| {
            let want = if expected.wants_whole() {
                Want::Whole(limit)
            } else {
                Want::Look
            };
            (*path, want)
        })
        .chain(json_paths(extractions).map(|path| (path, Want::Keep(limit))))
        .collect();
    let (pairs, places) = distinct(&wants);
    let found = read(&response.body, &pairs).map_err(|NotJson| StepFailure::Json)?;
    let (judged, taken) = places.split_at(checks.len());
    // A result's place among them stands for its value.
    let mut answers = Judged::default();
    let all = checks
        .iter()
        .zip(judged)
        .all(|((_, expected), &at)| answers.holds(Some(at), seen(&found[at]), expected));
    if all {
        let places = taken.to_vec();
        Ok(JsonFound { found, places })
    } else {
        Err(StepFailure::Json)
    }
}

/// Each distinct pair of `wants` once, in the order first seen, and for each
/// of `wants` the place of its pair among them. A map from each pair to its
/// place keeps this linear in the number of `wants`, however many differ.
pub(super) fn distinct<'p>(
    wants: &[(&'p JsonPath, Want)],
) -> (Vec<(&'p JsonPath, Want)>, Vec<usize>) {
    let mut pairs = Vec::new();
    let mut seen = HashMap::new();
    let places = wants
        .iter()
        .map(|&want| {
            *seen.entry(want).or_insert_with(|| {
                pairs.push(want);
                pairs.len() - 1
            })
        })
        .collect();
    (pairs, places)
}

/// What a check sees in `found`.
fn seen(found: &Found) -> Seen<'_> {
    match found {
        Found::Missing => Seen::Missing,
        Found::Value(value) => Seen::Value(value),
        Found::List => Seen::List,
        Found::Object => Seen::Object,
        Found::TooLarge | Found::Unkeepable => Seen::Unheld,
        Found::Text(_) => unreachable!("a check's path is never read with `Want::Keep`"),
    }
}

/// Whether `body` holds `text` anywhere. An empty text is in every body.
///
/// `text` is valid UTF-8, so it can't match across a byte that isn't: each
/// stretch of the body that is valid UTF-8 is searched by itself, with the
/// standard `str` search. Its time is linear in the two lengths together, and
/// it keeps a fixed amount of memory, however long `text` is.
fn contains(body: &[u8], text: &str) -> bool {
    text.is_empty() || body.utf8_chunks().any(|chunk| chunk.valid().contains(text))
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::super::compare::take_compared;
    use super::super::extract::take_copies;
    use super::super::read::{built, reads};
    use super::super::render::Got;
    use super::*;
    use crate::plan::{ExtractSource, JsonNumber};
    use crate::protocol::http::WireVersion;
    use crate::protocol::{JsonText, JsonValue};

    /// `value` as an extraction keeps it: a list or object as its text.
    fn kept(value: &JsonValue) -> Slot {
        match value {
            JsonValue::Array(_) | JsonValue::Object(_) => {
                Slot::Text(JsonText::from_value(value).unwrap())
            }
            scalar => Slot::Scalar(scalar.clone()),
        }
    }

    /// A whole `200` whose body is `body`, with no header.
    fn response(body: &str) -> HttpResponse {
        HttpResponse {
            status: 200,
            version: WireVersion::Http11,
            headers: vec![],
            body: body.as_bytes().to_vec(),
            truncated: false,
            encoded: false,
        }
    }

    fn extraction(var: &str, source: ExtractSource) -> Extraction {
        Extraction {
            var: var.to_owned(),
            source,
        }
    }

    #[test]
    fn checks_and_extractions_share_one_read() {
        let a: JsonPath = "$.a".parse().unwrap();
        let seven = JsonValue::Number(JsonNumber::Int(7));
        let response = response(r#"{"a":7}"#);
        // What `judge` gives, and how many times it read the body.
        let counted = |checks: &Checks<'_>, extractions: &[Extraction]| {
            let before = reads();
            let judged = judge(&response, checks, extractions, 64);
            (judged, reads() - before)
        };
        let checking = |expected| Checks {
            body_contains: None,
            json: vec![(&a, expected)],
        };
        let from_a = extraction("v", ExtractSource::JsonPath(a.clone()));
        let header = extraction("h", ExtractSource::Header("x".to_owned()));

        // A JSON check and a JSON extraction on one path.
        let passes = checking(Expected::Equals(Got::Value(Cow::Borrowed(&seven))));
        let extractions = [from_a.clone()];
        let judged = counted(&passes, &extractions);
        assert_eq!(judged, (Ok(vec![kept(&seven)]), 1));
        let fails = checking(Expected::Equals(Got::Value(Cow::Owned(JsonValue::Null))));
        let judged = counted(&fails, &extractions);
        assert_eq!(judged, (Err(StepFailure::Json), 1));
        // The check reads for the extraction after a header that fails.
        let extractions = [header.clone(), from_a.clone()];
        let judged = counted(&passes, &extractions);
        assert_eq!(judged, (Err(StepFailure::Extract), 1));

        // Only JSON extractions.
        let none = Checks {
            body_contains: None,
            json: vec![],
        };
        let whole = extraction("w", ExtractSource::JsonPath("$".parse().unwrap()));
        let extractions = [from_a.clone(), whole];
        let object = JsonValue::Object(vec![("a".to_owned(), seven.clone())]);
        let judged = counted(&none, &extractions);
        assert_eq!(judged, (Ok(vec![kept(&seven), kept(&object)]), 1));

        // A header extraction that fails before any JSON path, with no JSON
        // check, spares the read.
        let extractions = [header, from_a];
        assert_eq!(counted(&none, &extractions), (Err(StepFailure::Extract), 0));
    }

    #[test]
    fn one_path_read_by_several_checks_is_built_once() {
        let a: JsonPath = "$.a".parse().unwrap();
        let x = JsonValue::String("x".to_owned());
        let equals = || Expected::Equals(Got::Value(Cow::Borrowed(&x)));
        let checks = Checks {
            body_contains: None,
            json: vec![(&a, Expected::Exists(true)), (&a, equals()), (&a, equals())],
        };
        let extractions = [extraction("v", ExtractSource::JsonPath(a.clone()))];
        let before = built();
        let judged = judge(&response(r#"{"a":"x"}"#), &checks, &extractions, 64);
        assert_eq!(judged, Ok(vec![kept(&x)]));
        // One copy for the checks to look at, and one to keep.
        assert_eq!(built() - before, 2);
    }

    #[test]
    fn each_check_is_judged_by_its_own_paths_value() {
        let a: JsonPath = "$.a".parse().unwrap();
        let b: JsonPath = "$.b".parse().unwrap();
        let number = |n| JsonValue::Number(JsonNumber::Int(n));
        let (one, two) = (number(1), number(2));
        // Each check holds only for its own path's value.
        let checks = Checks {
            body_contains: None,
            json: vec![
                (&a, Expected::Equals(Got::Value(Cow::Borrowed(&one)))),
                (&b, Expected::Equals(Got::Value(Cow::Borrowed(&two)))),
                (&a, Expected::Lt(JsonNumber::Int(2))),
            ],
        };
        let before = built();
        let judged = judge(&response(r#"{"a":1,"b":2}"#), &checks, &[], 64);
        assert_eq!(judged, Ok(vec![]));
        assert_eq!(built() - before, 2);
    }

    #[test]
    fn each_extraction_gets_its_own_paths_value() {
        let a: JsonPath = "$.a".parse().unwrap();
        let b: JsonPath = "$.b".parse().unwrap();
        let x = JsonValue::String("x".to_owned());
        let y = JsonValue::String("y".to_owned());
        let extractions = [
            extraction("p", ExtractSource::JsonPath(a.clone())),
            extraction("q", ExtractSource::JsonPath(b)),
            extraction("r", ExtractSource::JsonPath(a.clone())),
        ];
        // With no JSON check `extract` reads, and with one `json` does.
        for json in [vec![], vec![(&a, Expected::Exists(true))]] {
            let checks = Checks {
                body_contains: None,
                json,
            };
            let response = response(r#"{"a":"x","b":"y"}"#);
            let judged = judge(&response, &checks, &extractions, 64);
            assert_eq!(judged, Ok(vec![kept(&x), kept(&y), kept(&x)]));
        }
    }

    /// A check that only looks and one that compares in full want different
    /// things of a path, so neither takes the other's result.
    #[test]
    fn a_look_and_a_full_comparison_of_one_path_stay_separate() {
        let a: JsonPath = "$.a".parse().unwrap();
        let list = JsonValue::Array(vec![JsonValue::String("x".to_owned())]);
        // A string is copied for each of the two.
        let checks = Checks {
            body_contains: None,
            json: vec![
                (&a, Expected::Exists(true)),
                (&a, Expected::NotEquals(Got::Value(Cow::Borrowed(&list)))),
            ],
        };
        let before = built();
        let judged = judge(&response(r#"{"a":"x"}"#), &checks, &[], 64);
        assert_eq!(judged, Ok(vec![]));
        assert_eq!(built() - before, 2);
        // A list is copied only for the comparison, which needs all of it.
        let checks = Checks {
            body_contains: None,
            json: vec![
                (&a, Expected::Exists(true)),
                (&a, Expected::Equals(Got::Value(Cow::Borrowed(&list)))),
            ],
        };
        let before = built();
        let judged = judge(&response(r#"{"a":["x"]}"#), &checks, &[], 64);
        assert_eq!(judged, Ok(vec![]));
        assert_eq!(built() - before, 1);
    }

    #[test]
    fn two_extractions_of_one_path_both_get_the_value() {
        let a: JsonPath = "$.a".parse().unwrap();
        let x = JsonValue::String("x".to_owned());
        let extractions = [
            extraction("p", ExtractSource::JsonPath(a.clone())),
            extraction("q", ExtractSource::JsonPath(a.clone())),
        ];
        // With no JSON check `extract` reads, and with one `json` does.
        for json in [vec![], vec![(&a, Expected::Exists(true))]] {
            let copies = 1 + json.len();
            let checks = Checks {
                body_contains: None,
                json,
            };
            let before = built();
            let judged = judge(&response(r#"{"a":"x"}"#), &checks, &extractions, 64);
            assert_eq!(judged, Ok(vec![kept(&x), kept(&x)]));
            assert_eq!(built() - before, copies);
        }
    }

    /// Many checks and extractions on distinct paths, some of them repeated,
    /// each get their own path's value, in order. The body groups its values,
    /// so that the read itself stays quick with this many paths.
    #[test]
    fn a_large_list_of_paths_gets_each_paths_own_value() {
        const GROUPS: i64 = 200;
        const SIZE: i64 = 100;
        const PATHS: i64 = GROUPS * SIZE;
        let paths: Vec<JsonPath> = (0..PATHS)
            .map(|i| format!("$.g{}.k{}", i / SIZE, i % SIZE).parse().unwrap())
            .collect();
        let groups: Vec<String> = (0..GROUPS)
            .map(|group| {
                let members: Vec<String> = (0..SIZE)
                    .map(|key| format!(r#""k{key}":{}"#, group * SIZE + key))
                    .collect();
                format!(r#""g{group}":{{{}}}"#, members.join(","))
            })
            .collect();
        let response = response(&format!("{{{}}}", groups.join(",")));
        // Every path once, then every seventh again, from the last back.
        let order: Vec<i64> = (0..PATHS).chain((0..PATHS).rev().step_by(7)).collect();
        let number = |i| JsonValue::Number(JsonNumber::Int(i));
        let extractions: Vec<Extraction> = order
            .iter()
            .map(|&i| {
                let path = paths[i as usize].clone();
                extraction(&format!("v{i}"), ExtractSource::JsonPath(path))
            })
            .collect();
        let values: Vec<Slot> = order.iter().map(|&i| kept(&number(i))).collect();
        let each_equals = || {
            order
                .iter()
                .map(|&i| {
                    let expected = Expected::Equals(Got::Value(Cow::Owned(number(i))));
                    (&paths[i as usize], expected)
                })
                .collect()
        };
        // With no JSON check `extract` reads, and with one `json` does, where
        // a path's checks want their own copy of its value.
        for (json, copies) in [(vec![], 1), (each_equals(), 2)] {
            let checks = Checks {
                body_contains: None,
                json,
            };
            let before = built();
            let judged = judge(&response, &checks, &extractions, 64);
            assert_eq!(judged.as_ref(), Ok(&values));
            assert_eq!(built() - before, copies * PATHS as usize);
        }
    }

    #[test]
    fn body_contains_finds_text_around_invalid_bytes() {
        assert!(contains(b"\xffab\xfe", "ab"));
        assert!(contains(b"ab\xff", "ab"));
        assert!(!contains(b"\xff\xfe", "a"));
    }

    #[test]
    fn a_text_across_an_invalid_byte_doesnt_match() {
        assert!(!contains(b"a\xffb", "ab"));
    }

    #[test]
    fn a_replacement_char_never_matches_an_invalid_byte() {
        assert!(!contains(b"a\xffb", "a\u{fffd}b"));
    }

    #[test]
    fn contains_is_linear() {
        let mut body = vec![b'a'; 1 << 20];
        let mut text = "a".repeat(64 << 10);
        text.push('b');
        assert!(!contains(&body, &text));
        *body.last_mut().unwrap() = b'b';
        assert!(contains(&body, &text));
        assert!(contains(b"", ""));
        assert!(!contains(b"ab", "abc"));
        assert!(contains(b"aaab", "aab"));
    }

    /// A body whose `a` is a list of 1,000 numbers, 64 extractions of it,
    /// and the value each gets.
    fn many_extractions_of_one_list() -> (HttpResponse, Vec<Extraction>, Slot) {
        let a: JsonPath = "$.a".parse().unwrap();
        let body = format!(r#"{{"a":[{}]}}"#, vec!["1"; 1_000].join(","));
        let extractions = (0..64)
            .map(|i| extraction(&format!("v{i}"), ExtractSource::JsonPath(a.clone())))
            .collect();
        let one = JsonValue::Number(JsonNumber::Int(1));
        (
            response(&body),
            extractions,
            kept(&JsonValue::Array(vec![one; 1_000])),
        )
    }

    /// A missing header, before the extractions of the body or after them,
    /// fails the step before any of their results is copied, whether the
    /// checks read the body or `extract` does.
    #[test]
    fn a_failed_extraction_copies_nothing() {
        let a: JsonPath = "$.a".parse().unwrap();
        let (response, extractions, _) = many_extractions_of_one_list();
        let missing = extraction("h", ExtractSource::Header("x".to_owned()));
        for checked in [true, false] {
            for at in [0, extractions.len()] {
                let checks = Checks {
                    body_contains: None,
                    json: if checked {
                        vec![(&a, Expected::Exists(true))]
                    } else {
                        vec![]
                    },
                };
                let mut extractions = extractions.clone();
                extractions.insert(at, missing.clone());
                take_copies();
                let judged = judge(&response, &checks, &extractions, 65_536);
                assert_eq!(judged, Err(StepFailure::Extract));
                assert_eq!(take_copies(), 0, "checked: {checked}, header at {at}");
            }
        }
    }

    /// Extractions that all pass each get the value: every one but the last
    /// gets a copy.
    #[test]
    fn extractions_of_one_path_copy_it_for_all_but_one() {
        let a: JsonPath = "$.a".parse().unwrap();
        let (response, extractions, list) = many_extractions_of_one_list();
        for json in [vec![], vec![(&a, Expected::Exists(true))]] {
            let checks = Checks {
                body_contains: None,
                json,
            };
            take_copies();
            let judged = judge(&response, &checks, &extractions, 65_536);
            assert_eq!(judged, Ok(vec![list.clone(); 64]));
            assert_eq!(take_copies(), 63);
        }
    }

    /// Checks of `expected` on `$.a`, 2,048 of them.
    fn repeated<'s>(a: &'s JsonPath, expected: impl Fn() -> Expected<'s>) -> Checks<'s> {
        Checks {
            body_contains: None,
            json: (0..2_048).map(|_| (a, expected())).collect(),
        }
    }

    /// A step's checks that repeat one comparison with a large value compute
    /// it once.
    #[test]
    fn a_repeated_comparison_is_computed_once() {
        let a: JsonPath = "$.a".parse().unwrap();
        let one = JsonValue::Number(JsonNumber::Int(1));
        let list = JsonValue::Array(vec![one; 1_000]);
        let body = format!(r#"{{"a":[{}]}}"#, vec!["1"; 1_000].join(","));
        let checks = repeated(&a, || Expected::Equals(Got::Value(Cow::Borrowed(&list))));
        take_compared();
        let judged = judge(&response(&body), &checks, &[], 65_536);
        assert_eq!(judged, Ok(vec![]));
        assert_eq!(take_compared(), 1);

        let body = format!(r#"{{"a":"{}"}}"#, "a".repeat(60_000));
        let checks = repeated(&a, || Expected::Contains("a".to_owned()));
        let judged = judge(&response(&body), &checks, &[], 65_536);
        assert_eq!(judged, Ok(vec![]));
        assert_eq!(take_compared(), 1);
    }

    /// A comparison of another path's value, or with another value or text,
    /// is computed for itself.
    #[test]
    fn different_comparisons_are_each_computed() {
        let a: JsonPath = "$.a".parse().unwrap();
        let b: JsonPath = "$.b".parse().unwrap();
        let x = JsonValue::String("xy".to_owned());
        let y = x.clone();
        let equals = |want| Expected::Equals(Got::Value(Cow::Borrowed(want)));
        let contains = |text: &str| Expected::Contains(text.to_owned());
        let checks = Checks {
            body_contains: None,
            json: vec![
                (&a, equals(&x)),
                (&b, equals(&x)),
                (&a, equals(&y)),
                (&a, contains("x")),
                (&b, contains("x")),
                (&a, contains("y")),
            ],
        };
        take_compared();
        let judged = judge(&response(r#"{"a":"xy","b":"xy"}"#), &checks, &[], 64);
        assert_eq!(judged, Ok(vec![]));
        assert_eq!(take_compared(), 6);
    }
}
