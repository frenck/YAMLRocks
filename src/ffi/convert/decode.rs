use std::collections::HashMap;
use std::path::PathBuf;

use pyo3::exceptions::{PyException, PyTypeError};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyDate, PyDateTime, PyDelta, PyDict, PyFloat, PyString, PyTuple, PyTzInfo};

use crate::decode::merge::{is_merge_key, waiting_merge};
use crate::decode::Value;
use crate::fallible::{self, OutOfMemory};
use crate::ffi::errors;
use crate::ffi::types::YAMLRocksTag;
use crate::merge_plan::Merge;
use crate::resolver::timestamp::Timestamp;
use crate::scanner::Span;

use super::merge::{merge_size, DictTree};
use super::TagPolicy;

/// Build a Python `datetime.date`/`datetime.datetime` from a resolved timestamp.
/// A date-only value becomes a `date`; a date-time becomes a `datetime`, naive
/// when no zone was given and timezone-aware (a fixed `datetime.timezone`) when
/// an offset or `Z` was. Shared by the fast path and the round-trip AST path.
///
/// This goes through the datetime C API, which runs no Python code, so a
/// timestamp nested past the thread's own stack still reads (see
/// [`crate::stack::on_grown_segment`]).
pub(crate) fn timestamp_to_py(py: Python<'_>, ts: &Timestamp) -> PyResult<Py<PyAny>> {
    match ts {
        Timestamp::Date { year, month, day } => {
            Ok(PyDate::new(py, *year, *month, *day)?.into_any().unbind())
        }
        Timestamp::DateTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            microsecond,
            offset_minutes,
        } => {
            let tz = match offset_minutes {
                None => None,
                Some(offset) => {
                    let delta = PyDelta::new(py, 0, offset * 60, 0, true)?;
                    Some(PyTzInfo::fixed_offset(py, delta)?)
                }
            };
            let dt = PyDateTime::new(
                py,
                *year,
                *month,
                *day,
                *hour,
                *minute,
                *second,
                *microsecond,
                tz.as_ref(),
            )?;
            Ok(dt.into_any().unbind())
        }
    }
}

// -- Value -> Python (fast path) --

/// What the load's tag handlers make of `inner`, the object of a node under
/// `tag`. An error one raises is placed at `start`, where the node starts, in
/// one of `files` (see [`errors::place_callback_error`]).
pub(crate) fn resolve_tagged(
    py: Python<'_>,
    tag: &str,
    inner: Py<PyAny>,
    tags: TagPolicy<'_, '_>,
    start: Option<Span>,
    files: &[PathBuf],
) -> PyResult<Py<PyAny>> {
    let place = |error| errors::place_callback_error(py, error, start, files);
    let too_deep = crate::stack::on_grown_segment();

    // Canonicalize a verbatim `!<uri>` to its bare URI for a registry lookup and
    // the handler callback, so both see the resolved tag (`tag:example.com,2020:foo`),
    // matching `%TAG`-shorthand expansion. A passthrough `YAMLRocksTag` keeps the
    // original `!<...>` spelling: `dumps`/`validate_tag` require a leading `!`, so a
    // bare URI could not be re-emitted and a load/dump round-trip would break.
    let canonical = crate::decode::canonical_tag(tag);
    if let Some(registry) = tags.registry {
        if let Some(func) = registry.get_item(canonical)? {
            if too_deep {
                return Err(errors::too_deep_to_read(py, start, files));
            }
            return Ok(func.call1((inner,)).map_err(place)?.unbind());
        }
    }
    if let Some(handler) = tags.handler {
        if too_deep {
            return Err(errors::too_deep_to_read(py, start, files));
        }
        return Ok(handler.call1((canonical, inner)).map_err(place)?.unbind());
    }
    if tags.passthrough {
        return Ok(YAMLRocksTag {
            tag: tag.to_owned(),
            value: inner,
        }
        .into_pyobject(py)?
        .into_any()
        .unbind());
    }
    Ok(inner)
}

/// A document-local cache of interned mapping keys: each distinct key string is
/// interned once and reused for every later occurrence within the same document.
/// Real configs repeat keys heavily (`name`, `platform`, ...), so this turns the
/// per-occurrence CPython intern-table lookup (hash + dict op) into a cheap local
/// hit, while still handing back an *interned* object so the caller's later
/// `data["key"]` lookups keep interning's speed. Keyed by the source slice, which
/// lives as long as the `Value` tree being materialized.
type KeyCache<'tree> = std::collections::HashMap<&'tree str, Py<PyAny>, ahash::RandomState>;

/// Scratch state shared by one fast-path conversion: the interned-key cache, a
/// stack of converted sequence items, and the budget of the merges that wait
/// for tag handlers.
///
/// A sequence's children are converted onto `items` first and only then moved
/// into a new list, so the list is never observable half built. A list is
/// GC-tracked from the moment `PyList_New` returns, and a tag callback (or, on a
/// free-threaded build, another thread) can find it through `gc.get_objects()`:
/// reading a NULL slot there crashes, and a `clear()` there turns the next
/// `PyList_SET_ITEM` into a write through a stale index. One stack serves the
/// whole tree (a nested sequence pushes above its parent's items and drains back
/// down to where it started), so once it has grown this costs no allocation per
/// sequence. A sequence of plain scalars, the common case, needs none of this:
/// see [`plain_scalar_list`].
struct Scratch<'tree> {
    keys: KeyCache<'tree>,
    items: Vec<Py<PyAny>>,
    /// The entries the merges of the document still may copy (see
    /// [`merged_mapping`]).
    merge_copies_left: usize,
    /// Whether this converts what a tag handler gets inside a collection key,
    /// whose nesting is measured already (see [`value_to_hashable_key`]).
    in_key: bool,
}

impl Scratch<'_> {
    fn new() -> Self {
        Self {
            // Pre-sized so typical documents (a few dozen distinct keys) fill
            // the cache without a rehash.
            keys: KeyCache::with_capacity_and_hasher(32, ahash::RandomState::default()),
            // Allocated on first use: a document whose sequences hold only
            // plain scalars never needs it.
            items: Vec::new(),
            merge_copies_left: crate::limits::MAX_NODES,
            in_key: false,
        }
    }

    /// Take what merging the `<<` value `source` copies from the budget, or
    /// raise the alias bomb error once it is used up. The value tree has no
    /// positions, so the error says no where.
    fn charge_merge(&mut self, source: &Bound<'_, PyAny>) -> PyResult<()> {
        let copied = merge_size(source, &mut HashMap::new());
        match self.merge_copies_left.checked_sub(copied) {
            Some(left) => {
                self.merge_copies_left = left;
                Ok(())
            }
            None => Err(errors::YAMLRocksParseError::new_err(
                crate::decode::TOO_MANY_NODES,
            )),
        }
    }
}

/// Convert a [`Value`] to Python, applying `tags` to custom-tagged nodes.
///
/// Grows the native stack on demand so a deeply nested tree (bounded by
/// `MAX_DEPTH`) cannot overflow a small thread stack during conversion; the
/// recursion re-enters here at each level. See [`crate::stack`].
pub fn value_to_python_with(
    py: Python<'_>,
    value: &Value<'_>,
    tags: TagPolicy<'_, '_>,
) -> PyResult<Py<PyAny>> {
    value_to_python_cached(py, value, tags, &mut Scratch::new(), 0)
}

/// Convert every document of a multi-document stream to Python, sharing one
/// interned-key cache across all of them.
///
/// The same mapping keys recur in every document of a stream (config exports,
/// log records, Kubernetes manifests), so interning each distinct key once for
/// the whole stream, rather than once per document, turns every later occurrence
/// into a cheap local cache hit instead of a fresh CPython intern (a hash plus an
/// intern-table probe). The cache is keyed by string content, so a key at a
/// different byte offset in a later document still hits. All documents borrow the
/// same input for the call's duration, so the cached key slices stay valid.
pub fn value_to_python_stream(
    py: Python<'_>,
    docs: &[Value<'_>],
    tags: TagPolicy<'_, '_>,
) -> PyResult<Vec<Py<PyAny>>> {
    let mut scratch = Scratch::new();
    fallible::collect(docs.iter().map(|doc| {
        // The merge budget is per document, as the node budget is.
        scratch.merge_copies_left = crate::limits::MAX_NODES;
        value_to_python_cached(py, doc, tags, &mut scratch, 0)
    }))
}

fn value_to_python_cached<'tree>(
    py: Python<'_>,
    value: &'tree Value<'_>,
    tags: TagPolicy<'_, '_>,
    scratch: &mut Scratch<'tree>,
    depth: usize,
) -> PyResult<Py<PyAny>> {
    // Checking the remaining stack costs a TLS lookup, so guard every eighth
    // level rather than every one: eight conversion frames stay far below the
    // guard's `RED_ZONE` headroom, keeping the overflow invariant intact.
    if depth & 7 == 0 {
        crate::stack::guard(|| value_to_python_inner(py, value, tags, scratch, depth))
    } else {
        value_to_python_inner(py, value, tags, scratch, depth)
    }
}

fn value_to_python_inner<'tree>(
    py: Python<'_>,
    value: &'tree Value<'_>,
    tags: TagPolicy<'_, '_>,
    scratch: &mut Scratch<'tree>,
    depth: usize,
) -> PyResult<Py<PyAny>> {
    // An anchor and each alias to it share one node, but each converts to a
    // Python object of its own, as it would written out in full.
    let obj = match value.resolved() {
        Value::Null => py.None(),
        Value::Bool(b) => b.into_pyobject(py)?.to_owned().into_any().unbind(),
        Value::Int(i) => i.into_pyobject(py)?.into_any().unbind(),
        Value::BigInt(s) => super::py_int_from_literal(py, s)?,
        Value::Float(f) => PyFloat::new(py, *f).into_any().unbind(),
        Value::String(s) | Value::PlainTimestamp(s) => PyString::new(py, s).into_any().unbind(),
        Value::Timestamp(ts) => timestamp_to_py(py, ts)?,
        // Most sequences hold only plain scalars, which are converted straight
        // into the list's slots. Anything else (a nested collection, a tag) may
        // run Python, so its children go through the scratch stack first.
        Value::Sequence(items) if items.iter().all(is_plain_scalar) => {
            plain_scalar_list(py, items)?
        }
        Value::Sequence(items) => collection_list(py, items, tags, scratch, depth)?,
        Value::Mapping(pairs) => {
            // SAFETY: `PyDict_New` returns a new empty dict; `from_owned_ptr_or_err`
            // takes ownership (or raises on null).
            let dict = unsafe { Bound::from_owned_ptr_or_err(py, ffi::PyDict_New())? };
            for (key, val) in pairs {
                // Intern string keys: YAML configs reuse the same keys heavily
                // (such as "name" and "platform"), so interning shares one
                // object and speeds up later dict lookups. The document-local
                // cache interns each distinct key once and reuses it for the
                // rest of the tree. An alias key is the key it names.
                let key = key.resolved();
                let py_key = match key {
                    Value::String(s) => match scratch.keys.get(s.as_ref()) {
                        Some(cached) => cached.clone_ref(py),
                        None => {
                            let interned = PyString::intern(py, s).into_any().unbind();
                            fallible::insert(
                                &mut scratch.keys,
                                s.as_ref(),
                                interned.clone_ref(py),
                            )?;
                            interned
                        }
                    },
                    other => other_key(py, other, tags, scratch, depth)?,
                };
                let py_val = value_to_python_cached(py, val, tags, scratch, depth + 1)?;
                // `PyDict_SetItem` does not steal references; it increments its
                // own on success, so our `py_key`/`py_val` are released when they
                // drop at the end of the iteration.
                // SAFETY: all three pointers are live Python objects.
                let rc =
                    unsafe { ffi::PyDict_SetItem(dict.as_ptr(), py_key.as_ptr(), py_val.as_ptr()) };
                if rc != 0 {
                    return Err(dict_insert_error(py, key, py_key.bind(py), tags));
                }
            }
            dict.into_any().unbind()
        }
        Value::Tagged(tag, inner) => match waiting_merge(tag, inner) {
            Some(pairs) => merged_mapping(py, pairs, tags, scratch, depth)?,
            None => {
                let inner_py = value_to_python_cached(py, inner, tags, scratch, depth + 1)?;
                resolve_tagged(py, tag.as_str(), inner_py, tags, inner.start, &[])?
            }
        },
        Value::Shared(_) => unreachable!("resolved above"),
    };
    Ok(obj)
}

/// The mapping key `key`, resolved and not a string, as Python.
#[inline(always)]
fn other_key<'tree>(
    py: Python<'_>,
    key: &'tree Value<'_>,
    tags: TagPolicy<'_, '_>,
    scratch: &mut Scratch<'tree>,
    depth: usize,
) -> PyResult<Py<PyAny>> {
    match key {
        // A collection used as a key is unhashable as a Python `list`/`dict`;
        // convert it to its hashable counterpart (a sequence becomes a tuple,
        // a mapping a tuple of pairs). So is one under a custom tag, unless a
        // tag handler turns it into something else.
        Value::Sequence(_) | Value::Mapping(_) => {
            value_to_hashable_key(py, key, tags, scratch.in_key)
        }
        Value::Tagged(_, inner)
            if matches!(inner.resolved(), Value::Sequence(_) | Value::Mapping(_)) =>
        {
            value_to_hashable_key(py, key, tags, scratch.in_key)
        }
        other => value_to_python_cached(py, other, tags, scratch, depth + 1),
    }
}

/// The mapping `pairs`, whose `<<` merges waited for its tag handlers (see
/// [`waiting_merge`]), as a `dict`. It merges as it converts, over the
/// objects (see [`super::merge`]), so a source merges as what its handler
/// made of it.
///
/// Each place an alias names such a mapping converts it again, as every
/// alias converts to objects of its own, and so merges it again. A chain of
/// anchors each merging the one before repeats the merges below every link,
/// which is cubic in its length, so what these merges copy is charged to a
/// budget the size of the node budget. That refuses a chain of one-key links
/// past about 390 of them, where the AST reads, which share one object per
/// anchor, take any chain the node budget does.
#[inline(never)]
fn merged_mapping<'tree>(
    py: Python<'_>,
    pairs: &'tree [(Value<'_>, Value<'_>)],
    tags: TagPolicy<'_, '_>,
    scratch: &mut Scratch<'tree>,
    depth: usize,
) -> PyResult<Py<PyAny>> {
    // A frame of its own between two conversion levels, which the
    // conversion's guard every eighth level does not count on.
    crate::stack::guard(|| {
        let mut tree = DictTree(PyDict::new(py));
        let mut merge = Merge::new(&mut tree);
        for (key, value) in pairs {
            if is_merge_key(key) {
                let source = value_to_python_cached(py, value, tags, scratch, depth + 1)?;
                let source = source.into_bound(py);
                scratch.charge_merge(&source)?;
                merge
                    .merge(source, || Ok(PyString::intern(py, "<<").into_any()))
                    .map_err(|error| dict_key_error(py, error, || Ok(None), &[]))?;
            } else {
                // Interned past the key cache: the same objects, and the
                // cache stays in line in the conversion of every other
                // mapping.
                let py_key = match key.resolved() {
                    Value::String(s) => PyString::intern(py, s).into_any(),
                    other => other_key(py, other, tags, scratch, depth)?.into_bound(py),
                };
                let py_value = value_to_python_cached(py, value, tags, scratch, depth + 1)?;
                merge
                    .write(py_key.clone(), py_value.into_bound(py))
                    .map_err(|error| {
                        dict_key_error(py, error, || tag_at_fault(key, &py_key, tags, false), &[])
                    })?;
            }
        }
        Ok(tree.0.into_any().unbind())
    })
}

/// Whether `value` is a plain scalar: one whose conversion only calls a CPython
/// constructor for `str`, `int` or `float` (or hands out `None`/`True`/`False`).
/// Such a conversion never runs Python code, never allocates a GC-tracked
/// object and never detaches the thread, which is what lets
/// [`plain_scalar_list`] fill a list in place. A big integer is left out: its
/// conversion can raise and clear an exception. An anchored or aliased
/// scalar counts too: it is the scalar it shares.
fn is_plain_scalar(value: &Value<'_>) -> bool {
    matches!(
        value.resolved(),
        Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::String(_)
    )
}

/// Convert a plain scalar (see [`is_plain_scalar`]) with the raw CPython
/// constructors, returning a new reference, or NULL with the Python error set
/// when the allocation fails.
///
/// PyO3's safe constructors are not used here on purpose: on a NULL result
/// they report the error through `sys.unraisablehook` before panicking, which
/// runs Python while [`plain_scalar_list`] holds a list with NULL slots.
///
/// # Safety
///
/// The caller must be attached to the interpreter and `value` must satisfy
/// [`is_plain_scalar`].
#[inline]
unsafe fn plain_scalar_new_ref(value: &Value<'_>) -> *mut ffi::PyObject {
    // SAFETY: the caller is attached, so the singletons and the constructors
    // may be used; each call returns a new (or NULL) reference.
    unsafe {
        match value.resolved() {
            Value::Null => ffi::Py_NewRef(ffi::Py_None()),
            Value::Bool(true) => ffi::Py_NewRef(ffi::Py_True()),
            Value::Bool(false) => ffi::Py_NewRef(ffi::Py_False()),
            Value::Int(i) => ffi::PyLong_FromLongLong(*i),
            Value::Float(f) => ffi::PyFloat_FromDouble(*f),
            Value::String(s) => {
                ffi::PyUnicode_FromStringAndSize(s.as_ptr().cast(), s.len() as ffi::Py_ssize_t)
            }
            _ => unreachable!("caller checked is_plain_scalar"),
        }
    }
}

/// Build a list of plain scalars (see [`is_plain_scalar`]), converting each
/// one straight into its slot.
///
/// This is the common case and skips the scratch stack entirely. It is sound
/// only because no conversion in the fill loop can run Python code, trigger a
/// garbage collection or reach a point where another thread could stop the
/// world, so nothing can observe the list while a slot is still NULL. That
/// includes the failure path: a constructor that runs out of memory returns
/// NULL, and the error is fetched and returned without calling into Python.
///
/// Kept out of line, like [`collection_list`], so the per-value dispatch in
/// `value_to_python_inner` stays small.
#[inline(never)]
fn plain_scalar_list(py: Python<'_>, items: &[Value<'_>]) -> PyResult<Py<PyAny>> {
    // SAFETY: `PyList_New` returns a new list of `items.len()` NULL slots;
    // `from_owned_ptr_or_err` takes ownership (or raises on null). On an early
    // return below, dropping the list releases the slots filled so far, and
    // CPython's list deallocator tolerates the NULL ones.
    let list = unsafe {
        Bound::from_owned_ptr_or_err(py, ffi::PyList_New(items.len() as ffi::Py_ssize_t))?
    };

    for (i, item) in items.iter().enumerate() {
        // SAFETY: `py` proves we are attached, and the caller checked that
        // every item is a plain scalar.
        let child = unsafe { plain_scalar_new_ref(item) };
        if child.is_null() {
            return Err(PyErr::fetch(py));
        }

        // SAFETY: `i` is in bounds (< len) and each slot is filled exactly once.
        // Only plain scalar conversions run between `PyList_New` and this
        // store, so the list has not been observable (see above).
        // `PyList_SET_ITEM` steals the new reference in `child`.
        unsafe {
            ffi::PyList_SET_ITEM(list.as_ptr(), i as ffi::Py_ssize_t, child);
        }
    }
    Ok(list.into_any().unbind())
}

/// Build a list whose items are not all plain scalars (a nested collection, a
/// tag, a timestamp), any of which may run Python while it converts.
///
/// Every child is converted onto the scratch stack before the list exists, and
/// the list is then created and filled with no Python call in between. See
/// [`Scratch`].
#[inline(never)]
fn collection_list<'tree>(
    py: Python<'_>,
    items: &'tree [Value<'_>],
    tags: TagPolicy<'_, '_>,
    scratch: &mut Scratch<'tree>,
    depth: usize,
) -> PyResult<Py<PyAny>> {
    // A failing child abandons the whole conversion, and the items already
    // pushed are released when the scratch state drops.
    let base = scratch.items.len();
    // Reserve the whole sequence at once: growing by doubling would copy the
    // stack repeatedly for a long sequence.
    scratch
        .items
        .try_reserve(items.len())
        .map_err(OutOfMemory::from)?;
    for item in items {
        let child = value_to_python_cached(py, item, tags, scratch, depth + 1)?;
        scratch.items.push(child);
    }

    // Build the list with the exact final size, then move the children in with
    // `PyList_SET_ITEM` (which steals the reference). This avoids the repeated
    // reallocation and per-append bounds and refcount work of `list.append`.
    let len = items.len();
    debug_assert_eq!(scratch.items.len(), base + len);
    // SAFETY: `PyList_New` returns a new list of `len` NULL slots;
    // `from_owned_ptr_or_err` takes ownership (or raises on null).
    let list =
        unsafe { Bound::from_owned_ptr_or_err(py, ffi::PyList_New(len as ffi::Py_ssize_t))? };

    // SAFETY: the scratch stack holds exactly the `len` owned children above
    // `base`, so each read is in bounds and slot `i < len` is filled exactly
    // once. Each `PyList_SET_ITEM` steals the reference it is handed, and
    // `set_len` then forgets the moved-from entries without releasing them.
    // From `PyList_New` to the last store nothing runs Python or allocates a
    // Python object, so no callback, finalizer or garbage collection can reach
    // the list while a slot is NULL, and on a free-threaded build there is no
    // safe point at which another thread could stop the world to inspect it.
    unsafe {
        let children = scratch.items.as_ptr().add(base);
        for i in 0..len {
            let child = children.add(i).read();
            ffi::PyList_SET_ITEM(list.as_ptr(), i as ffi::Py_ssize_t, child.into_ptr());
        }
        scratch.items.set_len(base);
    }
    Ok(list.into_any().unbind())
}

/// The error to raise after `PyDict_SetItem` failed on `key`, read as `object`,
/// while building a mapping (see [`dict_key_error`]).
#[cold]
#[inline(never)]
fn dict_insert_error(
    py: Python<'_>,
    key: &Value<'_>,
    object: &Bound<'_, PyAny>,
    tags: TagPolicy<'_, '_>,
) -> PyErr {
    let original = PyErr::fetch(py);
    dict_key_error(py, original, || tag_at_fault(key, object, tags, false), &[])
}

/// Where the tag starts that keeps `key`, read as `object`, out of a `dict`.
/// Only what a tag handler returns can, as every other part of a key reads as
/// something hashable.
///
/// A handler that made the whole key is the one. Of those that made a part of
/// it (`is_part`), it is the one whose object does not hash.
fn tag_at_fault(
    key: &Value<'_>,
    object: &Bound<'_, PyAny>,
    tags: TagPolicy<'_, '_>,
    is_part: bool,
) -> PyResult<Option<Span>> {
    crate::stack::guard(|| {
        match key.resolved() {
            Value::Tagged(tag, inner) if tags.handles(tag)? => {
                if !is_part || fails_to_hash(object)? {
                    return Ok(inner.start);
                }
            }
            Value::Tagged(_, inner) => return tag_at_fault(inner, object, tags, is_part),
            Value::Sequence(items) => {
                for (item, part) in items.iter().zip(object.cast::<PyTuple>()?) {
                    if let Some(start) = tag_at_fault(item, &part, tags, true)? {
                        return Ok(Some(start));
                    }
                }
            }
            Value::Mapping(pairs) => {
                for ((key, value), entry) in pairs.iter().zip(object.cast::<PyTuple>()?) {
                    for (index, node) in [key, value].into_iter().enumerate() {
                        let part = entry.get_item(index)?;
                        if let Some(start) = tag_at_fault(node, &part, tags, true)? {
                            return Ok(Some(start));
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(None)
    })
}

/// Whether hashing `object`, part of a key that failed, raises. What is not an
/// error, such as a `KeyboardInterrupt`, is the caller's to see.
pub(crate) fn fails_to_hash(object: &Bound<'_, PyAny>) -> PyResult<bool> {
    match object.hash() {
        Ok(_) => Ok(false),
        Err(error) if error.is_instance_of::<PyException>(object.py()) => Ok(true),
        Err(interrupt) => Err(interrupt),
    }
}

/// The error to raise for `original`, raised putting a key into a mapping.
///
/// A key can be unhashable (a tag callback may return a `list`), which CPython
/// reports as a `TypeError`; only that one becomes a clean decode error, with
/// the original kept as its cause. Anything else, such as a `KeyboardInterrupt`
/// or a `MemoryError` raised from a key's `__hash__` or `__eq__`, says nothing
/// about the document and propagates unchanged.
///
/// `start` finds the place of the key at fault, in one of `files`. An error
/// while it looks leaves the key without a place, and an interrupt goes before
/// the error it was to place. A YAMLRocks
/// error a key raises is placed there too, as any from a tag handler is (see
/// [`errors::place_callback_error`]).
pub(crate) fn dict_key_error(
    py: Python<'_>,
    original: PyErr,
    start: impl FnOnce() -> PyResult<Option<Span>>,
    files: &[PathBuf],
) -> PyErr {
    let error = if original.is_instance_of::<PyTypeError>(py) {
        let error = errors::decode_message("mapping key is not hashable in Python");
        error.set_cause(py, Some(original));
        error
    } else if original.is_instance_of::<errors::YAMLRocksError>(py) {
        original
    } else {
        return original;
    };

    let start = match start() {
        Ok(start) => start,
        Err(failure) if failure.is_instance_of::<PyException>(py) => None,
        Err(interrupt) => return interrupt,
    };
    errors::place_callback_error(py, error, start, files)
}

/// Convert a [`Value`] used as a mapping key into a *hashable* Python object.
///
/// YAML allows a collection (sequence or mapping) to be a mapping key, but a
/// Python `list`/`dict` is unhashable and cannot index a `dict`. A sequence is
/// rendered as a `tuple`, and a mapping as a `tuple` of `(key, value)` tuples
/// (preserving order), recursively, so nested collection keys are hashable too.
/// A `tuple` is used for the mapping (rather than a `frozenset`) so the key
/// survives a `dumps`/`loads` round-trip: a `frozenset` re-serializes as a
/// sequence, which would reload as a `tuple` and no longer compare equal.
///
/// A custom tag the policy does not handle is transparent, so a tagged
/// collection key converts as it would untagged. A handled tag, and every
/// scalar, falls back to the ordinary conversion.
///
/// Aliases can nest a key deeper than anything the parser reads, and Python
/// hashes a tuple by recursing into it, so a key nested past
/// [`crate::limits::MAX_DEPTH`] raises the error the parser raises for
/// nesting that deep. The value tree has no positions, so it says no where.
/// That goes for what a tag handler gets too, as it can return a tuple at every
/// level. A key is measured whole, so one inside it (`in_key`) is not again.
fn value_to_hashable_key(
    py: Python<'_>,
    value: &Value<'_>,
    tags: TagPolicy<'_, '_>,
    in_key: bool,
) -> PyResult<Py<PyAny>> {
    if !in_key && nests_deeper_than(value, crate::limits::MAX_DEPTH) {
        return Err(crate::ffi::errors::YAMLRocksParseError::new_err(format!(
            "maximum nesting depth ({}) exceeded",
            crate::limits::MAX_DEPTH
        )));
    }

    key_part(py, value, tags)
}

/// Whether `value` nests more than `levels` levels, itself included, with its
/// aliases written out. A level is a YAML level, as the parser counts it: an
/// alias and a tag are none of their own.
fn nests_deeper_than(value: &Value<'_>, levels: usize) -> bool {
    if levels == 0 {
        return true;
    }

    crate::stack::guard(|| match value.resolved() {
        Value::Sequence(items) => items.iter().any(|item| nests_deeper_than(item, levels - 1)),
        Value::Mapping(pairs) => pairs.iter().any(|(key, value)| {
            nests_deeper_than(key, levels - 1) || nests_deeper_than(value, levels - 1)
        }),
        Value::Tagged(_, inner) => nests_deeper_than(inner, levels),
        _ => false,
    })
}

/// [`value_to_hashable_key`] for a part of a key that is measured.
fn key_part(py: Python<'_>, value: &Value<'_>, tags: TagPolicy<'_, '_>) -> PyResult<Py<PyAny>> {
    // Complex keys are rare, so unlike the value conversion above this guards
    // every level.
    crate::stack::guard(|| key_part_inner(py, value, tags))
}

fn key_part_inner(
    py: Python<'_>,
    value: &Value<'_>,
    tags: TagPolicy<'_, '_>,
) -> PyResult<Py<PyAny>> {
    let obj = match value.resolved() {
        Value::Sequence(items) => {
            let elems = items
                .iter()
                .map(|item| key_part(py, item, tags))
                .collect::<PyResult<Vec<_>>>()?;
            PyTuple::new(py, elems)?.into_any().unbind()
        }
        Value::Mapping(pairs) => {
            let entries = pairs
                .iter()
                .map(|(k, v)| {
                    let key = key_part(py, k, tags)?;
                    let val = key_part(py, v, tags)?;
                    Ok(PyTuple::new(py, [key, val])?.into_any().unbind())
                })
                .collect::<PyResult<Vec<Py<PyAny>>>>()?;
            PyTuple::new(py, entries.iter())?.into_any().unbind()
        }
        Value::Tagged(tag, inner) if !tags.handles(tag)? => key_part(py, inner, tags)?,
        other => {
            let mut scratch = Scratch::new();
            scratch.in_key = true;
            value_to_python_cached(py, other, tags, &mut scratch, 0)?
        }
    };
    Ok(obj)
}
