//! The typed workload plan and the value types it is built from.
//!
//! Every text form the test-file schema accepts is parsed here, with no
//! dependencies, into a typed value, so the engine never interprets text at
//! request time.

mod check;
mod error;
mod json_path;
mod load;
mod settings;
mod step;
mod template;
mod threshold;
mod value;
mod workload;

pub use error::{
    MAX_PATH_KEY_BYTES, MAX_PLAN_ERRORS, PathSegment, PlanError, PlanErrorKind, PlanPath,
    ReadPlace, VarScope,
};
pub use json_path::{JsonPath, JsonPathSegment};
pub use load::{ClosedStop, ClosedVusLoad, LoadModel, QueuePolicy, RateSchedule, Stage};
pub use settings::{
    HttpSettings, HttpVersion, MAX_COOKIES, MAX_FILLED_SIZE, MAX_REDIRECTS, MAX_RESPONSE_SIZE,
    PoolScope, ResourceLimits, TlsSettings,
};
pub use step::{
    Body, Comparison, Condition, DEFAULT_REPEAT_DEADLINE, DEFAULT_RETRY_BACKOFF, Expect,
    ExtractSource, Extraction, HttpMethod, IfStep, JsonAssertion, JsonTemplate,
    MAX_HEADER_NAME_BYTES, MAX_REQUEST_HEADERS, MAX_RETRY_ATTEMPTS, RepeatStep, RequestStep,
    RequestTarget, RetryPolicy, Scalar, StatusMatch, Step, expects_100_continue,
    has_http_scheme_prefix, is_host_and_port,
};
pub use template::{Template, TemplatePart, VarRef};
pub use threshold::{Bound, BoundOp, PercentileStat, Threshold, ThresholdCheck};
pub use value::{
    ByteSize, JsonNumber, MAX_DURATION, NumberProblem, Rate, RateUnit, Ratio, ValueError,
    parse_duration,
};
pub use workload::{PlanDraft, Scenario, StatePolicy, WorkloadPlan};
