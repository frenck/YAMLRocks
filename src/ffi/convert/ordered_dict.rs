//! Reading an `OrderedDict` in its own order.
//!
//! An `OrderedDict` is a `dict` that keeps its order next to the table of the
//! `dict`. `move_to_end()` changes that order and leaves the table as it was, so
//! the `dict` functions of the C API still give the order of insertion.

use pyo3::exceptions::PyRuntimeError;
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::sync::critical_section::with_critical_section2;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyIterator, PyType};

use crate::{fallible, typeref};

/// The entries of a mapping, in the order they are written.
type Entries<'py> = Vec<(Bound<'py, PyAny>, Bound<'py, PyAny>)>;

/// How often a walk starts over when another thread changed the `OrderedDict`
/// right before it. Far more than it takes: the moment is a few instructions
/// long.
const ATTEMPTS: usize = 100;

static ORDERED_DICT: PyOnceLock<Py<PyType>> = PyOnceLock::new();

/// The `OrderedDict` type.
///
/// The module asks for it when it is imported. The first use here can be nested
/// too deep for Python code (see [`crate::stack::on_grown_segment`]), which an
/// import is.
pub(crate) fn ordered_dict_type(py: Python<'_>) -> PyResult<&Bound<'_, PyType>> {
    ORDERED_DICT.import(py, "collections", "OrderedDict")
}

/// The entries of `dict` in its own order when it is an `OrderedDict`. `None`
/// when the table of `dict` is what to read: for any other `dict`, and for an
/// `OrderedDict` whose order misses an entry.
///
/// A subclass is read as the `OrderedDict` it is: an `__iter__` or `items()` of
/// its own is not called, as for any other `dict`.
#[inline]
pub(super) fn ordered_entries<'py>(dict: &Bound<'py, PyDict>) -> PyResult<Option<Entries<'py>>> {
    if typeref::is_exact_dict(dict) {
        return Ok(None);
    }
    let ordered_dict = ordered_dict_type(dict.py())?;

    // SAFETY: both are live objects, and the second is a type.
    let is_ordered =
        unsafe { ffi::PyObject_TypeCheck(dict.as_ptr(), ordered_dict.as_type_ptr()) != 0 };
    if !is_ordered {
        return Ok(None);
    }
    read_in_order(dict, ordered_dict)
}

/// The entries of `dict`, an instance of `ordered_dict`, or `None` when its
/// order misses one.
///
/// Out of line, to keep the recursive frames of the callers small.
#[cold]
#[inline(never)]
fn read_in_order<'py>(
    dict: &Bound<'py, PyDict>,
    ordered_dict: &Bound<'py, PyType>,
) -> PyResult<Option<Entries<'py>>> {
    let mut attempts = 1;
    loop {
        let mut entries = Vec::new();

        match walk(dict, ordered_dict, &mut entries) {
            Ok(is_complete) => return Ok(is_complete.then_some(entries)),
            Err(error)
                if entries.is_empty()
                    && attempts < ATTEMPTS
                    && error.is_instance_of::<PyRuntimeError>(dict.py()) =>
            {
                attempts += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Add the entries of `dict` to `entries`, in the order the iterator of
/// `ordered_dict` gives the keys. Returns whether that is every entry: a write
/// past the `OrderedDict`, like `dict.__setitem__(ordered, key, value)`, puts an
/// entry in the table that its order knows nothing of.
///
/// The iterator is called through its slot, which is a plain C API call and runs
/// no Python code but the `__hash__` and `__eq__` of a key.
///
/// No other thread can change the order during the walk, as both locks the
/// iterator takes at each step are held throughout. With only that of the `dict`
/// held, each step would give it up to take it again. It is held only once there
/// is an iterator, so a change can fit in between. The first step raises a
/// `RuntimeError` then.
fn walk<'py>(
    dict: &Bound<'py, PyDict>,
    ordered_dict: &Bound<'py, PyType>,
    entries: &mut Entries<'py>,
) -> PyResult<bool> {
    let py = dict.py();

    // SAFETY: `ordered_dict` is a type with an `__iter__`, so the slot is set and
    // holds a `getiterfunc`. `dict` is an instance of that type, and the slot
    // returns a new reference, or null with an exception set.
    let keys = unsafe {
        let slot = ffi::PyType_GetSlot(ordered_dict.as_type_ptr(), ffi::Py_tp_iter);
        let iter = std::mem::transmute::<*mut std::ffi::c_void, ffi::getiterfunc>(slot);
        Bound::from_owned_ptr_or_err(py, iter(dict.as_ptr()))?
    };
    let mut keys = keys.cast_into::<PyIterator>()?;

    with_critical_section2(&keys.clone(), dict, || {
        while let Some(key) = keys.next().transpose()? {
            if let Some(value) = dict.get_item(&key)? {
                fallible::push(entries, (key, value))?;
            }
        }
        Ok(entries.len() == dict.len())
    })
}

/// `dict` itself, or a plain `dict` with the same entries in the order of `dict`
/// when that is an `OrderedDict`.
pub(super) fn in_its_own_order<'py>(dict: Bound<'py, PyDict>) -> PyResult<Bound<'py, PyDict>> {
    let Some(entries) = ordered_entries(&dict)? else {
        return Ok(dict);
    };

    let plain = PyDict::new(dict.py());
    for (key, value) in entries {
        plain.set_item(key, value)?;
    }
    Ok(plain)
}
