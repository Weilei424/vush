//! A resolved JSON value.

use std::fmt;

use crate::plan::JsonNumber;

/// The deepest JSON body an executor sends: 128 levels of arrays and
/// objects, the outermost counting as one. So `1` nests 0 levels, `[1]`
/// nests 1, and `[[1]]` nests 2. It is `vush-config`'s own limit of 128
/// levels for a file, and a body sits inside the file's levels, so no body
/// from a file reaches it.
///
/// An executor refuses a deeper body before it walks more levels than this,
/// so walking it can't overflow the stack. Dropping a value still walks
/// every level it has, wherever it drops, so a caller must bound what it
/// builds.
pub const MAX_JSON_DEPTH: usize = 128;

/// A JSON value with every template resolved.
///
/// It mirrors `plan::JsonTemplate`, with each template replaced by its
/// result. An object keeps its members in order, and keeps repeated keys.
/// An executor sends one nested at most [`MAX_JSON_DEPTH`] levels.
///
/// `Debug` shows the structure and hides the data: `null`, booleans and object
/// keys are shown, while every number is `<number>` and every string is
/// `<string>`.
#[derive(Clone, PartialEq)]
pub enum JsonValue {
    /// `null`.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A number.
    Number(JsonNumber),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<JsonValue>),
    /// An object, as members in their given order.
    Object(Vec<(String, JsonValue)>),
}

impl fmt::Debug for JsonValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("null"),
            Self::Bool(value) => write!(f, "{value}"),
            Self::Number(_) => f.write_str("<number>"),
            Self::String(_) => f.write_str("<string>"),
            Self::Array(items) => f.debug_list().entries(items).finish(),
            Self::Object(members) => f
                .debug_map()
                .entries(members.iter().map(|(key, value)| (key, value)))
                .finish(),
        }
    }
}
