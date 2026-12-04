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
//!
//! The two context types shared across those modules ([`TagPolicy`] and
//! [`EncodeCtx`]) live here.

use pyo3::prelude::*;
use pyo3::types::PyDict;

mod annotate;
mod decode;
mod encode;

pub use annotate::{annotate_node, node_to_python_with_tags};
pub(crate) use decode::timestamp_to_py;
pub use decode::{value_to_python_stream, value_to_python_with};
pub use encode::python_to_value;
pub(crate) use encode::{
    bad_serializer_result, datetime_to_value, is_enum, nested_tag_error, numpy_child, validate_tag,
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
}
