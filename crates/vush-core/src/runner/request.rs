//! One request step: building its request, sending it with [`run_step`],
//! judging the result, and writing or clearing the variables it extracts.

use std::time::Instant;

use crate::plan::{Body, Extraction, RequestStep, RequestTarget, StatusMatch, Template};
use crate::protocol::http::{HttpBody, HttpExecutor, HttpRequest, RequestUrl};
use crate::protocol::{Outcome, StepRecord};

use super::check::{Checks, judge};
use super::compare::Expected;
use super::failure::StepFailure;
use super::inputs::{Slot, Variables};
use super::render::{self, Budget, Unset, Values, Weigh};
use super::step::{StepPolicy, StepResult, Timer, run_step};
use super::walk::{Settings, State};

/// Runs request step `step` with `settings`: builds its request from
/// `state`'s values, sends it with [`run_step`] on `executor`, `timer` and
/// `state`'s session, and judges its last attempt. It gives the step's
/// record and why it failed, if it did. The response is dropped before it
/// returns.
///
/// The whole request, and the values its checks expect, are built once,
/// before the first attempt, so a check reads the variables as they were
/// before the step. Every retry sends that same request, and the step is
/// judged once, on its last attempt's response. A whole `"${x}"` in
/// `equals` or `not_equals` borrows the stored value until then, so it is
/// never copied. When a reference in either can't be filled, the step
/// fails as `unset_variable`: nothing is sent, and there is no record. A
/// reference can't be filled when its name has no value, when text is
/// wanted and its value is `null`, which has none, or when it would nest a
/// `json` body past 128 levels.
///
/// The step has one [`Budget`] of `MAX_FILLED_SIZE` for its request and its
/// checks together, built once however many attempts it makes. A step that
/// would fill past it fails the same way, before the piece that would go
/// over is built.
///
/// A step whose status passed is then judged by its body checks, and takes
/// its `extract` values from the last attempt's response once they pass,
/// each no larger than `settings.max_variable_size`.
///
/// `deadline` is the limit the whole step keeps to, or `None` for no limit.
/// A failure of a step the limit cut short is `deadline`, whatever the
/// judging found. A step that passed stays passed.
///
/// A step that passes writes every name it extracts into `state.store`, and
/// one that fails, for any reason, clears them all there. Both happen after
/// the step's last wait, so a future dropped before it ends changes no
/// value.
pub(super) async fn run_request<E: HttpExecutor, T: Timer>(
    settings: &Settings<'_>,
    executor: &E,
    timer: &T,
    state: &mut State<'_, E::Session>,
    step: &RequestStep,
    deadline: Option<Instant>,
) -> (Option<StepRecord>, Option<StepFailure>) {
    let (session, values) = state.split();
    // The budget is a temporary, gone before any store changes.
    let Ok((request, checks)) = build(step, settings.base_url, &values, &mut Budget::new()) else {
        let failed = Err(StepFailure::UnsetVariable);
        return (None, write_or_clear(state.store, &step.extract, failed));
    };
    let policy = StepPolicy {
        timeout: step.timeout,
        redirects: settings.redirects,
        retry: step.retry.clone(),
        deadline,
    };
    let StepResult {
        record,
        response,
        cut_short,
    } = run_step(executor, timer, session, request, &policy).await;
    let taken = match (judge_status(&record, &step.expect.status), &response) {
        (Some(failure), _) => Err(failure),
        (None, _) if checks.is_empty() && step.extract.is_empty() => Ok(Vec::new()),
        (None, Some(response)) => {
            judge(response, &checks, &step.extract, settings.max_variable_size)
        }
        // A passed status with no response kept means the step dropped the
        // response for a retry and then found no time left, which only a
        // step cut short does (see `StepResult::response`). Its checks have
        // no body to judge.
        (None, None) => Err(StepFailure::Deadline),
    };
    let taken = taken.map_err(|failure| {
        if cut_short {
            StepFailure::Deadline
        } else {
            failure
        }
    });
    let failure = write_or_clear(state.store, &step.extract, taken);
    (Some(record), failure)
}

/// Ends a step that extracts `extractions`: writes the value `taken` holds
/// for each, in their order, or clears all of them when the step failed. It
/// gives why the step failed, if it did.
fn write_or_clear(
    variables: &mut Variables,
    extractions: &[Extraction],
    taken: Result<Vec<Slot>, StepFailure>,
) -> Option<StepFailure> {
    match taken {
        Ok(slots) => {
            for (extraction, slot) in extractions.iter().zip(slots) {
                variables.put(&extraction.var, slot);
            }
            None
        }
        Err(failure) => {
            for extraction in extractions {
                variables.remove(&extraction.var);
            }
            Some(failure)
        }
    }
}

/// The request `step` sends and the checks its response must pass, with
/// every reference filled in from `values`. The checks borrow `step`'s
/// paths and the stored values they compare with. `base` is the plan's
/// `base_url`, which only a `path` joins to, so a missing value in it fails
/// no other step. A `path` always has a `base`: the plan requires a
/// `base_url` for one.
///
/// Everything it fills is taken from `budget` before it is copied: the URL,
/// or the filled `base` and `path`, header names and values, a text body and
/// `body_contains` by their bytes, `query` and `form` names and values at
/// three bytes per byte, a `json` body by the bytes it writes (a stored list
/// or object by its stored text), and comparison text by its bytes. Going
/// over is `Unset`.
fn build<'a>(
    step: &'a RequestStep,
    base: Option<&Template>,
    values: &Values<'a>,
    budget: &mut Budget,
) -> Result<(HttpRequest, Checks<'a>), Unset> {
    let url = match &step.target {
        RequestTarget::Url(url) => RequestUrl::Absolute(render::url(url, values, budget)?),
        RequestTarget::Path(path) => RequestUrl::Joined {
            base: base
                .map(|base| render::url(base, values, budget))
                .transpose()?
                .unwrap_or_default(),
            path: render::path(path, values, budget)?,
        },
    };
    let body = match &step.body {
        Some(Body::Json(json)) => Some(HttpBody::Json(render::json(json, values, budget)?)),
        Some(Body::Text(text)) => Some(HttpBody::Text(render::text(
            text,
            values,
            Weigh::Bytes,
            budget,
        )?)),
        Some(Body::Form(fields)) => Some(HttpBody::Form(pairs(
            fields,
            values,
            Weigh::Tripled,
            budget,
        )?)),
        None => None,
    };
    let request = HttpRequest {
        method: step.method.clone(),
        url,
        query: pairs(&step.query, values, Weigh::Tripled, budget)?,
        headers: pairs(&step.headers, values, Weigh::Bytes, budget)?,
        body,
    };
    let checks = Checks {
        body_contains: step
            .expect
            .body_contains
            .as_ref()
            .map(|text| render::text(text, values, Weigh::Bytes, budget))
            .transpose()?,
        json: step
            .expect
            .json
            .iter()
            .map(|check| Ok((&check.path, Expected::fill(&check.op, values, budget)?)))
            .collect::<Result<_, Unset>>()?,
    };
    Ok((request, checks))
}

/// `pairs` with each value filled in from `values`. Each name, and each
/// value's pieces, count toward `budget` by `weigh`, a name before it is
/// copied.
fn pairs(
    pairs: &[(String, Template)],
    values: &Values<'_>,
    weigh: Weigh,
    budget: &mut Budget,
) -> Result<Vec<(String, String)>, Unset> {
    pairs
        .iter()
        .map(|(name, value)| {
            budget.take(weigh.of(name))?;
            Ok((name.clone(), render::text(value, values, weigh, budget)?))
        })
        .collect()
}

/// Judges a step by its last attempt's outcome: a response whose status
/// `expect` allows passes, one it doesn't allow is `status`, and anything
/// else is `no_response`. A record with no attempt is `no_response` too,
/// though [`run_step`] never makes one.
fn judge_status(record: &StepRecord, expect: &StatusMatch) -> Option<StepFailure> {
    match record.attempts().last().map(|attempt| attempt.outcome()) {
        Some(Outcome::Response { status, .. }) if allows(expect, status) => None,
        Some(Outcome::Response { .. }) => Some(StepFailure::Status),
        _ => Some(StepFailure::NoResponse),
    }
}

/// Whether `expect` allows `status`: `AnySuccess` allows 200 to 399, and
/// `OneOf` only its codes.
fn allows(expect: &StatusMatch, status: u16) -> bool {
    match expect {
        StatusMatch::AnySuccess => (200..=399).contains(&status),
        StatusMatch::OneOf(codes) => codes.contains(&status),
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::time::Duration;

    use super::*;
    use crate::plan::{Comparison, Expect, JsonAssertion, JsonNumber, JsonTemplate, Scalar};
    use crate::protocol::JsonValue;
    use crate::protocol::http::{HttpResponse, WireVersion};
    use crate::runner::inputs::{NONE, Scopes, Vu};
    use crate::runner::read::trees;

    fn tpl(text: &str) -> Template {
        text.parse().unwrap()
    }

    fn s(text: &str) -> JsonValue {
        JsonValue::String(text.to_owned())
    }

    /// A `GET` of `http://h/`, 9 bytes, changed by `change`.
    fn step(change: impl FnOnce(&mut RequestStep)) -> RequestStep {
        let mut step = RequestStep {
            name: None,
            method: "GET".parse().unwrap(),
            target: RequestTarget::Url(tpl("http://h/")),
            query: vec![],
            headers: vec![],
            body: None,
            timeout: Duration::from_secs(30),
            required: true,
            retry: None,
            expect: Expect::default(),
            extract: vec![],
        };
        change(&mut step);
        step
    }

    /// The user's variables: `x`, `a/b`, which a URL encodes as `a%2Fb`;
    /// `h`, `h`; `list`, `[1,"\""]`; and `q`, a quote and a line feed, which
    /// JSON escapes in 4 bytes.
    fn holding() -> Variables {
        let mut user = Variables::new();
        user.set("x", s("a/b")).unwrap();
        user.set("h", s("h")).unwrap();
        let list = vec![JsonValue::Number(JsonNumber::Int(1)), s("\"")];
        user.set("list", JsonValue::Array(list)).unwrap();
        user.set("q", s("\"\n")).unwrap();
        user
    }

    /// Values that read `user` as the user's variables, in user 1's first
    /// iteration, with empty scopes.
    fn values(user: &Variables) -> Values<'_> {
        Values {
            vu: Some(Vu {
                id: NonZeroU32::MIN,
                iteration: 0,
            }),
            user,
            scopes: Scopes {
                env: &NONE,
                global: &NONE,
                scenario: &NONE,
            },
        }
    }

    /// Builds `step` within a budget of `bytes`, with `base` as the plan's
    /// `base_url`, and the user's variables from [`holding`], and gives what
    /// is left of the budget.
    fn left_after(step: &RequestStep, base: Option<&str>, bytes: u64) -> Result<u64, Unset> {
        let user = holding();
        let base = base.map(tpl);
        let mut budget = Budget::of(bytes);
        build(step, base.as_ref(), &values(&user), &mut budget)?;
        Ok(budget.left())
    }

    /// Each place a step fills counts, the URL's 9 bytes included: each step
    /// builds within exactly its size, and not one byte lower.
    #[test]
    fn every_place_counts_toward_the_steps_budget() {
        let cases: [(&str, RequestStep, Option<&str>, u64); 11] = [
            (
                "url",
                step(|r| r.target = RequestTarget::Url(tpl("http://h/${x}"))),
                None,
                "http://h/a%2Fb".len() as u64,
            ),
            (
                "base plus path",
                step(|r| r.target = RequestTarget::Path(tpl("/${x}"))),
                Some("http://${h}"),
                ("http://h".len() + "/a%2Fb".len()) as u64,
            ),
            (
                "query",
                step(|r| r.query = vec![("q".to_owned(), tpl("${x}"))]),
                None,
                9 + 3 * "qa/b".len() as u64,
            ),
            (
                "header",
                step(|r| r.headers = vec![("X-A".to_owned(), tpl("${x}"))]),
                None,
                9 + "X-Aa/b".len() as u64,
            ),
            (
                "form",
                step(|r| r.body = Some(Body::Form(vec![("f".to_owned(), tpl("${x}"))]))),
                None,
                9 + 3 * "fa/b".len() as u64,
            ),
            (
                "body",
                step(|r| r.body = Some(Body::Text(tpl("<${x}>")))),
                None,
                9 + "<a/b>".len() as u64,
            ),
            (
                "json, whole",
                step(|r| {
                    let whole = JsonTemplate::String(tpl("${list}"));
                    r.body = Some(Body::Json(JsonTemplate::Array(vec![whole])));
                }),
                None,
                9 + r#"[[1,"\""]]"#.len() as u64,
            ),
            (
                "json, text",
                step(|r| r.body = Some(Body::Json(JsonTemplate::String(tpl("<${q}>"))))),
                None,
                9 + r#""<\"\n>""#.len() as u64,
            ),
            (
                "body_contains",
                step(|r| r.expect.body_contains = Some(tpl("${x}"))),
                None,
                9 + "a/b".len() as u64,
            ),
            (
                "contains",
                step(|r| {
                    r.expect.json = vec![JsonAssertion {
                        path: "$.a".parse().unwrap(),
                        op: Comparison::Contains(tpl("${x}")),
                    }];
                }),
                None,
                9 + "a/b".len() as u64,
            ),
            (
                "equals, in part",
                step(|r| {
                    r.expect.json = vec![JsonAssertion {
                        path: "$.a".parse().unwrap(),
                        op: Comparison::Equals(Scalar::String(tpl("id-${x}"))),
                    }];
                }),
                None,
                9 + "id-a/b".len() as u64,
            ),
        ];
        for (place, step, base, size) in cases {
            assert_eq!(left_after(&step, base, size), Ok(0), "{place}");
            assert_eq!(left_after(&step, base, size - 1), Err(Unset), "{place}");
        }
    }

    /// The body and `body_contains` each fit alone, but not together.
    #[test]
    fn the_request_and_its_checks_share_one_budget() {
        let body = |r: &mut RequestStep| r.body = Some(Body::Text(tpl("${x}")));
        let contains = |r: &mut RequestStep| r.expect.body_contains = Some(tpl("${x}"));
        assert_eq!(left_after(&step(body), None, 14), Ok(2));
        assert_eq!(left_after(&step(contains), None, 14), Ok(2));
        let both = step(|r| {
            body(r);
            contains(r);
        });
        assert_eq!(left_after(&both, None, 14), Err(Unset));
        assert_eq!(left_after(&both, None, 15), Ok(0));
    }

    /// A step's checks that name one stored list ten times lend its text,
    /// and build no tree of it while they are filled. Judging them reads it
    /// back once: the repeats share the first one's answer.
    #[test]
    fn filling_checks_reads_no_stored_text_back() {
        let check = || JsonAssertion {
            path: "$.a".parse().unwrap(),
            op: Comparison::Equals(Scalar::String(tpl("${list}"))),
        };
        let step = step(|r| r.expect.json = (0..10).map(|_| check()).collect());
        let user = holding();
        let values = values(&user);
        let before = trees();
        let (_, checks) = build(&step, None, &values, &mut Budget::of(9)).expect("it fits");
        assert_eq!(trees() - before, 0);
        let response = HttpResponse {
            status: 200,
            version: WireVersion::Http11,
            headers: vec![],
            body: br#"{"a":[1,"\""]}"#.to_vec(),
            truncated: false,
            encoded: false,
        };
        assert_eq!(judge(&response, &checks, &[], 64), Ok(vec![]));
        assert_eq!(trees() - before, 1);
    }
}
