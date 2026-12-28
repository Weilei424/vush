//! What one iteration takes in: the user, their variables and the shared
//! scopes.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU32;

use crate::plan::JsonNumber;
use crate::protocol::{JsonText, JsonValue, Unencodable};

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
///
/// A string, number, boolean or `null` is held as it is. A list or object is
/// held as its JSON text, a [`JsonText`], so it takes about the bytes of
/// that text: as a response spelled it, for one a step extracted, or as
/// compact JSON, for one [`Variables::set`] wrote. A comparison reads the
/// text back into a tree only while it is judged. A clone copies each text,
/// which takes about its bytes, and dropping a text never recurses, however
/// deep its value nests.
///
/// Two stores are equal when they hold the same names with the same values,
/// a list's or object's text compared as text.
#[derive(Clone, Default, PartialEq)]
pub struct Variables {
    map: BTreeMap<String, Slot>,
}

/// A value as [`Variables::get`] gives it, borrowed from the store.
///
/// `Debug` shows only the kind of a value, and for a list or object the
/// length of its text, never the value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Stored<'a> {
    /// A string, number, boolean or `null`.
    Scalar(&'a JsonValue),
    /// A list or object, as its JSON text.
    Text(&'a JsonText),
}

/// A value as a store holds it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Slot {
    /// A string, number, boolean or `null`, with no number that isn't
    /// finite.
    Scalar(JsonValue),
    /// A list or object, as its JSON text.
    Text(JsonText),
}

impl Variables {
    /// A store with no names.
    pub fn new() -> Self {
        Variables::default()
    }

    /// The value held under `name`, if any.
    pub fn get(&self, name: &str) -> Option<Stored<'_>> {
        self.map.get(name).map(|slot| match slot {
            Slot::Scalar(value) => Stored::Scalar(value),
            Slot::Text(text) => Stored::Text(text),
        })
    }

    /// Holds `value` under `name`, in place of any value it had: a list or
    /// object as its compact JSON text, as [`JsonText::from_value`] writes
    /// it, and any other value as it is. It doesn't check the value's size.
    ///
    /// A value that can't be written as JSON is refused with the error
    /// [`JsonValue::write_compact`] gives, and the store is left as it was:
    /// a number that isn't finite, at any depth, or a list or object nested
    /// past [`MAX_JSON_DEPTH`](crate::protocol::MAX_JSON_DEPTH) levels. So
    /// whatever a store holds can be sent and compared. `value` itself is
    /// dropped here, which recurses once per level it has, so its depth is
    /// still the caller's to bound.
    pub fn set(&mut self, name: impl Into<String>, value: JsonValue) -> Result<(), Unencodable> {
        let slot = match value {
            JsonValue::Array(_) | JsonValue::Object(_) => Slot::Text(JsonText::from_value(&value)?),
            JsonValue::Number(JsonNumber::Float(number)) if !number.is_finite() => {
                return Err(Unencodable::NonFinite);
            }
            scalar => Slot::Scalar(scalar),
        };
        self.map.insert(name.into(), slot);
        Ok(())
    }

    /// Holds `slot` under `name`, in place of any value it had: a value a
    /// step extracted, which keeps the rules [`Variables::set`] checks.
    pub(crate) fn put(&mut self, name: &str, slot: Slot) {
        self.map.insert(name.to_owned(), slot);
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
    use crate::protocol::MAX_JSON_DEPTH;

    fn sample() -> Variables {
        let mut variables = Variables::new();
        let token = JsonValue::String("CANARY-7f3a".into());
        variables.set("token", token).unwrap();
        variables.set("id", int(7)).unwrap();
        variables
    }

    fn int(n: i64) -> JsonValue {
        JsonValue::Number(JsonNumber::Int(n))
    }

    /// `1` inside `levels` lists, built with a loop.
    fn nested(levels: usize) -> JsonValue {
        let mut value = int(1);
        for _ in 0..levels {
            value = JsonValue::Array(vec![value]);
        }
        value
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
        assert_eq!(variables.get("id"), Some(Stored::Scalar(&int(7))));
        assert_eq!(variables.get("nope"), None);
        assert_eq!(variables.len(), 2);
        assert!(Variables::new().is_empty());
    }

    #[test]
    fn setting_a_name_again_replaces_its_value() {
        let mut variables = sample();
        variables.set("id", JsonValue::Null).unwrap();
        assert_eq!(variables.get("id"), Some(Stored::Scalar(&JsonValue::Null)));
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
    fn set_holds_a_list_as_its_text() {
        let mut variables = sample();
        let list = JsonValue::Array(vec![int(1), JsonValue::String("a".into())]);
        variables.set("l", list).unwrap();
        let Some(Stored::Text(text)) = variables.get("l") else {
            panic!("a list is held as its text");
        };
        assert_eq!((text.as_str(), text.depth()), (r#"[1,"a"]"#, 1));
        let object = JsonValue::Object(vec![("k".into(), JsonValue::Null)]);
        variables.set("o", object).unwrap();
        assert!(
            matches!(variables.get("o"), Some(Stored::Text(text)) if text.as_str() == r#"{"k":null}"#)
        );
        assert!(matches!(variables.get("id"), Some(Stored::Scalar(_))));
        let shown = format!("{:?}", variables.get("token"));
        assert_eq!(shown, "Some(Scalar(<string>))");
        let shown = format!("{:?}", variables.get("l"));
        assert_eq!(shown, "Some(Text(JsonText(<7 bytes>)))");
    }

    #[test]
    fn set_refuses_what_it_cant_write() {
        let nan = || JsonValue::Number(JsonNumber::Float(f64::NAN));
        let rows = [
            (nan(), Unencodable::NonFinite),
            (
                JsonValue::Number(JsonNumber::Float(f64::INFINITY)),
                Unencodable::NonFinite,
            ),
            (
                JsonValue::Array(vec![int(1), nan()]),
                Unencodable::NonFinite,
            ),
            (nested(MAX_JSON_DEPTH + 1), Unencodable::TooDeep),
        ];
        for (value, error) in rows {
            let mut variables = sample();
            let before = variables.clone();
            assert_eq!(variables.set("id", value), Err(error));
            assert!(variables == before, "{error:?}");
        }
        let mut variables = sample();
        variables.set("deepest", nested(MAX_JSON_DEPTH)).unwrap();
        let Some(Stored::Text(text)) = variables.get("deepest") else {
            panic!("a list is held as its text");
        };
        assert_eq!(text.depth(), MAX_JSON_DEPTH);
    }

    #[test]
    fn a_new_user_has_no_variables() {
        assert!(UserState::new(()).variables == Variables::new());
    }
}
