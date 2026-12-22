//! The categories a request step can fail in.

use std::fmt;

/// Why a step failed. The labels are stable: they become metric dimensions
/// and JSON values later, so a category may be added but never renamed or
/// removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StepFailure {
    /// A `${...}` or a `when`'s `var` reads a name that has no value. A value
    /// with no text form, such as `null` used as text, fails the same way,
    /// and so does a value too deep to send: one nested past
    /// [`MAX_JSON_DEPTH`](crate::protocol::MAX_JSON_DEPTH) levels, which only
    /// a library caller can set, or one that would nest a `json` body past
    /// that many levels where it is placed. In a check's or a `when`'s
    /// `equals` or `not_equals`, so does a whole `${...}` whose value is
    /// nested past that many levels or holds a number that isn't finite.
    /// So does a step whose request and checks together would fill in more
    /// than [`MAX_FILLED_SIZE`](crate::plan::MAX_FILLED_SIZE) from their
    /// templates. Nothing is sent.
    ///
    /// In a `when`, only `exists` can judge a `var` with no value: any other
    /// comparison of one fails this way, and so does a comparison whose
    /// `equals`, `not_equals` or `contains` value can't be filled, or a
    /// `when` that would fill in more than `MAX_FILLED_SIZE`, a budget of its
    /// own. The step an iteration's or a hook run's ending names is then the
    /// `if`.
    UnsetVariable,
    /// The step's last attempt ended without a complete response.
    NoResponse,
    /// The status isn't one `expect.status` allows.
    Status,
    /// The body doesn't contain the expected text, or it was kept still
    /// compressed, so it can't be searched. A cut body that doesn't hold the
    /// text in the part kept is `truncated` instead.
    BodyContains,
    /// A JSON check failed: the body isn't JSON, the value is missing, or the
    /// comparison doesn't hold. A body kept still compressed isn't JSON, so
    /// it fails every JSON check here. A cut body is `truncated` instead.
    Json,
    /// A check or an extraction needed part of the body that was cut at
    /// `max_response_size`.
    Truncated,
    /// An extraction found no value, or found one too large to keep, or one
    /// that can't be kept: a header that isn't UTF-8, a body that isn't
    /// JSON, or a number that can't be held exactly.
    Extract,
    /// A limit cut the step short, or ended the iteration or hook run.
    Deadline,
}

impl StepFailure {
    /// Every category, in label order.
    pub const ALL: [StepFailure; 8] = [
        StepFailure::UnsetVariable,
        StepFailure::NoResponse,
        StepFailure::Status,
        StepFailure::BodyContains,
        StepFailure::Json,
        StepFailure::Truncated,
        StepFailure::Extract,
        StepFailure::Deadline,
    ];

    /// The category's stable snake_case label.
    pub fn label(self) -> &'static str {
        match self {
            StepFailure::UnsetVariable => "unset_variable",
            StepFailure::NoResponse => "no_response",
            StepFailure::Status => "status",
            StepFailure::BodyContains => "body_contains",
            StepFailure::Json => "json",
            StepFailure::Truncated => "truncated",
            StepFailure::Extract => "extract",
            StepFailure::Deadline => "deadline",
        }
    }
}

impl fmt::Display for StepFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}
