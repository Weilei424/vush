//! Judging a step's response past its status: its body checks, then its
//! `extract`.

use crate::plan::Extraction;
use crate::protocol::JsonValue;
use crate::protocol::http::HttpResponse;

use super::extract::extract;
use super::failure::StepFailure;

/// A step's `expect` past its status, with its references filled in before
/// the request is sent. It holds values from variables, so it has no
/// `Debug`.
pub(super) struct Checks {
    /// The text the body must contain.
    pub(super) body_contains: Option<String>,
}

impl Checks {
    /// Whether there is nothing to check past the status.
    pub(super) fn is_empty(&self) -> bool {
        self.body_contains.is_none()
    }
}

/// Judges `response`, whose status passed, by `checks`, then takes the
/// values of `extractions` from it. It gives those values, in order, or the
/// first failure: nothing after a failed check runs. `limit` is the
/// scenario's `max_variable_size`.
pub(super) fn judge(
    response: &HttpResponse,
    checks: &Checks,
    extractions: &[Extraction],
    limit: u64,
) -> Result<Vec<JsonValue>, StepFailure> {
    if let Some(text) = &checks.body_contains {
        body_contains(response, text.as_bytes())?;
    }
    extract(extractions, response, limit)
}

/// Whether `response`'s body holds the bytes `text`. A body still
/// compressed can't be searched: it fails as `body_contains`, or as
/// `truncated` when it was also cut. A cut body passes when the text is in
/// the part kept, and fails as `truncated` otherwise, since the rest might
/// have held it.
fn body_contains(response: &HttpResponse, text: &[u8]) -> Result<(), StepFailure> {
    match (response.encoded, response.truncated) {
        (true, true) => Err(StepFailure::Truncated),
        (true, false) => Err(StepFailure::BodyContains),
        (false, _) if contains(&response.body, text) => Ok(()),
        (false, true) => Err(StepFailure::Truncated),
        (false, false) => Err(StepFailure::BodyContains),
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
