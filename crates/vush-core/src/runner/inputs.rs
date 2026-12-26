//! What one iteration takes in: the user, their variables and the shared
//! scopes.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU32;

use crate::protocol::JsonValue;

/// Everything an iteration reads and writes besides the plan.
pub struct Iteration<'a, S> {
    /// The user's number and iteration count.
    pub vu: Vu,
    /// The user's own state.
    pub user: &'a mut UserState<S>,
    /// The values shared between users.
    pub scopes: Scopes<'a>,
}

/// Who runs an iteration, as `vu.id` and `vu.iteration` read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vu {
    /// `vu.id`: the user's number, from 1. [`User`](super::User) fills it.
    pub id: NonZeroU32,
    /// `vu.iteration`: how many iterations this user started before this
    /// one, so 0 in its first, counting iterations that ended early.
    /// [`User`](super::User) fills it.
    pub iteration: u64,
}

/// One user's state. It persists across their iterations unless the
/// scenario's `state` is `reset_each_iteration`, which
/// [`User`](super::User) applies.
#[derive(Clone)]
pub struct UserState<S> {
    /// The executor's session: cookies, and the user's own pool under
    /// `pool: vu`. [`User`](super::User) fills it, one per user, from
    /// `HttpExecutor::new_session`.
    pub session: S,
    /// The user's own variables, which `${x}` reads: the names that
    /// `vu_setup`, `steps` and `vu_teardown` extract. A step that passes
    /// writes the names it extracts, and one that fails removes them. Under
    /// `state: reset_each_iteration`, [`User`](super::User) restores them
    /// before each iteration from the second on.
    pub variables: Variables,
}

impl<S> UserState<S> {
    /// A user with no variables yet.
    pub fn new(session: S) -> Self {
        UserState {
            session,
            variables: Variables::new(),
        }
    }
}

/// The variable stores shared by all users, read only.
#[derive(Debug, Clone, Copy)]
pub struct Scopes<'a> {
    /// The values of the `${env.NAME}` names the plan reads, as strings,
    /// read once when the run starts. The phase that adds `vush run` fills
    /// it. Core never reads the environment.
    pub env: &'a Variables,
    /// The `global.` values. The file-level `setup` fills this store, with
    /// [`FileRunner::run_setup`](super::FileRunner::run_setup), and users
    /// read it as it was when that run ended.
    pub global: &'a Variables,
    /// The `scenario.` values. This scenario's `setup` fills this store,
    /// with [`ScenarioRunner::run_setup`](super::ScenarioRunner::run_setup),
    /// and users read it as it was when that run ended.
    pub scenario: &'a Variables,
}

/// A store with no names, for a scope a run can't read.
pub(super) static NONE: Variables = Variables {
    map: BTreeMap::new(),
};

/// Names, each with a typed value. References read a value by its name,
/// [`Variables::set`] writes one, and [`Variables::remove`] clears one.
#[derive(Clone, Default, PartialEq)]
pub struct Variables {
    map: BTreeMap<String, JsonValue>,
}

impl Variables {
    /// A store with no names.
    pub fn new() -> Self {
        Variables::default()
    }

    /// The value held under `name`, if any.
    pub fn get(&self, name: &str) -> Option<&JsonValue> {
        self.map.get(name)
    }

    /// Holds `value` under `name`, in place of any value it had. It doesn't
    /// check the value's size or depth. A value nested past
    /// [`MAX_JSON_DEPTH`](crate::protocol::MAX_JSON_DEPTH) levels can't be
    /// sent: a reference to it fails the step as `unset_variable`. Its depth
    /// is the caller's to bound, since copying and dropping a value each
    /// recurse once per level.
    pub fn set(&mut self, name: impl Into<String>, value: JsonValue) {
        self.map.insert(name.into(), value);
    }

    /// Takes `name` and its value out, so a reference to it finds no value.
    /// A name that isn't set changes nothing.
    pub fn remove(&mut self, name: &str) {
        self.map.remove(name);
    }

    /// How many names are set.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether no name is set.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(test)]
impl Variables {
    /// Takes `name` and its value out, and gives the value, so a test can
    /// take a deep one apart a level at a time instead of dropping it whole.
    pub(crate) fn take(&mut self, name: &str) -> Option<JsonValue> {
        self.map.remove(name)
    }
}

/// Shows the names in sorted order and never a value: names come from the
/// plan, while values can be tokens.
impl fmt::Debug for Variables {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Variables")
            .field("names", &self.map.keys().collect::<Vec<_>>())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::JsonNumber;

    fn sample() -> Variables {
        let mut variables = Variables::new();
        variables.set("token", JsonValue::String("CANARY-7f3a".into()));
        variables.set("id", JsonValue::Number(JsonNumber::Int(7)));
        variables
    }

    #[test]
    fn variables_debug_shows_sorted_names_and_no_value() {
        let variables = sample();
        assert_eq!(
            format!("{variables:?}"),
            r#"Variables { names: ["id", "token"] }"#
        );
        let empty = Variables::new();
        let scopes = Scopes {
            env: &variables,
            global: &empty,
            scenario: &empty,
        };
        assert!(!format!("{scopes:?}").contains("CANARY"));
    }

    #[test]
    fn variables_are_read_by_name() {
        let variables = sample();
        assert_eq!(
            variables.get("id"),
            Some(&JsonValue::Number(JsonNumber::Int(7)))
        );
        assert_eq!(variables.get("nope"), None);
        assert_eq!(variables.len(), 2);
        assert!(Variables::new().is_empty());
    }

    #[test]
    fn setting_a_name_again_replaces_its_value() {
        let mut variables = sample();
        variables.set("id", JsonValue::Null);
        assert_eq!(variables.get("id"), Some(&JsonValue::Null));
        assert_eq!(variables.len(), 2);
    }

    #[test]
    fn a_removed_name_has_no_value() {
        let mut variables = sample();
        variables.remove("token");
        variables.remove("nope");
        assert_eq!(variables.get("token"), None);
        assert_eq!(variables.len(), 1);
    }

    #[test]
    fn a_new_user_has_no_variables() {
        assert!(UserState::new(()).variables == Variables::new());
    }
}
