//! Fast exact-type checks via direct `Py_TYPE` pointer comparison.
//!
//! pyo3's `cast::<T>()` performs *subclass-aware* checks (`PyXxx_Check`), which
//! walk the MRO. On the encode hot path the overwhelmingly common case is an
//! *exact* builtin type, so comparing `Py_TYPE(obj)` against the static type
//! object is both correct and cheaper than a subclass check.
//!
//! These predicates are deliberately strict: a subclass (an `IntEnum`, a numpy
//! scalar, an `YAMLRocksAnnotatedStr`, ...) does **not** match its builtin base here, so
//! callers must fall through to the subclass-aware slow path for anything that
//! returns `false`. That keeps the fast path a pure optimization with no change
//! in observable behavior.

use std::ptr;

use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::PyString;

/// The exact type object of `obj` (its `ob_type`), without touching the MRO.
#[inline]
fn type_ptr(obj: &Bound<'_, PyAny>) -> *mut ffi::PyTypeObject {
    // SAFETY: `obj` is a live, non-null Python object for the duration of the
    // borrow, so reading its type pointer is sound.
    unsafe { ffi::Py_TYPE(obj.as_ptr()) }
}

/// Generate an `is_exact_<name>` predicate comparing against a static builtin
/// type object.
macro_rules! exact_type {
    ($name:ident, $type_obj:ident) => {
        #[doc = concat!("Whether `obj`'s exact type is the builtin `", stringify!($type_obj), "`.")]
        #[inline]
        pub fn $name(obj: &Bound<'_, PyAny>) -> bool {
            ptr::eq(
                type_ptr(obj).cast::<ffi::PyObject>(),
                ptr::addr_of_mut!(ffi::$type_obj).cast::<ffi::PyObject>(),
            )
        }
    };
}

exact_type!(is_exact_bool, PyBool_Type);
exact_type!(is_exact_int, PyLong_Type);
exact_type!(is_exact_float, PyFloat_Type);
exact_type!(is_exact_str, PyUnicode_Type);
exact_type!(is_exact_list, PyList_Type);
exact_type!(is_exact_dict, PyDict_Type);

/// Whether `obj` is a `str` that hashes and compares by its text alone: an
/// exact one, or one of a subclass that overrides neither.
#[inline]
fn compares_as_str(obj: &Bound<'_, PyAny>) -> bool {
    if is_exact_str(obj) {
        return true;
    }
    if !obj.is_instance_of::<PyString>() {
        return false;
    }

    // SAFETY: both are live type objects, and a finished type never changes
    // these two slots unless Python code assigns `__eq__` or `__hash__` to the
    // class, which holds the GIL or stops the other threads.
    unsafe {
        let own = &*type_ptr(obj);
        let base = &*ptr::addr_of!(ffi::PyUnicode_Type);
        own.tp_richcompare.map(|slot| slot as usize)
            == base.tp_richcompare.map(|slot| slot as usize)
            && own.tp_hash.map(|slot| slot as usize) == base.tp_hash.map(|slot| slot as usize)
    }
}

/// Whether `obj` is a scalar that compares as the built-in types do. Two of
/// these that Python tells apart are two keys to YAML as well, or two NaNs,
/// which hide nothing. Any other object compares by rules of its own.
///
/// That is a scalar of a built-in type itself, or a `str` of a subclass that
/// left the comparison alone, as the keys of an annotated load are.
#[inline]
pub fn is_builtin_scalar(obj: &Bound<'_, PyAny>) -> bool {
    compares_as_str(obj)
        || is_exact_int(obj)
        || is_exact_float(obj)
        || is_exact_bool(obj)
        || obj.is_none()
}
