//! Judging a step's response past its status: its body checks, then its
//! `extract`.

use crate::plan::{Extraction, JsonPath};
use crate::protocol::JsonValue;
use crate::protocol::http::HttpResponse;

use super::compare::{Expected, Seen, holds};
use super::extract::extract;
use super::failure::StepFailure;
use super::read::{Found, NotJson, read};

/// A step's `expect` past its status, with its references filled in before
/// the request is sent. It holds values from variables, so it has no
/// `Debug`.
pub(super) struct Checks<'s> {
    /// The text the body must contain.
    pub(super) body_contains: Option<String>,
    /// Each `expect.json` check, in order: the path it reads in the body,
    /// and what it expects there.
    pub(super) json: Vec<(&'s JsonPath, Expected)>,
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
/// failure: nothing after a failed check runs. `limit` is the scenario's
/// `max_variable_size`.
pub(super) fn judge(
    response: &HttpResponse,
    checks: &Checks<'_>,
    extractions: &[Extraction],
    limit: u64,
) -> Result<Vec<JsonValue>, StepFailure> {
    if let Some(text) = &checks.body_contains {
        body_contains(response, text.as_bytes())?;
    }
    if !checks.json.is_empty() {
        json(response, &checks.json)?;
    }
    extract(extractions, response, limit)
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
fn json(response: &HttpResponse, checks: &[(&JsonPath, Expected)]) -> Result<(), StepFailure> {
    if response.truncated {
        return Err(StepFailure::Truncated);
    }
    if response.encoded {
        return Err(StepFailure::Json);
    }
    let paths: Vec<&JsonPath> = checks.iter().map(|(path, _)| *path).collect();
    // A check keeps nothing past this call, so it has no size limit of its
    // own. What the reader copies, the body's size bounds.
    let found = read(&response.body, &paths, u64::MAX).map_err(|NotJson| StepFailure::Json)?;
    let all = checks
        .iter()
        .zip(&found)
        .all(|((_, expected), found)| holds(seen(found, expected), expected));
    if all { Ok(()) } else { Err(StepFailure::Json) }
}

/// What a check that expects `expected` sees in `found`. A list or object
/// is given in full only to a check that compares one in full.
fn seen<'v>(found: &'v Found, expected: &Expected) -> Seen<'v> {
    match found {
        Found::Missing => Seen::Missing,
        Found::TooLarge | Found::Unkeepable => Seen::Unheld,
        Found::Value(value) => match value {
            JsonValue::Array(_) | JsonValue::Object(_) if expected.wants_whole() => {
                Seen::Value(value)
            }
            JsonValue::Array(_) => Seen::List,
            JsonValue::Object(_) => Seen::Object,
            _ => Seen::Value(value),
        },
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
    use super::*;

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
