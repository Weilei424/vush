//! The scenario runner's public pieces.

use vush_core::runner::StepFailure;

#[test]
fn step_failure_labels_are_stable() {
    assert_eq!(
        StepFailure::ALL.map(StepFailure::label),
        [
            "unset_variable",
            "no_response",
            "status",
            "body_contains",
            "json",
            "truncated",
            "extract",
            "deadline",
        ]
    );
    for failure in StepFailure::ALL {
        assert_eq!(failure.to_string(), failure.label());
    }
}
