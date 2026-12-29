//! Reading chosen values out of a JSON body.
//!
//! A body comes from a server nobody here controls, so it is read in two
//! parts. One pass checks the whole body and notes only where each wanted
//! value starts and ends. Then each of those values is built from its own
//! text, as far as its path's [`Want`] asks. An extraction keeps a value
//! only when it is small enough, and keeps a list or object as text: a copy
//! of the body's own text of it, with no whitespace between its tokens and
//! only the last of each repeated key, so never longer than what the body
//! sent, and no tree of it is built. A check copies a null, boolean, number
//! or string whatever its size, which the body bounds, but of a list or
//! object learns only the kind, unless it compares one in full, and then
//! builds it, only within a size limit. So no list or object is copied past
//! a limit, however large the body.
//!
//! A read builds a copy for each pair of a path and its [`Want`] that it is
//! given, even when two pairs are the same. So a step's checks and extractions
//! ask for each pair once, and share what it found. [`tree`] reads a kept
//! list's or object's text back, for a comparison that needs it.
//!
//! - **Stack.** Both parts recurse once for each list or object they are
//!   inside, and the pass enters none past [`MAX_JSON_DEPTH`].
//! - **Work.** At each key or item, the pass looks once at each path that
//!   still leads there, so its work grows at most with the body's length
//!   times the number of paths. Building a value is linear in its text.
//!   Copying one reads its text twice, and between the two sorts the objects
//!   that repeat a key by where they start, so it takes a little more than
//!   linear time when many objects repeat one.

use std::borrow::Cow;
use std::collections::HashSet;
use std::iter::Peekable;
use std::ops::Range;
use std::str::Chars;

use crate::plan::{JsonNumber, JsonPath, JsonPathSegment};
use crate::protocol::{JsonText, JsonValue, MAX_JSON_DEPTH};

/// What a read wants at one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Want {
    /// The value, if its text is at most this many bytes as sent: an
    /// extraction. A list or object is kept as its text.
    Keep(u64),
    /// A null, boolean, number or string, copied whatever its size, or only
    /// that the value is a list or an object: a check.
    Look,
    /// As `Look`, but a list or object is copied too, if its text is at
    /// most this many bytes as sent: a check that compares one in full.
    Whole(u64),
}

/// What one path found.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Found {
    /// The value, with its type. [`Want::Keep`] gives only a null, boolean,
    /// number or string this way.
    Value(JsonValue),
    /// A list or object, as its text, which only [`Want::Keep`] gives.
    Text(JsonText),
    /// A list, not copied, which only [`Want::Look`] gives.
    List,
    /// An object, not copied, which only [`Want::Look`] gives.
    Object,
    /// There is nothing at the path.
    Missing,
    /// The value's text is longer than the limit.
    TooLarge,
    /// A number in the value can't be kept exactly, or text in it isn't
    /// valid Unicode.
    Unkeepable,
}

/// The body isn't one valid JSON document.
#[derive(Debug, PartialEq)]
pub(super) struct NotJson;

/// Reads `body` as one JSON document (RFC 8259, in UTF-8), and gives one
/// result for each of `wants`, in order: what its path finds, as far as its
/// [`Want`] asks. A size limit counts a value's bytes as the body sent
/// them, without a string's own quotes.
///
/// - A byte-order mark at the start is skipped.
/// - Lists and objects nest at most [`MAX_JSON_DEPTH`] levels. A deeper body
///   is [`NotJson`].
/// - When an object repeats a key, the last one wins, both on a path and
///   inside a value that is kept. But a list or object is kept only when
///   every number, string and key in it can be, even one under a key that
///   repeats later. Keys are compared with their escapes read.
/// - A value no path leads to only has to be valid JSON, so a huge number or
///   half of a surrogate pair in one doesn't matter.
pub(super) fn read(body: &[u8], wants: &[(&JsonPath, Want)]) -> Result<Vec<Found>, NotJson> {
    #[cfg(test)]
    READS.with(|reads| reads.set(reads.get() + 1));
    let text = std::str::from_utf8(body).map_err(|_| NotJson)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut cursor = Cursor { text, at: 0 };
    let mut pass = Pass {
        wants,
        active: (0..wants.len()).collect(),
        spans: vec![None; wants.len()],
    };
    pass.value(&mut cursor, 0, 0)?;
    cursor.skip_spaces();
    if cursor.peek().is_some() {
        return Err(NotJson);
    }
    let found = |(span, (_, want)): (Option<Range<usize>>, &(&JsonPath, Want))| match span {
        Some(span) => answer(&text[span], *want),
        None => Found::Missing,
    };
    Ok(pass.spans.into_iter().zip(wants).map(found).collect())
}

#[cfg(test)]
thread_local! {
    /// How many times this thread has called [`read`].
    static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many [`Found::Value`]s this thread has built.
    static BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many stored texts [`tree`] has read back on this thread.
    static TREES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many times this thread has called [`read`], so a test can count the
/// reads of one step.
#[cfg(test)]
pub(super) fn reads() -> usize {
    READS.with(std::cell::Cell::get)
}

/// How many [`Found::Value`]s this thread has built, so a test can count the
/// values a read builds.
#[cfg(test)]
pub(super) fn built() -> usize {
    BUILT.with(std::cell::Cell::get)
}

/// How many stored texts [`tree`] has read back on this thread, so a test
/// can count the trees a comparison builds.
#[cfg(test)]
pub(super) fn trees() -> usize {
    TREES.with(std::cell::Cell::get)
}

/// What `want` gets of the value whose text is `text`, which the pass
/// already checked. A check copies a null, boolean, number or string with no
/// limit, since the body's own size bounds it.
fn answer(text: &str, want: Want) -> Found {
    let kind = match text.as_bytes().first() {
        Some(b'[') => Some(Found::List),
        Some(b'{') => Some(Found::Object),
        _ => None,
    };
    match (want, kind) {
        (Want::Keep(limit), Some(_)) => copy(text, limit),
        (Want::Keep(limit), None) | (Want::Whole(limit), Some(_)) => keep(text, limit),
        (Want::Look, Some(kind)) => kind,
        (Want::Look | Want::Whole(_), None) => keep(text, u64::MAX),
    }
}

/// Whether `text`, a value's text as the body sent it, is longer than
/// `limit`, a string's own quotes not counted.
fn too_large(text: &str, limit: u64) -> bool {
    let quotes = if text.starts_with('"') { 2 } else { 0 };
    (text.len() - quotes) as u64 > limit
}

/// The value whose text is `text`, which the pass already checked, if it can
/// be kept.
fn keep(text: &str, limit: u64) -> Found {
    if too_large(text, limit) {
        return Found::TooLarge;
    }
    match build(&mut Cursor { text, at: 0 }) {
        Ok(value) => {
            #[cfg(test)]
            BUILT.with(|built| built.set(built.get() + 1));
            Found::Value(value)
        }
        Err(Unkeepable) => Found::Unkeepable,
    }
}

/// The list or object whose text is `text`, which the pass already checked,
/// copied as text, if it can be kept as [`build`] would keep it.
///
/// It reads the value twice. [`mark`] checks every number, string and key in
/// it, even under a key that repeats later, and notes the objects that repeat
/// a key, as each one ends. They are sorted by where they start. Then
/// [`write`] copies each token as the body spells it, with no whitespace
/// between tokens, and leaves out every member whose key comes again later in
/// its object. So the copy is never longer than `text`, holds the values the
/// tree would hold, and no tree is built.
fn copy(text: &str, limit: u64) -> Found {
    if too_large(text, limit) {
        return Found::TooLarge;
    }
    let mut repeats = Vec::new();
    if mark(&mut Cursor { text, at: 0 }, &mut repeats).is_err() {
        return Found::Unkeepable;
    }
    repeats.sort_unstable_by_key(|(start, _)| *start);
    let mut repeats = Repeats {
        objects: repeats.into_iter().peekable(),
    };
    let mut out = String::with_capacity(text.len());
    match write(&mut Cursor { text, at: 0 }, &mut repeats, &mut out) {
        Ok(depth) => Found::Text(JsonText::trusted(out, depth)),
        Err(Unkeepable) => Found::Unkeepable,
    }
}

/// The tree of a list's or object's text, which [`copy`] or
/// [`JsonText::from_value`] wrote, for a comparison that needs one. Each
/// call builds it anew, so a caller drops it once it is done. It recurses
/// as deep as the value nests, at most [`MAX_JSON_DEPTH`] levels.
pub(super) fn tree(text: &JsonText) -> JsonValue {
    #[cfg(test)]
    TREES.with(|trees| trees.set(trees.get() + 1));
    build(&mut Cursor {
        text: text.as_str(),
        at: 0,
    })
    .unwrap_or_else(|Unkeepable| unreachable!("a stored text holds only values that can be kept"))
}

/// The one pass over the body. It follows the paths and stores no value.
struct Pass<'p> {
    wants: &'p [(&'p JsonPath, Want)],
    /// The paths, by their place in `wants`, that lead to or through the
    /// values being read: those of the outermost value, then those of the
    /// value inside it, and so on. A path is here at most once for each
    /// level.
    active: Vec<usize>,
    /// Where each path's value starts and ends, if it was found.
    spans: Vec<Option<Range<usize>>>,
}

impl Pass<'_> {
    /// Reads one value, which is inside `depth` lists and objects. Its paths
    /// are those in `active` from `from` on, and each has had its first
    /// `depth` segments followed.
    fn value(&mut self, cursor: &mut Cursor<'_>, depth: usize, from: usize) -> Result<(), NotJson> {
        cursor.skip_spaces();
        let start = cursor.at;
        match cursor.peek() {
            Some(b'[' | b'{') if depth == MAX_JSON_DEPTH => return Err(NotJson),
            Some(b'[') => {
                let mut position = 0;
                cursor.list(|cursor| {
                    let here = position;
                    position += 1;
                    self.inner(cursor, depth, from, |segment| match segment {
                        JsonPathSegment::Index(index) => u64::from(*index) == here,
                        JsonPathSegment::Field(_) => false,
                    })
                })?;
            }
            Some(b'{') => cursor.object(|cursor, key| {
                self.inner(cursor, depth, from, |segment| match segment {
                    JsonPathSegment::Field(name) => Unescaped::new(key).eq(name.chars().map(Some)),
                    JsonPathSegment::Index(_) => false,
                })
            })?,
            _ => {
                cursor.scalar()?;
            }
        }
        for &path in &self.active[from..] {
            if self.wants[path].0.segments().len() == depth {
                self.spans[path] = Some(start..cursor.at);
            }
        }
        Ok(())
    }

    /// Reads one value of a list or object that is itself inside `depth`
    /// others and has the paths in `active` from `from` on. `leads` says
    /// whether a path's next segment names this value.
    fn inner(
        &mut self,
        cursor: &mut Cursor<'_>,
        depth: usize,
        from: usize,
        leads: impl Fn(&JsonPathSegment) -> bool,
    ) -> Result<(), NotJson> {
        let own = self.active.len();
        for at in from..own {
            let path = self.active[at];
            if self.wants[path].0.segments().get(depth).is_some_and(&leads) {
                // The key may be a repeated one, and the last one wins, so
                // what the path found under an earlier one doesn't count.
                self.spans[path] = None;
                self.active.push(path);
            }
        }
        self.value(cursor, depth + 1, own)?;
        self.active.truncate(own);
        Ok(())
    }
}

/// A number or a string that no [`JsonValue`] can hold as it was sent.
struct Unkeepable;

/// For [`build`], which shares [`Cursor`] with the pass. It only reads text
/// the pass accepted, so this never happens, and needs no case of its own.
impl From<NotJson> for Unkeepable {
    fn from(_: NotJson) -> Self {
        Self
    }
}

/// Builds the next value. When any number, string or key in it can't be
/// kept, the whole value can't be, even if a later repeat of its key would
/// replace it. It recurses as deep as the value nests, which the pass has
/// bounded.
fn build(cursor: &mut Cursor<'_>) -> Result<JsonValue, Unkeepable> {
    cursor.skip_spaces();
    match cursor.peek() {
        Some(b'[') => {
            let mut items = Vec::new();
            cursor.list(|cursor| {
                items.push(build(cursor)?);
                Ok::<_, Unkeepable>(())
            })?;
            Ok(JsonValue::Array(items))
        }
        Some(b'{') => {
            let mut members = Vec::new();
            cursor.object(|cursor, key| {
                members.push((unescape(key)?.into_owned(), build(cursor)?));
                Ok::<_, Unkeepable>(())
            })?;
            keep_last_of_each_key(&mut members);
            Ok(JsonValue::Object(members))
        }
        _ => match cursor.scalar()? {
            Scalar::Null => Ok(JsonValue::Null),
            Scalar::Bool(value) => Ok(JsonValue::Bool(value)),
            Scalar::Number(text) => number(text).map(JsonValue::Number),
            Scalar::String(raw) => unescape(raw).map(|text| JsonValue::String(text.into_owned())),
        },
    }
}

/// The number whose text is `text`, if it can be kept exactly.
fn number(text: &str) -> Result<JsonNumber, Unkeepable> {
    match JsonNumber::parse(text) {
        Some(Ok(number)) => Ok(number),
        _ => Err(Unkeepable),
    }
}

/// Drops every member whose key comes again later.
fn keep_last_of_each_key(members: &mut Vec<(String, JsonValue)>) {
    let last = last_of_each_key(members.iter().map(|(key, _)| key.as_str()));
    let mut last = last.into_iter();
    members.retain(|_| last.next() == Some(true));
}

/// For each of an object's `keys`, in order, whether no key after it is the
/// same one. The set makes this linear in the number of keys, and its hash
/// is randomly keyed, so a server can't pick keys that make it slow.
fn last_of_each_key<'k>(
    keys: impl DoubleEndedIterator<Item = &'k str> + ExactSizeIterator,
) -> Vec<bool> {
    let mut later = HashSet::with_capacity(keys.len());
    let mut last: Vec<bool> = keys.rev().map(|key| later.insert(key)).collect();
    last.reverse();
    last
}

/// Checks the next value for [`copy`]: every number, string and key in it
/// must be one [`build`] can keep, even one under a key that repeats later.
/// For each object in it that repeats a key, it adds to `repeats` where the
/// object starts and, for each of its members, whether it is the last of
/// its key. Each object's keys are held only while that object is read. It
/// recurses as deep as the value nests, which the pass has bounded.
fn mark(cursor: &mut Cursor<'_>, repeats: &mut Vec<(usize, Vec<bool>)>) -> Result<(), Unkeepable> {
    cursor.skip_spaces();
    let start = cursor.at;
    match cursor.peek() {
        Some(b'[') => cursor.list(|cursor| mark(cursor, repeats)),
        Some(b'{') => {
            let mut keys = Vec::new();
            cursor.object(|cursor, key| {
                keys.push(unescape(key)?);
                mark(cursor, repeats)
            })?;
            let last = last_of_each_key(keys.iter().map(|key| &**key));
            if last.contains(&false) {
                repeats.push((start, last));
            }
            Ok(())
        }
        _ => match cursor.scalar()? {
            Scalar::Null | Scalar::Bool(_) => Ok(()),
            Scalar::Number(text) => number(text).map(drop),
            Scalar::String(raw) if Unescaped::new(raw).all(|c| c.is_some()) => Ok(()),
            Scalar::String(_) => Err(Unkeepable),
        },
    }
}

/// The objects of one value that [`mark`] found repeating a key, in the
/// order they start in its text.
struct Repeats {
    objects: Peekable<std::vec::IntoIter<(usize, Vec<bool>)>>,
}

impl Repeats {
    /// For the object that starts at `start`, whether each member is the
    /// last of its key, or `None` when it repeats no key. Objects must be
    /// asked for in the order they start. Those passed over, inside a member
    /// left out, are dropped on the way.
    fn of(&mut self, start: usize) -> Option<Vec<bool>> {
        while self.objects.next_if(|(at, _)| *at < start).is_some() {}
        self.objects
            .next_if(|(at, _)| *at == start)
            .map(|(_, last)| last)
    }
}

/// Copies the next value to `out` for [`copy`], once [`mark`] has checked
/// it and found its repeats: each token as the body spells it, a key with
/// its own escapes, with no whitespace between tokens. An object keeps only
/// the last member of each key, at its own place. It gives how many levels
/// of lists and objects it wrote. It recurses as deep as the value nests,
/// which the pass has bounded.
fn write(
    cursor: &mut Cursor<'_>,
    repeats: &mut Repeats,
    out: &mut String,
) -> Result<usize, Unkeepable> {
    cursor.skip_spaces();
    let start = cursor.at;
    let mut deepest = 0;
    let mut first = true;
    match cursor.peek() {
        Some(b'[') => {
            out.push('[');
            cursor.list(|cursor| {
                if !std::mem::take(&mut first) {
                    out.push(',');
                }
                deepest = deepest.max(write(cursor, repeats, out)?);
                Ok::<_, Unkeepable>(())
            })?;
            out.push(']');
        }
        Some(b'{') => {
            let last = repeats.of(start);
            let mut member = 0;
            out.push('{');
            cursor.object(|cursor, key| {
                let kept = last.as_ref().and_then(|last| last.get(member)) != Some(&false);
                member += 1;
                if !kept {
                    return Ok(skip(cursor)?);
                }
                if !std::mem::take(&mut first) {
                    out.push(',');
                }
                out.push('"');
                out.push_str(key);
                out.push_str("\":");
                deepest = deepest.max(write(cursor, repeats, out)?);
                Ok::<_, Unkeepable>(())
            })?;
            out.push('}');
        }
        _ => {
            cursor.scalar()?;
            out.push_str(&cursor.text[start..cursor.at]);
            return Ok(0);
        }
    }
    Ok(deepest + 1)
}

/// Moves past the next value, which the pass checked, and copies nothing.
fn skip(cursor: &mut Cursor<'_>) -> Result<(), NotJson> {
    cursor.skip_spaces();
    match cursor.peek() {
        Some(b'[') => cursor.list(skip),
        Some(b'{') => cursor.object(|cursor, _| skip(cursor)),
        _ => cursor.scalar().map(drop),
    }
}

/// The text of a string, from its raw text between the quotes: the raw text
/// itself when it holds no escape.
fn unescape(raw: &str) -> Result<Cow<'_, str>, Unkeepable> {
    if !raw.contains('\\') {
        return Ok(Cow::Borrowed(raw));
    }
    Unescaped::new(raw)
        .collect::<Option<String>>()
        .map(Cow::Owned)
        .ok_or(Unkeepable)
}

/// The characters of a string, from its raw text between the quotes, which
/// [`Cursor::string`] checked. Half of a surrogate pair gives `None`, and
/// what follows it then means nothing.
struct Unescaped<'a> {
    raw: Chars<'a>,
}

impl<'a> Unescaped<'a> {
    fn new(raw: &'a str) -> Self {
        Self { raw: raw.chars() }
    }

    /// The character of a `\u` escape, from after its `u`. A pair of
    /// surrogates is one character.
    fn unicode(&mut self) -> Option<char> {
        let first = self.hex4()?;
        if !(0xD800..=0xDBFF).contains(&first) {
            // `None` for a second half with no first.
            return char::from_u32(first);
        }
        if self.raw.next() != Some('\\') || self.raw.next() != Some('u') {
            return None;
        }
        let second = self.hex4()?;
        if !(0xDC00..=0xDFFF).contains(&second) {
            return None;
        }
        char::from_u32(0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00))
    }

    fn hex4(&mut self) -> Option<u32> {
        (0..4).try_fold(0, |code, _| {
            Some(code * 16 + self.raw.next()?.to_digit(16)?)
        })
    }
}

impl Iterator for Unescaped<'_> {
    type Item = Option<char>;

    fn next(&mut self) -> Option<Self::Item> {
        let c = self.raw.next()?;
        if c != '\\' {
            return Some(Some(c));
        }
        Some(match self.raw.next()? {
            'b' => Some('\u{8}'),
            'f' => Some('\u{c}'),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            'u' => self.unicode(),
            // `"`, `\` and `/` stand for themselves.
            other => Some(other),
        })
    }
}

/// A value that holds no other, with its text not read yet.
enum Scalar<'a> {
    Null,
    Bool(bool),
    /// In JSON's number grammar.
    Number(&'a str),
    /// The raw text between the quotes, with its escapes checked.
    String(&'a str),
}

/// A place in JSON text. It holds the whole grammar, which both parts of a
/// read share.
struct Cursor<'a> {
    text: &'a str,
    /// The next byte to read. It is always at the start of a character,
    /// except inside [`Cursor::string`].
    at: usize,
}

impl<'a> Cursor<'a> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    /// Moves past the four characters JSON allows between tokens.
    fn skip_spaces(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek() {
            self.at += 1;
        }
    }

    /// Moves past spaces, and past `byte` if it comes next. Says whether it
    /// did.
    fn eat(&mut self, byte: u8) -> bool {
        self.skip_spaces();
        let next = self.peek() == Some(byte);
        self.at += usize::from(next);
        next
    }

    /// Moves past spaces and `byte`, which must come next.
    fn need(&mut self, byte: u8) -> Result<(), NotJson> {
        if self.eat(byte) { Ok(()) } else { Err(NotJson) }
    }

    /// Reads a list. `item` must read each of its values.
    fn list<E: From<NotJson>>(
        &mut self,
        mut item: impl FnMut(&mut Self) -> Result<(), E>,
    ) -> Result<(), E> {
        self.need(b'[')?;
        if self.eat(b']') {
            return Ok(());
        }
        loop {
            item(self)?;
            if !self.eat(b',') {
                return Ok(self.need(b']')?);
            }
        }
    }

    /// Reads an object. `member` gets the raw text of each key, and must
    /// read the value after it.
    fn object<E: From<NotJson>>(
        &mut self,
        mut member: impl FnMut(&mut Self, &'a str) -> Result<(), E>,
    ) -> Result<(), E> {
        self.need(b'{')?;
        if self.eat(b'}') {
            return Ok(());
        }
        loop {
            let key = self.string()?;
            self.need(b':')?;
            member(self, key)?;
            if !self.eat(b',') {
                return Ok(self.need(b'}')?);
            }
        }
    }

    /// Reads a value that isn't a list or an object.
    fn scalar(&mut self) -> Result<Scalar<'a>, NotJson> {
        match self.peek() {
            Some(b'"') => self.string().map(Scalar::String),
            Some(b'n') => self.word("null", Scalar::Null),
            Some(b't') => self.word("true", Scalar::Bool(true)),
            Some(b'f') => self.word("false", Scalar::Bool(false)),
            _ => {
                let start = self.at;
                let rest = &self.text.as_bytes()[start..];
                let (length, _) = JsonNumber::scan(rest).ok_or(NotJson)?;
                self.at += length;
                Ok(Scalar::Number(&self.text[start..self.at]))
            }
        }
    }

    fn word(&mut self, word: &str, scalar: Scalar<'a>) -> Result<Scalar<'a>, NotJson> {
        if !self.text.as_bytes()[self.at..].starts_with(word.as_bytes()) {
            return Err(NotJson);
        }
        self.at += word.len();
        Ok(scalar)
    }

    /// Reads a string, and gives its raw text between the quotes. Its
    /// escapes are well formed, though a `\u` one may be half of a pair.
    fn string(&mut self) -> Result<&'a str, NotJson> {
        self.need(b'"')?;
        let start = self.at;
        loop {
            match self.take()? {
                b'"' => return Ok(&self.text[start..self.at - 1]),
                b'\\' => match self.take()? {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                    b'u' => {
                        for _ in 0..4 {
                            if !self.take()?.is_ascii_hexdigit() {
                                return Err(NotJson);
                            }
                        }
                    }
                    _ => return Err(NotJson),
                },
                0..=0x1F => return Err(NotJson),
                _ => {}
            }
        }
    }

    /// Moves past one byte of a string, which must not end here.
    fn take(&mut self) -> Result<u8, NotJson> {
        let byte = self.peek().ok_or(NotJson)?;
        self.at += 1;
        Ok(byte)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::JsonNumber::{Float, Int, UInt};
    use serde_json::Value;

    fn path(text: &str) -> JsonPath {
        text.parse().unwrap()
    }

    /// What `read` finds at `at`, as `want` wants it.
    fn wanted(document: impl AsRef<[u8]>, at: &str, want: Want) -> Result<Found, NotJson> {
        let mut found = read(document.as_ref(), &[(&path(at), want)])?;
        assert_eq!(found.len(), 1);
        Ok(found.remove(0))
    }

    /// What `read` finds at `at`, kept with no size limit.
    fn found(document: impl AsRef<[u8]>, at: &str) -> Result<Found, NotJson> {
        wanted(document, at, Want::Keep(u64::MAX))
    }

    fn int_value(value: i64) -> JsonValue {
        JsonValue::Number(Int(value))
    }

    fn int(value: i64) -> Found {
        Found::Value(int_value(value))
    }

    fn string(text: &str) -> Found {
        Found::Value(JsonValue::String(text.to_owned()))
    }

    /// An object whose members are integers.
    fn object(members: &[(&str, i64)]) -> JsonValue {
        JsonValue::Object(
            members
                .iter()
                .map(|(key, value)| ((*key).to_owned(), JsonValue::Number(Int(*value))))
                .collect(),
        )
    }

    /// The value at `at` in `document`.
    fn value_at<'v>(document: &'v Value, at: &JsonPath) -> Option<&'v Value> {
        at.segments()
            .iter()
            .try_fold(document, |value, segment| match segment {
                JsonPathSegment::Field(name) => value.get(name.as_str()),
                JsonPathSegment::Index(index) => value.get(*index as usize),
            })
    }

    /// Whether both hold the same value. `serde_json` doesn't keep the order
    /// of an object's keys, so it doesn't count here.
    fn same(ours: &JsonValue, theirs: &Value) -> bool {
        match (ours, theirs) {
            (JsonValue::Null, Value::Null) => true,
            (JsonValue::Bool(ours), Value::Bool(theirs)) => ours == theirs,
            (JsonValue::Number(Int(ours)), Value::Number(theirs)) => theirs.as_i64() == Some(*ours),
            (JsonValue::Number(UInt(ours)), Value::Number(theirs)) => {
                theirs.as_u64() == Some(*ours)
            }
            (JsonValue::Number(Float(ours)), Value::Number(theirs)) => {
                theirs.is_f64() && theirs.as_f64() == Some(*ours)
            }
            (JsonValue::String(ours), Value::String(theirs)) => ours == theirs,
            (JsonValue::Array(ours), Value::Array(theirs)) => {
                ours.len() == theirs.len()
                    && ours
                        .iter()
                        .zip(theirs)
                        .all(|(ours, theirs)| same(ours, theirs))
            }
            (JsonValue::Object(ours), Value::Object(theirs)) => {
                ours.len() == theirs.len()
                    && ours
                        .iter()
                        .all(|(key, ours)| theirs.get(key).is_some_and(|theirs| same(ours, theirs)))
            }
            _ => false,
        }
    }

    #[test]
    fn agrees_with_serde_json() {
        let spaced = r#" { "a" : [ 1 , 2 ] , "b" : { } , "c" : [ ] } "#.replace(' ', " \t\r\n");
        let valid = [
            "null",
            "true",
            "false",
            "0",
            "0.1",
            "1e3",
            "1E+2",
            "25e-1",
            "-5",
            "18446744073709551615",
            r#""""#,
            r#""text""#,
            "[]",
            "{}",
            "[[]]",
            "[{}]",
            r#"{"a":[1,{"b":[]}],"c":{"d":{}}}"#,
            &spaced,
            r#""\"\\\/\b\f\n\r\t\u0061\u00E9""#,
            r#""\ud83d\ude00""#,
            r#""é""#,
            r#""\u0000""#,
            "\"\u{7f}\"",
            r#"{"items":[{"id":1},{"id":2}],"a-b":{"c":null}}"#,
        ];
        let broken: [&[u8]; 31] = [
            b"",
            b"  ",
            b"{",
            b"[",
            b"[1,]",
            b"[,1]",
            b"[1",
            br#"{"a":1,}"#,
            b"{a:1}",
            br#"{"a" 1}"#,
            br#"{"a"}"#,
            br#"{"a":}"#,
            b"[1 2]",
            b"[1}",
            b"1 2",
            b"01",
            b"+1",
            b"-",
            b"1.",
            b".5",
            b"1e",
            b"tru",
            b"nullx",
            b"'a'",
            b"\"a",
            br#""\x""#,
            br#""\u12""#,
            br#""\u12g4""#,
            b"\"a\tb\"",
            "\u{a0}1".as_bytes(),
            b"\"\xff\"",
        ];
        let paths = [
            "$",
            "$.items[1].id",
            "$.items[2]",
            "$.a-b.c",
            "$.a-b.c.d",
            "$.items.id",
            "$[0]",
        ];
        for at in paths {
            for document in valid {
                let theirs: Value = serde_json::from_str(document).unwrap();
                match (found(document, at), value_at(&theirs, &path(at))) {
                    (Ok(Found::Value(ours)), Some(theirs)) => {
                        assert!(same(&ours, theirs), "{document} at {at}");
                    }
                    (Ok(Found::Text(ours)), Some(theirs)) => {
                        assert!(same(&tree(&ours), theirs), "{document} at {at}");
                    }
                    (Ok(Found::Missing), None) => {}
                    (ours, theirs) => panic!("{document} at {at}: {ours:?}, {theirs:?}"),
                }
            }
            for document in broken {
                let text = String::from_utf8_lossy(document);
                assert!(serde_json::from_slice::<Value>(document).is_err(), "{text}");
                assert_eq!(found(document, at), Err(NotJson), "{text} at {at}");
            }
        }
    }

    #[test]
    fn differs_from_serde_json_on_purpose() {
        let deep = format!("{}1{}", "[".repeat(128), "]".repeat(128));
        let deepest = format!("${}", "[0]".repeat(128));
        let rows = [
            // An integer is kept exactly or not at all, never rounded.
            (
                "18446744073709551616",
                "$",
                Some(Value::from(2f64.powi(64))),
                Found::Unkeepable,
            ),
            (
                "-9223372036854775809",
                "$",
                Some(Value::from(-(2f64.powi(63)))),
                Found::Unkeepable,
            ),
            // A problem in a value nobody asked for doesn't matter.
            (
                r#"{"big":18446744073709551616,"a":1}"#,
                "$.a",
                Some(Value::from(1)),
                int(1),
            ),
            // Every member of a kept object is built before repeats are
            // dropped, so an earlier member that can't be kept fails the
            // whole value, though a later one replaces it.
            (
                r#"{"a":18446744073709551616,"a":1}"#,
                "$",
                Some(serde_json::json!({"a": 1})),
                Found::Unkeepable,
            ),
            (
                r#"{"a":18446744073709551616,"a":1}"#,
                "$.a",
                Some(Value::from(1)),
                int(1),
            ),
            // The grammar allows any exponent, so the body is JSON.
            ("1e999", "$", None, Found::Unkeepable),
            // It allows half of a surrogate pair too, which no `String` can
            // hold.
            (r#""\ud800""#, "$", None, Found::Unkeepable),
            (r#""\ude00""#, "$", None, Found::Unkeepable),
            (r#""\ud800\u0061""#, "$", None, Found::Unkeepable),
            (r#"{"x":"\ud800","a":1}"#, "$.a", None, int(1)),
            (r#"{"\ud800":2,"a":1}"#, "$.a", None, int(1)),
            // A test file reads `-0` as the integer 0.
            ("-0", "$", Some(Value::from(-0.0)), int(0)),
            // A byte-order mark at the start is skipped, as in a test file.
            ("\u{feff}1", "$", None, int(1)),
            // The limit is 128 levels, as for files and request bodies.
            // `serde_json` stops at 127.
            (&deep, &deepest, None, int(1)),
        ];
        for (document, at, theirs, ours) in rows {
            let parsed = serde_json::from_str::<Value>(document).ok();
            let parsed = parsed.as_ref().and_then(|v| value_at(v, &path(at)));
            assert_eq!(parsed, theirs.as_ref(), "{document} at {at}");
            assert_eq!(found(document, at), Ok(ours), "{document} at {at}");
        }
    }

    #[test]
    fn nests_up_to_128_levels() {
        for (open, close) in [("[", "]"), (r#"{"a":"#, "}")] {
            let nested = |levels| format!("{}1{}", open.repeat(levels), close.repeat(levels));
            let kept = found(nested(128), "$");
            assert!(matches!(kept, Ok(Found::Text(text)) if text.depth() == 128));
            assert_eq!(found(nested(129), "$"), Err(NotJson));

            // Off the wanted path, inside one object more.
            let beside = |levels| format!(r#"{{"b":1,"deep":{}}}"#, nested(levels));
            assert_eq!(found(beside(127), "$.b"), Ok(int(1)));
            assert_eq!(found(beside(128), "$.b"), Err(NotJson));

            assert_eq!(found(open.repeat(1_000_000), "$"), Err(NotJson));
        }
        // A path may be longer than any document is deep.
        let lists = format!("{}1{}", "[".repeat(128), "]".repeat(128));
        let longer = format!("${}", "[0]".repeat(129));
        assert_eq!(found(lists, &longer), Ok(Found::Missing));
    }

    #[test]
    fn the_last_of_repeated_keys_wins() {
        assert_eq!(found(r#"{"a":1,"a":2}"#, "$.a"), Ok(int(2)));
        assert_eq!(found(r#"{"a":{"b":1},"a":3}"#, "$.a.b"), Ok(Found::Missing));
        assert_eq!(found(r#"{"a":[1],"a":[]}"#, "$.a[0]"), Ok(Found::Missing));
        assert_eq!(found(r#"{"\u0061":1}"#, "$.a"), Ok(int(1)));
        assert_eq!(found(r#"{"a":1,"\u0061":2}"#, "$.a"), Ok(int(2)));
        // So does the last one inside a value that is kept, where it stands.
        let kept = JsonText::trusted(r#"{"b":2,"\u0061":3,"c":4}"#.to_owned(), 1);
        assert_eq!(
            found(r#"{"a":1,"b":2,"\u0061":3,"c":4}"#, "$"),
            Ok(Found::Text(kept))
        );
    }

    #[test]
    fn paths_can_repeat_and_overlap() {
        let paths = ["$.user.id", "$", "$.user", "$.user.id"].map(path);
        let wants = paths.each_ref().map(|path| (path, Want::Keep(u64::MAX)));
        let text = |text: &str, depth| Found::Text(JsonText::trusted(text.to_owned(), depth));
        assert_eq!(
            read(br#"{"user":{"id":7}}"#, &wants),
            Ok(vec![
                int(7),
                text(r#"{"user":{"id":7}}"#, 2),
                text(r#"{"id":7}"#, 1),
                int(7)
            ])
        );
    }

    #[test]
    fn a_value_is_measured_as_it_was_sent() {
        let rows = [
            (r#""abcd""#, 4, string("abcd")),
            (r#""\u0061""#, 6, string("a")),
            (
                r#" {"a": 1} "#,
                8,
                Found::Text(JsonText::trusted(r#"{"a":1}"#.to_owned(), 1)),
            ),
            ("12345", 5, int(12345)),
        ];
        for (document, size, value) in rows {
            let within = |limit| read(document.as_bytes(), &[(&path("$"), Want::Keep(limit))]);
            assert_eq!(within(size), Ok(vec![value]), "{document}");
            assert_eq!(within(size - 1), Ok(vec![Found::TooLarge]), "{document}");
        }
        assert_eq!(
            read(
                br#"{"big":"abcde","a":1}"#,
                &[
                    (&path("$.big"), Want::Keep(4)),
                    (&path("$.a"), Want::Keep(4))
                ],
            ),
            Ok(vec![Found::TooLarge, int(1)])
        );
    }

    #[test]
    fn no_cut_of_a_document_panics() {
        let document = r#"{"é":"a\n\u0061\ud83d\ude00é" , "n":[-1.5e+3,0,true,false,null],"o":{"k":{}},"l":[]}"#;
        let paths = ["$", "$.n[3]", "$.o.k", "$.l[0]"].map(path);
        let wants = paths.each_ref().map(|path| (path, Want::Keep(u64::MAX)));
        let bytes = document.as_bytes();
        for end in 0..bytes.len() {
            assert_eq!(read(&bytes[..end], &wants), Err(NotJson), "cut at {end}");
        }
        assert!(read(bytes, &wants).is_ok());
    }

    #[test]
    fn a_look_gives_only_the_kind() {
        let document = r#"{"l":[1,2],"o":{"a":1},"s":"abcdef"}"#;
        let rows = [
            ("$.l", Found::List),
            ("$.o", Found::Object),
            ("$.l[0]", int(1)),
            ("$.s", string("abcdef")),
            ("$.x", Found::Missing),
        ];
        for (at, kind) in rows {
            assert_eq!(wanted(document, at, Want::Look), Ok(kind), "{at}");
        }
        // Nothing inside is built, so what it holds doesn't matter.
        assert_eq!(wanted("[1e999]", "$", Want::Look), Ok(Found::List));
        let half = r#" {"a":"\ud800"} "#;
        assert_eq!(wanted(half, "$", Want::Look), Ok(Found::Object));
    }

    #[test]
    fn a_look_has_no_size_limit() {
        let long = "a".repeat(100 << 10);
        let document = format!(r#"{{"s":"{long}"}}"#);
        assert_eq!(wanted(&document, "$.s", Want::Look), Ok(string(&long)));
    }

    #[test]
    fn a_whole_list_or_object_is_kept_within_its_limit() {
        let kept = Found::Value(object(&[("a", 1)]));
        assert_eq!(wanted(r#"{"a": 1}"#, "$", Want::Whole(8)), Ok(kept));
        let too_large = wanted(r#"{"a": 1}"#, "$", Want::Whole(7));
        assert_eq!(too_large, Ok(Found::TooLarge));
        let unkeepable = wanted(r#"{"a":1e999,"a":1}"#, "$", Want::Whole(100));
        assert_eq!(unkeepable, Ok(Found::Unkeepable));
        let list = Found::Value(JsonValue::Array(vec![int_value(1), int_value(2)]));
        assert_eq!(wanted("[1, 2]", "$", Want::Whole(6)), Ok(list));
        assert_eq!(wanted("[1, 2]", "$", Want::Whole(5)), Ok(Found::TooLarge));
        // A scalar is copied whatever its size.
        assert_eq!(
            wanted(r#""abcdef""#, "$", Want::Whole(1)),
            Ok(string("abcdef"))
        );
        assert_eq!(wanted("123", "$", Want::Whole(1)), Ok(int(123)));
    }

    /// The text kept at `at` in `document`, with no size limit.
    fn kept_text(document: &[u8], at: &str) -> JsonText {
        match found(document, at) {
            Ok(Found::Text(text)) => text,
            other => panic!("{at}: {other:?}"),
        }
    }

    /// How many bytes the value at `at` takes in `document`, as sent.
    fn span_len(document: &[u8], at: &str) -> usize {
        let text = std::str::from_utf8(document).unwrap();
        let at = path(at);
        let wants = [(&at, Want::Look)];
        let mut pass = Pass {
            wants: &wants,
            active: vec![0],
            spans: vec![None],
        };
        pass.value(&mut Cursor { text, at: 0 }, 0, 0).unwrap();
        pass.spans[0]
            .clone()
            .expect("the path leads to a value")
            .len()
    }

    /// The tree a full comparison builds of the value at `at` in `document`.
    fn built_tree(document: &[u8], at: &str) -> JsonValue {
        match wanted(document, at, Want::Whole(u64::MAX)) {
            Ok(Found::Value(value)) => value,
            other => panic!("{at}: {other:?}"),
        }
    }

    #[test]
    fn a_kept_list_keeps_the_servers_spelling() {
        let body = b"{\"x\": [ 1.0E+2 , \"\\u00e9\" ,\n {\"b\" : 1} ] }";
        let text = kept_text(body, "$.x");
        assert_eq!(text.as_str(), r#"[1.0E+2,"\u00e9",{"b":1}]"#);
        assert_eq!(text.depth(), 2);
        assert!(text.as_str().len() <= span_len(body, "$.x"));
    }

    #[test]
    fn a_kept_object_keeps_the_last_of_each_key_in_its_place() {
        let text = kept_text(br#"{"x":{"a":1,"b":2,"\u0061":3,"c":4}}"#, "$.x");
        assert_eq!(text.as_str(), r#"{"b":2,"\u0061":3,"c":4}"#);
        let deep = kept_text(br#"{"o":{"a":1,"a":{"a":2,"a":3}}}"#, "$.o");
        assert_eq!(deep.as_str(), r#"{"a":{"a":3}}"#);
        assert_eq!(deep.depth(), 2);
        // A dropped member repeats a key, before a kept one that does.
        let skipped = kept_text(br#"{"x":{"a":{"b":1,"b":2},"a":{"c":3,"c":4}}}"#, "$.x");
        assert_eq!(skipped.as_str(), r#"{"a":{"c":4}}"#);
        // A member dropped holds the deepest value, so it doesn't count.
        let shallow = kept_text(br#"{"x":{"a":[[[1]]],"a":1}}"#, "$.x");
        assert_eq!((shallow.as_str(), shallow.depth()), (r#"{"a":1}"#, 1));
    }

    #[test]
    fn whitespace_goes_only_outside_strings() {
        let text = kept_text(
            b"{\"x\":{ \"s\" : \"a  b\\t\" , \"k e y\" :[ 1 ,2 ] }}",
            "$.x",
        );
        assert_eq!(text.as_str(), r#"{"s":"a  b\t","k e y":[1,2]}"#);
    }

    #[test]
    fn a_kept_text_is_unkeepable_where_its_tree_was() {
        for body in [
            br#"{"x":[1e400]}"#.as_slice(),
            br#"{"x":{"a":1e400,"a":1}}"#,
            br#"{"x":["\ud800"]}"#,
            br#"{"x":[18446744073709551616]}"#,
            br#"{"x":{"\ud800":1}}"#,
        ] {
            let text = String::from_utf8_lossy(body);
            assert_eq!(found(body, "$.x"), Ok(Found::Unkeepable), "{text}");
            let tree = wanted(body, "$.x", Want::Whole(u64::MAX));
            assert_eq!(tree, Ok(Found::Unkeepable), "{text}");
        }
    }

    #[test]
    fn a_whole_comparison_still_builds_a_tree() {
        let got = wanted(br#"{"x":[1]}"#, "$.x", Want::Whole(64));
        assert!(matches!(got, Ok(Found::Value(_))));
    }

    #[test]
    fn a_stored_text_reads_back_as_the_tree_it_replaced() {
        let body = br#"{"x":{"a":[1,2.5,"s",null,true],"b":{"a":1,"a":2}}}"#;
        let text = kept_text(body, "$.x");
        assert_eq!(tree(&text), built_tree(body, "$.x"));
        let value = JsonValue::Array(vec![JsonValue::String("\u{e9}\n".into()), int_value(-1)]);
        assert_eq!(tree(&JsonText::from_value(&value).unwrap()), value);
    }

    #[test]
    fn one_read_answers_every_want() {
        let (b, whole, a) = (path("$.a.b"), path("$"), path("$.a"));
        let wants = [
            (&b, Want::Keep(1)),
            (&whole, Want::Look),
            (&a, Want::Whole(10)),
            (&b, Want::Look),
        ];
        assert_eq!(
            read(br#"{"a":{"b":7}}"#, &wants),
            Ok(vec![
                int(7),
                Found::Object,
                Found::Value(object(&[("b", 7)])),
                int(7)
            ])
        );
    }
}
