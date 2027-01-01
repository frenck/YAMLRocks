//! `<<` merges over Python objects: the merge plan ([`crate::merge_plan`])
//! working on the objects a load built, straight into the `dict` it returns.
//!
//! Two reads merge here. The AST reads (`crate::roundtrip::read`) build a
//! value before they merge it, and a fast path mapping whose merge waits for
//! a tag handler (`crate::decode::merge`) merges as it converts. Either way a
//! source merges as what it is in Python: a `dict` merges its entries, a
//! `list` merges each item in order, `None` adds nothing, and anything else
//! (a scalar, a `YAMLRocksTag`, a marker a handler made for the host to
//! resolve) stays under the literal `<<` key.
//!
//! Keys compare as the `dict` the mapping becomes compares them, by Python
//! equality. A key a tag handler made is a Python object like any other, so
//! that is the one identity it has, and it is what decides the result anyway.

use std::collections::HashMap;

use pyo3::exceptions::{PyRuntimeError, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::dict::BoundDictIterator;
use pyo3::types::list::BoundListIterator;
use pyo3::types::{PyDict, PyList};

use super::encode::with_dict_locked;
use super::ordered_dict::in_its_own_order;
use crate::merge_plan::{MergeSource, MergeTree, SourceOf};

/// A mapping merged into the `dict` it becomes, which is all the storage the
/// merge needs: it keeps a key where it first came, and finds it again.
pub(crate) struct DictTree<'py>(pub(crate) Bound<'py, PyDict>);

/// The entries of a merge source that is a `dict`.
pub(crate) struct DictEntries<'py> {
    dict: Bound<'py, PyDict>,
    /// How many entries `dict` had when the merge started on it.
    size: usize,
    entries: BoundDictIterator<'py>,
}

impl<'py> MergeTree for DictTree<'py> {
    type Node = Bound<'py, PyAny>;
    type Entries = DictEntries<'py>;
    type Items = BoundListIterator<'py>;
    type Place = ();
    type Error = PyErr;

    fn source(&mut self, value: Bound<'py, PyAny>) -> PyResult<SourceOf<Self>> {
        if value.is_none() {
            return Ok(MergeSource::Nothing);
        }

        let value = match value.cast_into::<PyDict>() {
            Ok(dict) => {
                let dict = in_its_own_order(dict)?;

                // Locked, so the size is the one the iterator starts from.
                let (size, entries) = with_dict_locked(&dict, || (dict.len(), dict.iter()));

                return Ok(MergeSource::Mapping(DictEntries {
                    dict,
                    size,
                    entries,
                }));
            }
            Err(error) => error.into_inner(),
        };
        Ok(match value.cast_into::<PyList>() {
            Ok(list) => MergeSource::List {
                items: list.into_iter(),
                place: (),
            },
            Err(error) => MergeSource::Unmergeable(error.into_inner()),
        })
    }

    /// Comparing keys can run Python code, the `__eq__` of a key a tag handler
    /// made, and that can change the source under the merge. PyO3's iterator
    /// panics then, so this stops before it would: with the error Python
    /// raises when the `dict` changed size, and at the number of entries it
    /// started with when it only changed its keys. A list needs no such care,
    /// as its iterator looks at the length it has left at every step.
    ///
    /// On a free-threaded build another thread can change the source too, at
    /// any moment. The check and the step it guards therefore share the
    /// `dict`'s critical section, so no change fits between them.
    fn next_entry(
        &mut self,
        source: &mut DictEntries<'py>,
    ) -> PyResult<Option<(Bound<'py, PyAny>, Bound<'py, PyAny>)>> {
        let DictEntries {
            dict,
            size,
            entries,
        } = source;

        with_dict_locked(dict, || {
            if dict.len() != *size {
                return Err(PyRuntimeError::new_err(
                    "dictionary changed size during iteration",
                ));
            }

            if entries.len() == 0 {
                return Ok(None);
            }

            Ok(entries.next())
        })
    }

    fn put(&mut self, key: Bound<'py, PyAny>, value: Bound<'py, PyAny>) -> PyResult<()> {
        self.0.set_item(key, value)
    }

    /// A source is a `dict`, which holds each key once, so it never repeats
    /// one.
    fn add(&mut self, key: Bound<'py, PyAny>, value: Bound<'py, PyAny>) -> PyResult<()> {
        self.add_if_absent(key, value).map(drop)
    }

    fn add_if_absent(
        &mut self,
        key: Bound<'py, PyAny>,
        value: Bound<'py, PyAny>,
    ) -> PyResult<bool> {
        if self.0.contains(&key)? {
            return Ok(false);
        }

        self.0.set_item(key, value)?;
        Ok(true)
    }

    /// Two keys are one to a `dict` when they hash alike and are equal. A key
    /// that is unhashable is none the `dict` holds. Putting it in raises the
    /// `TypeError`, with the words the `dict` has for it. Any other error a
    /// handler's key raises while it hashes is the caller's to see.
    fn is_same_key(
        &mut self,
        one: &Bound<'py, PyAny>,
        other: &Bound<'py, PyAny>,
    ) -> PyResult<bool> {
        let one_hash = one.hash()?;
        let other_hash = match other.hash() {
            Ok(hash) => hash,
            Err(error) if error.is_instance_of::<PyTypeError>(other.py()) => return Ok(false),
            Err(error) => return Err(error),
        };
        Ok(one_hash == other_hash && one.eq(other)?)
    }

    fn leftover_list(
        &mut self,
        items: Vec<Bound<'py, PyAny>>,
        _place: (),
    ) -> PyResult<Bound<'py, PyAny>> {
        Ok(PyList::new(self.0.py(), items)?.into_any())
    }

    /// Nothing is merged here: leftovers are kept for the host to apply its
    /// own merge over, so they are only gathered. What the literal `<<` holds
    /// is a list only when the merge made it, from the leftovers of a merge
    /// list, so adding to it changes no object of the document's.
    fn join_leftovers(
        &mut self,
        literal: &Bound<'py, PyAny>,
        more: Bound<'py, PyAny>,
    ) -> PyResult<()> {
        let kept = self.0.as_any().get_item(literal)?;
        let list = match kept.cast_into::<PyList>() {
            Ok(list) => list,
            Err(error) => {
                let list = PyList::new(self.0.py(), [error.into_inner()])?;
                self.0.set_item(literal, &list)?;
                list
            }
        };

        match more.cast::<PyList>() {
            Ok(items) => {
                for item in items {
                    list.append(item)?;
                }
            }
            Err(_) => list.append(more)?,
        }
        Ok(())
    }
}

/// The entries merging the `<<` value `source` reads: those of every mapping
/// it merges and every merge list it goes through, counted once each time
/// the value repeats them, as a copy of the value would hold them. What a
/// merge budget is charged.
///
/// `sizes` holds the size of each nested list counted so far, by address, so
/// a repeated list is counted without going through it again, in time linear
/// in the distinct objects. Only a list inside a list goes in, so the common
/// merge list of mappings counts without allocating. Each list is reachable
/// from `source`, so no address is reused meanwhile.
///
/// A tag handler can return a list that holds itself. Merging that would never
/// end, so its size is past every budget.
pub(crate) fn merge_size(
    source: &Bound<'_, PyAny>,
    sizes: &mut HashMap<*mut pyo3::ffi::PyObject, usize>,
) -> usize {
    if let Ok(mapping) = source.cast::<PyDict>() {
        return mapping.len();
    }
    let Ok(list) = source.cast::<PyList>() else {
        return 0;
    };

    // Merge lists nest as deep as the input does.
    crate::stack::guard(|| {
        list.iter().fold(list.len(), |size, item| {
            let item_size = match item.cast::<PyList>() {
                Ok(nested) => match sizes.get(&nested.as_ptr()) {
                    Some(&counted) => counted,
                    None => {
                        // What a list holding itself reads for itself.
                        sizes.insert(nested.as_ptr(), usize::MAX);
                        let counted = merge_size(&item, sizes);
                        sizes.insert(nested.as_ptr(), counted);
                        counted
                    }
                },
                Err(_) => merge_size(&item, sizes),
            };
            size.saturating_add(item_size)
        })
    })
}
