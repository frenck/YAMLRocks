//! Reading an `OrderedDict` in its own order.
//!
//! An `OrderedDict` is a `dict` that keeps its order next to the table of the
//! `dict`. `move_to_end()` changes that order and leaves the table as it was, so
//! the `dict` functions of the C API still give the order of insertion.

use std::collections::HashMap;

use pyo3::exceptions::PyRuntimeError;
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::sync::critical_section::with_critical_section2;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyIterator, PyType};

use crate::ffi::errors;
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

/// The entries of `dict` in its own order when it is an `OrderedDict`, and
/// `None` when it is any other `dict`, whose table has them in order.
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
    read_in_order(dict, ordered_dict).map(Some)
}

/// What one walk over an `OrderedDict` read.
#[derive(Default)]
struct Walked<'py> {
    /// The entries as the table has them.
    table: Entries<'py>,
    /// The keys in the order of the `OrderedDict`.
    keys: Vec<Bound<'py, PyAny>>,
}

/// The entries of `dict`, an instance of `ordered_dict`, in its own order.
///
/// Out of line, to keep the recursive frames of the callers small.
#[cold]
#[inline(never)]
fn read_in_order<'py>(
    dict: &Bound<'py, PyDict>,
    ordered_dict: &Bound<'py, PyType>,
) -> PyResult<Entries<'py>> {
    let mut attempts = 1;
    loop {
        let mut walked = Walked::default();

        match walk(dict, ordered_dict, &mut walked) {
            Ok(()) => return in_order_of(walked.table, &walked.keys),
            // With no key that can raise it, the iterator did.
            Err(error)
                if walked.keys.is_empty()
                    && attempts < ATTEMPTS
                    && error.is_instance_of::<PyRuntimeError>(dict.py())
                    && hash_without_python(&walked.table) =>
            {
                attempts += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Whether the keys of `entries` are all known to hash and compare by code of
/// Python itself, which runs no Python code and raises nothing.
fn hash_without_python(entries: &Entries<'_>) -> bool {
    entries
        .iter()
        .all(|(key, _)| typeref::is_exact_scalar(key) || typeref::is_str_that_compares_by_text(key))
}

/// Read the table and the order of `dict` into `walked`. The order is what the
/// iterator of `ordered_dict` gives.
///
/// The iterator is called through its slot, which is a plain C API call and runs
/// no Python code but the `__hash__` and `__eq__` of a key. These can change the
/// values, so the table is read before the first step. They cannot run on a grown
/// stack segment (see [`crate::stack`]), where such a key is refused.
///
/// No other thread can change `dict` during the walk, as both locks the iterator
/// takes at each step are held throughout. With only that of the `dict` held,
/// each step would give it up to take it again. Both can be held only once there
/// is an iterator, so a change can fit in between. The first step raises a
/// `RuntimeError` then.
fn walk<'py>(
    dict: &Bound<'py, PyDict>,
    ordered_dict: &Bound<'py, PyType>,
    walked: &mut Walked<'py>,
) -> PyResult<()> {
    // SAFETY: `ordered_dict` is a type with an `__iter__`, so the slot is set and
    // holds a `getiterfunc`. `dict` is an instance of that type, and the slot
    // returns a new reference, or null with an exception set.
    let iterator = unsafe {
        let slot = ffi::PyType_GetSlot(ordered_dict.as_type_ptr(), ffi::Py_tp_iter);
        let iter = std::mem::transmute::<*mut std::ffi::c_void, ffi::getiterfunc>(slot);
        Bound::from_owned_ptr_or_err(dict.py(), iter(dict.as_ptr()))?
    };
    let mut steps = iterator.clone().cast_into::<PyIterator>()?;

    with_critical_section2(&iterator, dict, || {
        walked.table = fallible::gather(dict.iter())?;
        if crate::stack::on_grown_segment() && !hash_without_python(&walked.table) {
            return Err(errors::too_deep_to_write());
        }

        while let Some(key) = steps.next().transpose()? {
            fallible::push(&mut walked.keys, key)?;
        }
        Ok(())
    })
}

/// The entries of `table` in the order of `keys`, which are the same objects.
///
/// `table` as it is when `keys` misses one of its entries: a write past the
/// `OrderedDict`, like `dict.__setitem__(ordered, key, value)`, puts an entry in
/// the table that its order knows nothing of.
fn in_order_of<'py>(table: Entries<'py>, keys: &[Bound<'py, PyAny>]) -> PyResult<Entries<'py>> {
    let is_in_order = table.iter().zip(keys).all(|((key, _), next)| key.is(next));
    if is_in_order || table.len() != keys.len() {
        return Ok(table);
    }

    let mut places = HashMap::new();
    places
        .try_reserve(table.len())
        .map_err(|_| fallible::OutOfMemory)?;
    places.extend(
        table
            .iter()
            .enumerate()
            .map(|(place, (key, _))| (key.as_ptr(), place)),
    );

    let mut ordered = fallible::with_capacity(table.len())?;
    for key in keys {
        let Some(&place) = places.get(&key.as_ptr()) else {
            return Ok(table);
        };
        ordered.push(table[place].clone());
    }
    Ok(ordered)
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
