//! Conversions between Rust values and Python objects.
//!
//! Split by direction and shape:
//!
//! * [`decode`] turns the fast-path [`Value`](crate::decode::Value) tree into
//!   Python objects, honoring the [`TagPolicy`].
//! * [`annotate`] turns a round-trip AST into annotated `dict`/`list` subclasses
//!   carrying source locations.
//! * [`encode`] turns arbitrary Python objects (datetime, uuid, Decimal, Enum,
//!   dataclasses, and, opt-in, numpy) into a `Value` tree for emission.
//! * [`merge`] applies `<<` merges to the Python objects a load built.
//!
//! The two context types shared across those modules ([`TagPolicy`] and
//! [`EncodeCtx`]) live here.

use std::collections::HashSet;

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString};

use crate::decode::{HandledTags, TagLookup};
use crate::key_text::Reading;

mod annotate;
mod decode;
mod encode;
pub(crate) mod merge;

pub use annotate::{annotate_node, node_to_python_with_tags};
pub(crate) use decode::{dict_key_error, fails_to_hash, resolve_tagged, timestamp_to_py};
pub use decode::{value_to_python_stream, value_to_python_with};
pub use encode::python_to_value;
pub(crate) use encode::{
    bad_serializer_result, datetime_to_value, dict_entries, is_enum, nested_tag_error, numpy_child,
    repeated_key_error, validate_tag, ObjectArena,
};

/// Build a Python `int` from a big integer literal (see
/// [`crate::resolver::bigint`]): decimal, or hex, octal or binary as written.
///
/// Python reads a power-of-two radix in linear time and with no length limit,
/// so a long `0xffff...` loads at any size. Decimal text longer than
/// `sys.get_int_max_str_digits()` (4300 digits by default) is refused with
/// Python's own `ValueError`, the same error PyYAML raises for it: that limit
/// is Python's guard against the quadratic cost of reading decimal, and it is
/// the user's to raise.
pub(crate) fn py_int_from_literal(py: Python<'_>, literal: &str) -> PyResult<Py<PyAny>> {
    let text = std::ffi::CString::new(literal)
        .map_err(|_| pyo3::exceptions::PyValueError::new_err("integer literal holds a NUL"))?;

    // SAFETY: `text` is a valid NUL-terminated C string. Base 0 reads the
    // `0x`/`0o`/`0b` prefix the literal carries, and decimal without one. The
    // result is a new reference, or null with an exception set.
    let ptr = unsafe { pyo3::ffi::PyLong_FromString(text.as_ptr(), std::ptr::null_mut(), 0) };
    if ptr.is_null() {
        return Err(PyErr::fetch(py));
    }

    // SAFETY: `ptr` is a non-null owned reference from `PyLong_FromString`.
    Ok(unsafe { Bound::from_owned_ptr(py, ptr) }.unbind())
}

/// The literal text of a Python `int` too large for an `i64`, for writing it
/// out: its decimal digits, or hex (`0xff...`) when Python refuses to write
/// that many decimal digits (`sys.get_int_max_str_digits()`). Hex reads back
/// as the same integer under both YAML schemas and costs linear time to write.
///
/// `int` must be an exact `int`: a subclass can override `__str__`.
pub(crate) fn int_literal(int: &Bound<'_, PyAny>) -> PyResult<String> {
    match int.str() {
        Ok(decimal) => Ok(decimal.to_string()),
        Err(_) => int.call_method1("__format__", ("#x",))?.extract(),
    }
}

/// How custom-tagged values are surfaced to Python.
///
/// Resolution order for a custom tag: a matching entry in `registry` (a
/// `{tag: func}` mapping whose function receives just the inner value), then the
/// `handler` catch-all `(tag, value)` callback, then passthrough `YAMLRocksTag`
/// objects,
/// and finally the default of dropping the tag and keeping the inner value.
#[derive(Clone, Copy, Default)]
pub struct TagPolicy<'a, 'py> {
    /// Optional `{tag: func}` registry; `func` is called with the inner value.
    pub registry: Option<&'a Bound<'py, PyDict>>,
    /// Optional `tag_handler(tag, value)` callback.
    pub handler: Option<&'a Bound<'py, PyAny>>,
    /// Whether to wrap custom-tagged values in `YAMLRocksTag` objects.
    pub passthrough: bool,
}

impl TagPolicy<'_, '_> {
    /// Whether this policy turns a value under the custom `tag` into one of
    /// its own, rather than dropping the tag and keeping the inner value.
    pub fn handles(&self, tag: &str) -> PyResult<bool> {
        if self.handler.is_some() || self.passthrough {
            return Ok(true);
        }

        match self.registry {
            Some(registry) => registry.contains(crate::decode::canonical_tag(tag)),
            None => Ok(false),
        }
    }

    /// The registry for [`TagPolicy::handled_tags`] to ask, when it decides
    /// which tags resolve: a tag handler resolves them all, and an empty
    /// registry none.
    pub fn registry_lookup(&self) -> Option<RegistryLookup> {
        if self.handler.is_some() {
            return None;
        }

        self.registry
            .filter(|registry| !registry.is_empty())
            .map(|registry| RegistryLookup::new(registry.clone().unbind()))
    }

    /// The custom tags this policy handles, as the decoder takes them, given
    /// its [`TagPolicy::registry_lookup`].
    pub fn handled_tags<'lookup>(
        &self,
        registry: Option<&'lookup RegistryLookup>,
    ) -> HandledTags<'lookup> {
        if self.handler.is_some() {
            return HandledTags::All;
        }

        let registry = registry.map(|lookup| lookup as &dyn TagLookup);
        if self.passthrough {
            return HandledTags::Passthrough { resolved: registry };
        }
        match registry {
            Some(lookup) => HandledTags::Some(lookup),
            None => HandledTags::None,
        }
    }
}

/// A `tags` registry the decoder can ask about a tag with Python detached.
///
/// The question comes up only for a tag on a merge source or on a key checked
/// for duplicates, so the registry's tag names are copied out the first time
/// it is asked, and a load without such a tag never pays for it.
///
/// The copy reads the dict without running any Python code. A plain lookup
/// could call a registry key's `__eq__`, and the decoder may be running on a
/// stack segment [`crate::stack::guard`] grew for deep input, where Python code
/// can abort the interpreter instead of raising. Only `str` keys are copied:
/// a tag is a string, so no other key names one.
pub struct RegistryLookup {
    registry: Py<PyDict>,
    names: std::sync::OnceLock<HashSet<String>>,
}

impl RegistryLookup {
    fn new(registry: Py<PyDict>) -> Self {
        Self {
            registry,
            names: std::sync::OnceLock::new(),
        }
    }

    /// The `str` keys of the registry, read without running Python code.
    fn tag_names(&self) -> &HashSet<String> {
        self.names.get_or_init(|| {
            Python::attach(|py| {
                // Iterating the dict creates no Python object, unlike
                // `keys()`, whose new list could set off a garbage collection
                // and run finalizers right here.
                self.registry
                    .bind(py)
                    .iter()
                    .filter_map(|(key, _)| {
                        let key = key.cast_into::<PyString>().ok()?;
                        key.to_str().ok().map(str::to_owned)
                    })
                    .collect()
            })
        })
    }
}

impl TagLookup for RegistryLookup {
    fn handles(&self, tag: &str) -> bool {
        self.tag_names().contains(tag)
    }
}

/// Conversion context for `dumps`.
#[derive(Clone, Copy, Default)]
pub struct EncodeCtx<'a> {
    pub default: Option<&'a Py<PyAny>>,
    pub serialize_numpy: bool,
    /// Drop the microseconds field when formatting datetimes/times.
    pub omit_microseconds: bool,
    /// Treat a naive datetime as UTC (append a `+00:00` offset).
    pub naive_utc: bool,
    /// Render a UTC offset as `Z` rather than `+00:00`.
    pub utc_z: bool,
    /// Write a `date`/`datetime` plain where a string of the same text is quoted,
    /// so that a YAML 1.1 reader reads the first as a date and the second not.
    pub plain_timestamps: bool,
    /// Do not auto-serialize `datetime`/`date`/`time`; route them to `default`.
    pub passthrough_datetime: bool,
    /// Do not auto-serialize dataclass instances; route them to `default`.
    pub passthrough_dataclass: bool,
    /// Optional `{type: func}` registry mapping a Python type to a callable that
    /// returns a `YAMLRocksTag` (or `(tag, value)` tuple) for emitting a custom
    /// `!tag value`. Consulted by exact type before dataclass auto-serialization,
    /// the write-side mirror of the load-side `tags` registry.
    pub tags: Option<&'a Py<PyDict>>,
    /// Current recursion depth, bounding nesting so a deeply nested or cyclic
    /// object raises instead of overflowing the native stack. Starts at 0.
    pub depth: u32,
    /// Refuse a mapping with two keys that are written as the same key, as the
    /// output reads under this. `None` leaves the keys unchecked.
    pub(crate) unique_keys: Option<Reading>,
}
