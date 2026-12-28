//! Taking the values of a step's `extract` out of its response.

use crate::plan::{ExtractSource, Extraction, JsonPath};
use crate::protocol::JsonValue;
use crate::protocol::http::HttpResponse;

use super::check::distinct;
use super::failure::StepFailure;
use super::inputs::Slot;
use super::read::{Found, NotJson, Want, read};

/// What a step's `json_path`s found in the body.
pub(super) struct JsonFound {
    /// Each distinct result of the read.
    pub(super) found: Vec<Found>,
    /// For each `json_path`, in the extractions' order, the place of its
    /// result in `found`.
    pub(super) places: Vec<usize>,
}

/// The value each of `extractions` takes from `response`, in their order, or
/// why the first one that failed did. `limit` is the run's
/// `max_variable_size`, the scenario's or, in a file hook, the file's: the
/// most bytes a value may have, as the response sent it.
///
/// A header gives a string. A `json_path` gives a string, number, boolean
/// or `null` as a value, and a list or object as its text, as the response
/// spelled it with no whitespace between its tokens, which is never longer
/// than what `limit` counted.
///
/// Every extraction is judged before any value is copied or any header string
/// is built, so one that fails copies nothing.
///
/// `read` holds what each `json_path` found, when the step's checks already
/// read the body for them with [`Want::Keep`] of `limit`. With `None`, the
/// body is read once for every `json_path`, when the first one's turn comes,
/// so a header that fails before it spares the read.
pub(super) fn extract(
    extractions: &[Extraction],
    response: &HttpResponse,
    limit: u64,
    mut read: Option<JsonFound>,
) -> Result<Vec<Slot>, StepFailure> {
    let mut headers = Vec::new();
    let mut judged = 0;
    for extraction in extractions {
        match &extraction.source {
            ExtractSource::Header(name) => headers.push(header(name, response, limit)?),
            ExtractSource::JsonPath(_) => {
                let read = match &mut read {
                    Some(read) => read,
                    None => read.insert(json(extractions, response, limit)?),
                };
                match read.found[read.places[judged]] {
                    Found::Value(_) | Found::Text(_) => judged += 1,
                    Found::Missing | Found::TooLarge | Found::Unkeepable => {
                        return Err(StepFailure::Extract);
                    }
                    Found::List | Found::Object => {
                        unreachable!("an extraction's path is read with `Want::Keep`")
                    }
                }
            }
        }
    }
    let mut headers = headers.into_iter();
    let mut from_json = read
        .map(|read| hand_out(read.found, &read.places))
        .unwrap_or_default()
        .into_iter();
    Ok(extractions
        .iter()
        .map(|extraction| match &extraction.source {
            ExtractSource::Header(_) => {
                let text = headers.next().expect("each header was judged");
                Slot::Scalar(JsonValue::String(text.to_owned()))
            }
            ExtractSource::JsonPath(_) => match from_json.next() {
                Some(Found::Value(value)) => Slot::Scalar(value),
                Some(Found::Text(text)) => Slot::Text(text),
                _ => unreachable!("each json_path's result was judged a value"),
            },
        })
        .collect())
}

/// What each `json_path` of `extractions` finds in the body, in their order.
/// Extractions of one path share one result. It fails as `truncated` when the
/// body was cut, even if every value came before the cut, and as `extract`
/// when the body is still encoded or isn't JSON. An encoded body isn't JSON,
/// even when its bytes would parse as JSON.
fn json(
    extractions: &[Extraction],
    response: &HttpResponse,
    limit: u64,
) -> Result<JsonFound, StepFailure> {
    if response.truncated {
        return Err(StepFailure::Truncated);
    }
    if response.encoded {
        return Err(StepFailure::Extract);
    }
    let wants: Vec<(&JsonPath, Want)> = json_paths(extractions)
        .map(|path| (path, Want::Keep(limit)))
        .collect();
    let (pairs, places) = distinct(&wants);
    let found = read(&response.body, &pairs).map_err(|NotJson| StepFailure::Extract)?;
    Ok(JsonFound { found, places })
}

#[cfg(test)]
thread_local! {
    /// The results [`hand_out`] has cloned on this thread.
    static COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The results [`hand_out`] has cloned on this thread since the last call.
#[cfg(test)]
pub(super) fn take_copies() -> usize {
    COPIES.with(|copies| copies.replace(0))
}

/// The result of `found` at each of `places`, in their order. Where a place
/// repeats, its last use takes the result and each one before it gets a clone,
/// which `max_variable_size` bounds, since an extraction's result is read with
/// that limit. Counting each place's uses first keeps this linear in the
/// number of `places`.
fn hand_out(mut found: Vec<Found>, places: &[usize]) -> Vec<Found> {
    let mut uses = vec![0_usize; found.len()];
    for &at in places {
        uses[at] += 1;
    }
    places
        .iter()
        .map(|&at| {
            uses[at] -= 1;
            if uses[at] > 0 {
                #[cfg(test)]
                COPIES.with(|copies| copies.set(copies.get() + 1));
                found[at].clone()
            } else {
                std::mem::replace(&mut found[at], Found::Missing)
            }
        })
        .collect()
}

/// The path of each of `extractions` that reads the body, in their order.
pub(super) fn json_paths(extractions: &[Extraction]) -> impl Iterator<Item = &JsonPath> {
    extractions
        .iter()
        .filter_map(|extraction| match &extraction.source {
            ExtractSource::JsonPath(path) => Some(path),
            ExtractSource::Header(_) => None,
        })
}

/// The value of the first header named `name`, in any ASCII letter case, as
/// text. An empty value is a value. It fails as `extract` when there is
/// no such header, or the first one isn't UTF-8 or is longer than `limit`
/// bytes. A later header of the same name is never read.
fn header<'r>(name: &str, response: &'r HttpResponse, limit: u64) -> Result<&'r str, StepFailure> {
    response
        .headers
        .iter()
        .find(|(found, _)| found.eq_ignore_ascii_case(name))
        .filter(|(_, value)| value.len() as u64 <= limit)
        .and_then(|(_, value)| std::str::from_utf8(value).ok())
        .ok_or(StepFailure::Extract)
}
