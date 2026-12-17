//! Taking the values of a step's `extract` out of its response.

use crate::plan::{ExtractSource, Extraction};
use crate::protocol::JsonValue;
use crate::protocol::http::HttpResponse;

use super::failure::StepFailure;

/// The value each of `extractions` takes from `response`, in their order, or
/// why the first one that failed did. `limit` is the scenario's
/// `max_variable_size`: the most bytes a value may have, as the response
/// sent it.
pub(super) fn extract(
    extractions: &[Extraction],
    response: &HttpResponse,
    limit: u64,
) -> Result<Vec<JsonValue>, StepFailure> {
    extractions
        .iter()
        .map(|extraction| match &extraction.source {
            ExtractSource::Header(name) => header(name, response, limit),
            ExtractSource::JsonPath(_) => {
                unreachable!("building a runner refuses `json_path` until it can be read")
            }
        })
        .collect()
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
