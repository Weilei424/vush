//! Taking the values of a step's `extract` out of its response.

use std::vec::IntoIter;

use crate::plan::{ExtractSource, Extraction, JsonPath};
use crate::protocol::JsonValue;
use crate::protocol::http::HttpResponse;

use super::check::distinct;
use super::failure::StepFailure;
use super::read::{Found, NotJson, Want, read};

/// The value each of `extractions` takes from `response`, in their order, or
/// why the first one that failed did. `limit` is the run's
/// `max_variable_size`, the scenario's or, in a file hook, the file's: the
/// most bytes a value may have, as the response sent it.
///
/// `read` holds what each `json_path` found, in their order, when the step's
/// checks already read the body for them with [`Want::Keep`] of `limit`.
/// With `None`, the body is read once for every `json_path`, when the first
/// one's turn comes, so a header that fails before it spares the read.
pub(super) fn extract(
    extractions: &[Extraction],
    response: &HttpResponse,
    limit: u64,
    read: Option<Vec<Found>>,
) -> Result<Vec<JsonValue>, StepFailure> {
    let mut from_json: Option<IntoIter<Found>> = read.map(Vec::into_iter);
    extractions
        .iter()
        .map(|extraction| match &extraction.source {
            ExtractSource::Header(name) => header(name, response, limit),
            ExtractSource::JsonPath(_) => {
                let found = match &mut from_json {
                    Some(found) => found,
                    None => from_json.insert(json(extractions, response, limit)?.into_iter()),
                };
                match found
                    .next()
                    .expect("read gives one result for each json_path")
                {
                    Found::Value(value) => Ok(value),
                    Found::Missing | Found::TooLarge | Found::Unkeepable => {
                        Err(StepFailure::Extract)
                    }
                    Found::List | Found::Object => {
                        unreachable!("an extraction's path is read with `Want::Keep`")
                    }
                }
            }
        })
        .collect()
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
) -> Result<Vec<Found>, StepFailure> {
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
    Ok(hand_out(found, &places))
}

/// The result of `found` at each of `places`, in their order. Where a place
/// repeats, its last use takes the result and each one before it gets a clone,
/// which `max_variable_size` bounds, since an extraction's result is read with
/// that limit. Counting each place's uses first keeps this linear in the
/// number of `places`.
pub(super) fn hand_out(mut found: Vec<Found>, places: &[usize]) -> Vec<Found> {
    let mut uses = vec![0_usize; found.len()];
    for &at in places {
        uses[at] += 1;
    }
    places
        .iter()
        .map(|&at| {
            uses[at] -= 1;
            if uses[at] > 0 {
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
/// a string. An empty value is a value. It fails as `extract` when there is
/// no such header, or the first one isn't UTF-8 or is longer than `limit`
/// bytes. A later header of the same name is never read.
fn header(name: &str, response: &HttpResponse, limit: u64) -> Result<JsonValue, StepFailure> {
    response
        .headers
        .iter()
        .find(|(found, _)| found.eq_ignore_ascii_case(name))
        .filter(|(_, value)| value.len() as u64 <= limit)
        .and_then(|(_, value)| std::str::from_utf8(value).ok())
        .map(|text| JsonValue::String(text.to_owned()))
        .ok_or(StepFailure::Extract)
}
