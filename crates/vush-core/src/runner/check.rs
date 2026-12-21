//! Judging a step's response past its status: its body checks, then its
//! `extract`.

use crate::plan::{Extraction, JsonPath};
use crate::protocol::JsonValue;
use crate::protocol::http::HttpResponse;

use super::compare::{Expected, Seen, holds};
use super::extract::{extract, json_paths};
use super::failure::StepFailure;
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
) -> Result<Vec<JsonValue>, StepFailure> {
    if let Some(text) = &checks.body_contains {
        body_contains(response, text.as_bytes())?;
    }
    let read = if checks.json.is_empty() {
        None
    } else {
        Some(json(response, &checks.json, extractions, limit)?)
    };
    extract(extractions, response, limit, read)
}

/// Passes when `response`'s body holds the bytes `text`, and fails as
/// `body_contains` otherwise. A body still compressed can't be searched: it
/// fails as `body_contains`, or as `truncated` when it was also cut. A cut
/// body passes when the text is in the part kept, and fails as `truncated`
/// otherwise, since the rest might have held it.
fn body_contains(response: &HttpResponse, text: &[u8]) -> Result<(), StepFailure> {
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
/// `extractions`, and gives what those paths found, in their order, for
/// [`extract`]. A check keeps nothing past this call, so it copies a null,
/// boolean, number or string whatever its size, but of a list or object
/// only the kind. Only a check that compares a list or object in full gets
/// a copy, when its text fits `limit`, and fails as `json` otherwise.
fn json(
    response: &HttpResponse,
    checks: &[(&JsonPath, Expected<'_>)],
    extractions: &[Extraction],
    limit: u64,
) -> Result<Vec<Found>, StepFailure> {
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
    let mut found = read(&response.body, &wants).map_err(|NotJson| StepFailure::Json)?;
    let taken = found.split_off(checks.len());
    let all = checks
        .iter()
        .zip(&found)
        .all(|((_, expected), found)| holds(seen(found), expected));
    if all {
        Ok(taken)
    } else {
        Err(StepFailure::Json)
    }
}

/// What a check sees in `found`.
fn seen(found: &Found) -> Seen<'_> {
    match found {
        Found::Missing => Seen::Missing,
        Found::Value(value) => Seen::Value(value),
        Found::List => Seen::List,
        Found::Object => Seen::Object,
        Found::TooLarge | Found::Unkeepable => Seen::Unheld,
    }
}

/// Whether `body` holds the bytes `text` anywhere. An empty text is in every
/// body. It is the Knuth–Morris–Pratt search, so its time is linear in the
/// two lengths together, whatever the bytes, and it stores one number for
/// each byte of `text`.
fn contains(body: &[u8], text: &[u8]) -> bool {
    if text.is_empty() {
        return true;
    }
    if text.len() > body.len() {
        return false;
    }
    // Entry `i` is the length of the longest proper prefix of `text[..=i]`
    // that is also its suffix: where a match resumes after a mismatch.
    let mut resume = vec![0; text.len()];
    let mut matched = 0;
    for (i, &byte) in text.iter().enumerate().skip(1) {
        while matched > 0 && byte != text[matched] {
            matched = resume[matched - 1];
        }
        if byte == text[matched] {
            matched += 1;
        }
        resume[i] = matched;
    }
    let mut matched = 0;
    for &byte in body {
        while matched > 0 && byte != text[matched] {
            matched = resume[matched - 1];
        }
        if byte == text[matched] {
            matched += 1;
            if matched == text.len() {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::super::read::reads;
    use super::*;
    use crate::plan::{ExtractSource, JsonNumber};
    use crate::protocol::http::WireVersion;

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
        let passes = checking(Expected::Equals(Cow::Borrowed(&seven)));
        let extractions = [from_a.clone()];
        let judged = counted(&passes, &extractions);
        assert_eq!(judged, (Ok(vec![seven.clone()]), 1));
        let fails = checking(Expected::Equals(Cow::Owned(JsonValue::Null)));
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
        assert_eq!(judged, (Ok(vec![seven, object]), 1));

        // A header extraction that fails before any JSON path, with no JSON
        // check, spares the read.
        let extractions = [header, from_a];
        assert_eq!(counted(&none, &extractions), (Err(StepFailure::Extract), 0));
    }

    #[test]
    fn contains_is_linear() {
        let mut body = vec![b'a'; 1 << 20];
        let mut text = vec![b'a'; 64 << 10];
        text.push(b'b');
        assert!(!contains(&body, &text));
        *body.last_mut().unwrap() = b'b';
        assert!(contains(&body, &text));
        assert!(contains(b"", b""));
        assert!(!contains(b"ab", b"abc"));
        assert!(contains(b"aaab", b"aab"));
    }
}
