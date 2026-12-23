//! Allocation that reports running out of memory instead of aborting.
//!
//! The standard collections abort the process when an allocation fails, and
//! stable Rust has no way to change that. A Python caller under a memory limit
//! (`ulimit -v`, a container) then loses its interpreter where it should get a
//! `MemoryError`. So whatever grows with the input reserves its room through
//! here first: the large vectors, texts, tables and output buffers.
//! [`OutOfMemory`] travels the error path each of them has already, and
//! `crate::ffi` raises it as `MemoryError`.
//!
//! This does not cover everything. A small allocation of its own (a box, an
//! `Arc`, a short text) still aborts when it is the one that fails, and PyO3
//! panics when Python has no memory for an object.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet, TryReserveError};
use std::hash::{BuildHasher, Hash};
use std::ops::Deref;

/// An allocation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfMemory;

impl From<TryReserveError> for OutOfMemory {
    fn from(_: TryReserveError) -> Self {
        Self
    }
}

/// Make room for one more item in `items`, so the `push` after it does not
/// allocate. Grows by doubling, as `push` does. Kept apart from the `push`: a
/// caller can then hold on to an item there is no room for, and release it
/// without recursing when it is deep (see [`crate::stack`]).
#[inline(always)]
pub(crate) fn make_room<T>(items: &mut Vec<T>) -> Result<(), OutOfMemory> {
    if items.len() == items.capacity() {
        return grow(items, 1);
    }
    Ok(())
}

/// Append `item` to `items`.
#[inline(always)]
pub(crate) fn push<T>(items: &mut Vec<T>, item: T) -> Result<(), OutOfMemory> {
    make_room(items)?;
    items.push(item);
    Ok(())
}

#[cold]
#[inline(never)]
fn grow<T>(items: &mut Vec<T>, additional: usize) -> Result<(), OutOfMemory> {
    Ok(items.try_reserve(additional)?)
}

/// An empty `Vec` with room for exactly `capacity` items.
pub(crate) fn with_capacity<T>(capacity: usize) -> Result<Vec<T>, OutOfMemory> {
    let mut items = Vec::new();
    items.try_reserve_exact(capacity)?;
    Ok(items)
}

/// Collect `items`, up to the first error.
pub(crate) fn collect<T, E: From<OutOfMemory>>(
    items: impl ExactSizeIterator<Item = Result<T, E>>,
) -> Result<Vec<T>, E> {
    let mut collected = with_capacity(items.len())?;
    for item in items {
        push(&mut collected, item?)?;
    }
    Ok(collected)
}

/// Collect `items`, which cannot fail themselves.
pub(crate) fn gather<T>(items: impl ExactSizeIterator<Item = T>) -> Result<Vec<T>, OutOfMemory> {
    collect(items.map(Ok))
}

/// An owned copy of `text`.
pub(crate) fn copy_text(text: &str) -> Result<String, OutOfMemory> {
    let mut copy = String::new();
    copy.try_reserve_exact(text.len())?;
    copy.push_str(text);
    Ok(copy)
}

/// `text` as an owned string, copied when it is borrowed.
pub(crate) fn into_owned(text: Cow<'_, str>) -> Result<String, OutOfMemory> {
    match text {
        Cow::Borrowed(text) => copy_text(text),
        Cow::Owned(text) => Ok(text),
    }
}

/// An owned copy of `bytes`.
pub(crate) fn copy_bytes(bytes: &[u8]) -> Result<Vec<u8>, OutOfMemory> {
    let mut copy = with_capacity(bytes.len())?;
    copy.extend_from_slice(bytes);
    Ok(copy)
}

/// Append `text` to `buffer`.
#[inline]
pub(crate) fn push_text(buffer: &mut String, text: &str) -> Result<(), OutOfMemory> {
    buffer.try_reserve(text.len())?;
    buffer.push_str(text);
    Ok(())
}

/// Append `character` to `buffer`.
#[inline]
pub(crate) fn push_char(buffer: &mut String, character: char) -> Result<(), OutOfMemory> {
    buffer.try_reserve(character.len_utf8())?;
    buffer.push(character);
    Ok(())
}

/// Append `count` line feeds to `buffer`.
pub(crate) fn push_line_feeds(buffer: &mut String, count: u32) -> Result<(), OutOfMemory> {
    buffer.try_reserve(count as usize)?;
    buffer.extend(std::iter::repeat_n('\n', count as usize));
    Ok(())
}

/// Insert `key` into `map`, returning the value it replaces.
#[inline]
pub(crate) fn insert<K: Eq + Hash, V, S: BuildHasher>(
    map: &mut HashMap<K, V, S>,
    key: K,
    value: V,
) -> Result<Option<V>, OutOfMemory> {
    map.try_reserve(1)?;
    Ok(map.insert(key, value))
}

/// Add `item` to `set`, returning whether it is new.
#[inline]
pub(crate) fn insert_item<T: Eq + Hash, S: BuildHasher>(
    set: &mut HashSet<T, S>,
    item: T,
) -> Result<bool, OutOfMemory> {
    set.try_reserve(1)?;
    Ok(set.insert(item))
}

/// The bytes an encoder writes.
///
/// It remembers a write there was no room for and drops it, so the emitters,
/// which write from a few hundred places and have no other way to fail, need
/// no error path of their own. [`Output::into_bytes`] is the only way to the
/// finished text, and gives the error instead when a write was dropped. Until
/// then the text can be missing parts, so a reader of it must not count on a
/// write before it having happened.
#[derive(Debug, Default)]
pub(crate) struct Output {
    bytes: Vec<u8>,
    failed: Cell<bool>,
}

impl Output {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        let mut output = Self::default();
        output.has_room(capacity);
        output
    }

    /// The text, or the error when part of it did not fit.
    pub(crate) fn into_bytes(self) -> Result<Vec<u8>, OutOfMemory> {
        if self.failed.get() {
            return Err(OutOfMemory);
        }
        Ok(self.bytes)
    }

    /// Whether `additional` more bytes fit, after growing if they need to.
    #[inline(always)]
    fn has_room(&mut self, additional: usize) -> bool {
        additional <= self.bytes.capacity() - self.bytes.len() || self.grow(additional)
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, additional: usize) -> bool {
        // Asked for only until it fails: the emitters write on, and a failing
        // request for every character of a long text takes minutes.
        if !self.failed.get() && grow(&mut self.bytes, additional).is_err() {
            self.fail();
        }
        !self.failed.get()
    }

    /// Record a write that got lost, for one a caller had no room to make, or
    /// a question about the text it had no memory to answer.
    pub(crate) fn fail(&self) {
        self.failed.set(true);
    }

    #[inline]
    pub(crate) fn push(&mut self, byte: u8) {
        if self.has_room(1) {
            self.bytes.push(byte);
        }
    }

    #[inline]
    pub(crate) fn extend_from_slice(&mut self, bytes: &[u8]) {
        if self.has_room(bytes.len()) {
            self.bytes.extend_from_slice(bytes);
        }
    }

    #[inline]
    pub(crate) fn push_str(&mut self, text: &str) {
        self.extend_from_slice(text.as_bytes());
    }

    #[inline]
    pub(crate) fn push_char(&mut self, character: char) {
        self.push_str(character.encode_utf8(&mut [0; 4]));
    }

    /// Append `count` spaces.
    #[inline]
    pub(crate) fn push_spaces(&mut self, count: usize) {
        if self.has_room(count) {
            self.bytes.resize(self.bytes.len() + count, b' ');
        }
    }

    /// Insert `bytes` at `at`, which is within the text.
    pub(crate) fn insert(&mut self, at: usize, bytes: &[u8]) {
        if self.has_room(bytes.len()) {
            self.bytes.splice(at..at, bytes.iter().copied());
        }
    }

    pub(crate) fn truncate(&mut self, length: usize) {
        self.bytes.truncate(length);
    }

    pub(crate) fn pop(&mut self) -> Option<u8> {
        self.bytes.pop()
    }
}

impl Deref for Output {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl std::fmt::Write for Output {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.push_str(text);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{with_capacity, OutOfMemory, Output};

    #[test]
    fn a_capacity_that_cannot_be_reserved_is_an_error() {
        assert_eq!(with_capacity::<u8>(usize::MAX), Err(OutOfMemory));
    }

    #[test]
    fn output_gives_the_error_once_a_write_was_lost() {
        let mut output = Output::with_capacity(4);
        output.push_str("text");
        output.push_spaces(usize::MAX);
        // There is room for this one, but the text has a hole in it by now.
        output.push(b'!');
        assert_eq!(output.into_bytes(), Err(OutOfMemory));
    }

    #[test]
    fn output_holds_what_was_written() {
        let mut output = Output::default();
        output.push_str("é");
        output.push_spaces(2);
        output.extend_from_slice(b"b");
        output.insert(0, b"? ");
        assert_eq!(output.into_bytes(), Ok("? é  b".as_bytes().to_vec()));
    }
}
