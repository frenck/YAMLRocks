//! The Python-object side of the round-trip AST that is not a read: `<<`
//! merges into the `dict`s a read builds (see [`crate::roundtrip::read`]),
//! and `python_to_node`, which builds a `YamlNode` from a Python value for
//! assignment back into a `YAMLRocksDocument`.

use std::collections::HashMap;

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

use crate::resolver::{ResolvedValue, Schema};
use crate::roundtrip::anchors::AnchorMap;
use crate::roundtrip::ast::{YamlNode, YamlNodeKind};
use crate::scanner::ScalarStyle;

/// Whether a mapping key is a real YAML merge key (`<<`), as written or
/// through an alias: `? *m` is a merge key when `&m` anchors one. The fast
/// decoder copies the anchored node, merge marker and all, so the AST-based
/// conversions (round-trip `to_dict`, includes, annotated) follow the alias to
/// apply merges identically to `loads()`.
pub(crate) fn is_ast_merge_key(key: &YamlNode, anchors: &AnchorMap<'_>) -> bool {
    key_as_written(key, anchors).is_some_and(is_written_merge_key)
}

/// The node a mapping key stands for: the key itself, or for an alias key the
/// node it refers to, as written: whether a node is a merge key shows on the
/// node itself, so nothing is expanded. `None` for an alias that refers to
/// nothing.
fn key_as_written<'a>(key: &'a YamlNode, anchors: &'a AnchorMap<'_>) -> Option<&'a YamlNode> {
    match &key.kind {
        YamlNodeKind::Alias(_) => anchors.definition(key),
        _ => Some(key),
    }
}

/// Whether the node itself spells a merge key: a *plain* `<<` scalar (a quoted
/// `"<<"` is a literal string key), or a scalar or empty node whose tag
/// resolves to `!!merge`. Mirrors the fast-path resolver's merge detection.
///
/// A collection is never a merge key, whatever its tag: `!!merge {a: 1}: x` is
/// an ordinary (if odd) mapping key, and reading it as a merge would drop the
/// key's own content without a word.
pub(crate) fn is_written_merge_key(key: &YamlNode) -> bool {
    match (&key.kind, key.resolved_tag()) {
        (YamlNodeKind::Scalar(..) | YamlNodeKind::Null, Some(tag)) => {
            matches!(tag, "!!merge" | "tag:yaml.org,2002:merge")
        }
        (YamlNodeKind::Scalar(text, ScalarStyle::Plain), None) => text == "<<",
        _ => false,
    }
}

/// Whether any key in a mapping's pairs is a merge key, so the hot no-merge path
/// stays a plain insert loop and only mappings that actually carry `<<` pay for
/// the merge-aware handling.
pub(crate) fn mapping_has_merge_key(
    pairs: &[(YamlNode, YamlNode)],
    anchors: &AnchorMap<'_>,
) -> bool {
    pairs.iter().any(|(key, _)| is_ast_merge_key(key, anchors))
}

/// Merge an already-converted `<<` value into `dict`, inserting only keys not
/// already present (so explicit keys and earlier merges win, matching PyYAML,
/// ruamel, and the fast path). Returns the object to preserve under the literal
/// `<<` key, or `None` when the value merged completely:
///
/// - A mapping merges its entries and returns `None`.
/// - A sequence merges each element and returns only the elements that could not
///   be merged, as a list (`None` if all merged), so a mergeable element is not
///   also duplicated under `<<`. Mirrors [`crate::merge_plan`].
/// - A null value contributes nothing and returns `None` (dropped), so an empty
///   `<<:` leaves no key.
/// - Anything else (a scalar or custom-tagged node) is returned as-is to
///   preserve under `<<`, exactly as the fast path does.
///
/// `dict.contains` uses Python equality, so a key already present under any
/// spelling is not overwritten.
///
/// With a `budget`, what the merge copies of what aliases bring in is charged
/// to it up front, as the fast path charges the copies an alias makes (see
/// [`MergeBudget`]). Without one, the caller bounds the merge another way.
pub(crate) fn merge_converted_into<'py>(
    dict: &Bound<'py, PyDict>,
    source: &Bound<'py, PyAny>,
    budget: Option<MergeBudget<'_, '_>>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    if let Some(budget) = budget {
        let aliased = aliased_merge_size(budget.at, source, &mut HashMap::new());
        budget.charge(source.py(), aliased)?;
    }

    merge_unbudgeted(dict, source)
}

/// The entries merging `value`, converted from the `<<` value `node`, reads
/// of what aliases bring in: the [`merge_size`] of every alias in a merge
/// list as written, or of the whole value when it is one.
///
/// What is written out is not counted. It is no larger than the input, and a
/// mapping, even one built by merges of its own, is converted once and so
/// merged once per place the input names it. Only an alias repeats a value
/// without writing it again. A value a tag handler gave back in another shape
/// than written is counted whole, as nothing says what it repeats.
fn aliased_merge_size(
    node: &YamlNode,
    value: &Bound<'_, PyAny>,
    sizes: &mut HashMap<*mut pyo3::ffi::PyObject, usize>,
) -> usize {
    match &node.kind {
        // A list one alias repeats is counted once: a merge list of aliases
        // to the same wide list would otherwise go through it per alias.
        YamlNodeKind::Alias(_) => match value.cast::<PyList>() {
            Ok(list) => match sizes.get(&list.as_ptr()) {
                Some(&counted) => counted,
                None => {
                    let counted = merge_size(value, sizes);
                    sizes.insert(list.as_ptr(), counted);
                    counted
                }
            },
            Err(_) => merge_size(value, sizes),
        },
        YamlNodeKind::Sequence(items) => match value.cast::<PyList>() {
            Ok(list) if list.len() == items.len() => {
                // Merge lists nest as deep as the input does.
                crate::stack::guard(|| {
                    items
                        .iter()
                        .zip(list.iter())
                        .fold(0usize, |size, (item, value)| {
                            size.saturating_add(aliased_merge_size(item, &value, sizes))
                        })
                })
            }
            _ => merge_size(value, sizes),
        },
        YamlNodeKind::Mapping(_) if value.is_instance_of::<PyDict>() => 0,
        _ if value.is_instance_of::<PyDict>() || value.is_instance_of::<PyList>() => {
            merge_size(value, sizes)
        }
        _ => 0,
    }
}

/// [`merge_converted_into`], once the merge is paid for.
fn merge_unbudgeted<'py>(
    dict: &Bound<'py, PyDict>,
    source: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    if source.is_none() {
        // A null merge value (`<<: ~`, an empty `<<:`, or a `null` element of a
        // merge list) contributes nothing and leaves no `<<` key, matching the
        // fast path (`Value::Null` is `MergeSource::Nothing` there). Without this it
        // fell through to the preserve arm below and kept a literal `<<: None`.
        Ok(None)
    } else if let Ok(src) = source.cast::<PyDict>() {
        for (k, v) in src.iter() {
            if !dict.contains(&k)? {
                dict.set_item(k, v)?;
            }
        }
        Ok(None)
    } else if let Ok(list) = source.cast::<PyList>() {
        // Merge lists nest as deep as the input does.
        crate::stack::guard(|| {
            let leftover = PyList::empty(source.py());
            for item in list.iter() {
                if let Some(unmerged) = merge_unbudgeted(dict, &item)? {
                    leftover.append(unmerged)?;
                }
            }

            if leftover.is_empty() {
                Ok(None)
            } else {
                Ok(Some(leftover.into_any()))
            }
        })
    } else {
        Ok(Some(source.clone()))
    }
}

/// The entries merging the `<<` value `source` reads: those of every mapping
/// it merges and every merge list it goes through, counted once each time
/// the value repeats them through aliases, as a copy of the value would hold
/// them. `sizes` holds the size of each nested list counted so far, by
/// address, so a repeated list is counted without going through it again, in
/// time linear in the distinct objects. Only a list inside a list goes in, or
/// one an alias names (see [`aliased_merge_size`]), so the common merge list
/// of mappings counts without allocating. Each list
/// is reachable from `source`, so no address is reused meanwhile.
fn merge_size(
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

/// The budget merging a `<<` value draws from, and the value merged, to say
/// where a refused one is.
///
/// A converted alias is the object of its definition, not a copy of it, so a
/// `<<` value repeating something through aliases is small in memory. Merging
/// it is not: each mapping it merges adds its entries to the mapping merging
/// it, and what of a merge list does not merge is copied out, item by item,
/// once per repeat. Where the fast path charges the copies an alias makes, a
/// merge charges what it copies of what aliases bring in, to the same bound
/// (see [`AnchorMap::spend_on_copies`]) and before it copies anything. So a
/// value that repeats the same list again and again through aliases raises
/// the alias bomb error at once instead of filling memory, and a document
/// without aliases is never refused for its merges.
#[derive(Clone, Copy)]
pub(crate) struct MergeBudget<'r, 'a> {
    /// The anchors of the read, which hold its merge budget.
    pub(crate) anchors: &'r AnchorMap<'a>,
    /// The `<<` value as written.
    pub(crate) at: &'r YamlNode,
}

impl MergeBudget<'_, '_> {
    /// Take `items` from the budget, or the alias bomb error once it is used
    /// up.
    fn charge(self, py: Python<'_>, items: usize) -> PyResult<()> {
        if self.anchors.spend_on_copies(items) {
            return Ok(());
        }

        Err(alias_bomb_error(py, self.at.span))
    }
}

/// The error for a read that would copy more than its budget allows of what
/// aliases repeat, raised where the copy starts: the one `loads()` raises for
/// an alias bomb.
pub(crate) fn alias_bomb_error(py: Python<'_>, span: crate::scanner::Span) -> PyErr {
    crate::ffi::errors::decode_error(py, &crate::decode::too_many_nodes(span), None)
}

/// Store a preserved (deferred / unmergeable) `<<` value under the literal merge
/// key. The first one is stored as-is; a later `<<` in the same mapping is
/// collected with it into a single `<<` list in document order, matching the
/// sequence form (`<<: [a, b]`), because a Python `dict` cannot hold two `<<`
/// slots and the host must see both to run its own merge over them. Nothing is
/// merged here: the values are deferred, so we only gather them and leave the
/// merge semantics to the host. A preserved value that is already a list
/// (leftovers from a `<<` sequence) is flattened one level rather than nested.
/// Assigning an equal key leaves the original key object in place, so the first
/// `<<` node's annotation is kept.
///
/// `preserved` tracks whether the `<<` slot already holds a preserved merge, so a
/// later `<<` collects into it rather than into an explicit quoted `"<<"` key. On
/// the first preserved `<<`, an explicit `"<<"` already in the dict is real data
/// and wins (a dict holds one `<<`): keep it and drop the merge rather than
/// corrupting it. The caller clears `preserved` when an explicit `"<<"` later
/// overwrites the slot, so the paths agree with the fast path.
pub(crate) fn store_preserved_merge<'py>(
    dict: &Bound<'py, PyDict>,
    key: Bound<'py, PyAny>,
    preserve: Bound<'py, PyAny>,
    preserved: &mut bool,
) -> PyResult<()> {
    if !*preserved {
        // No preserved merge in the `<<` slot yet. Only claim it when free; an
        // explicit `"<<"` key already there is real data and wins.
        if !dict.contains(&key)? {
            dict.set_item(key, preserve)?;
            *preserved = true;
        }
        return Ok(());
    }
    // A second preserved `<<`: collect into one list, in document order.
    let existing = dict
        .get_item(&key)?
        .expect("preserved `<<` slot is populated");
    let list = if let Ok(list) = existing.cast::<PyList>() {
        list.clone()
    } else {
        let list = PyList::empty(dict.py());
        list.append(&existing)?;
        dict.set_item(&key, &list)?;
        list
    };
    // Flatten a preserved list (leftovers from a `<<` sequence) one level in,
    // rather than nesting it, so the shape matches the sequence merge form.
    if let Ok(items) = preserve.cast::<PyList>() {
        for item in items.iter() {
            list.append(item)?;
        }
    } else {
        list.append(&preserve)?;
    }
    Ok(())
}

/// Whether a mapping-key node is a literal `"<<"` (a quoted scalar whose text is
/// `<<`), as opposed to a plain `<<` merge directive (which [`is_ast_merge_key`]
/// catches). An alias key is read as the node it refers to, as it is there. Used to clear the preserved-merge slot flag when such an explicit
/// key overwrites the `<<` slot, so a later preserved `<<` does not collect into
/// real data.
pub(crate) fn is_literal_merge_key_text(key: &YamlNode, anchors: &AnchorMap<'_>) -> bool {
    key_as_written(key, anchors).is_some_and(|key| {
        matches!(&key.kind, YamlNodeKind::Scalar(text, _) if text == "<<")
            && !is_written_merge_key(key)
    })
}

/// Maximum object nesting depth when building an AST node from a Python value.
/// Bounds recursion so a deeply nested or cyclic (self-referential) value raises
/// instead of overflowing the native stack. Mirrors the encoder's limit.
const MAX_ASSIGN_DEPTH: u32 = 1000;

/// How a document reads its scalars, and so how a freshly assigned scalar must
/// be written to read back as the value it was given.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScalarTarget {
    /// The document's quote preference: when a string must be quoted, double
    /// or single quotes, to match the style the document re-emits in.
    pub double_quotes: bool,
    /// The schema the document reads its scalars under.
    pub schema: Schema,
    /// Whether the document reads a plain timestamp as a `date`/`datetime`.
    pub resolve_timestamps: bool,
}

/// Build a fresh AST node from a plain Python value (for assignment) into a
/// document read the way `target` describes.
///
/// A round-trip object (a document, view, or node cursor) is not plain data
/// and is refused (see [`round_trip_object_error`]).
pub(crate) fn python_to_node(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    target: ScalarTarget,
) -> PyResult<YamlNode> {
    python_to_node_depth(py, obj, target, 0)
}

#[allow(clippy::only_used_in_recursion)]
fn python_to_node_depth(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    target: ScalarTarget,
    depth: u32,
) -> PyResult<YamlNode> {
    // Grow the native stack on demand so assigning a deeply nested object
    // (bounded by `MAX_ASSIGN_DEPTH`) cannot overflow a small thread stack; the
    // recursion re-enters here per level. See [`crate::stack`].
    crate::stack::guard(|| python_to_node_depth_inner(py, obj, target, depth))
}

#[allow(clippy::only_used_in_recursion)]
fn python_to_node_depth_inner(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    target: ScalarTarget,
    depth: u32,
) -> PyResult<YamlNode> {
    use crate::scanner::Span;
    let span = Span::default();

    if depth >= MAX_ASSIGN_DEPTH {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "value is too deeply nested to assign (possible self-reference)",
        ));
    }

    if obj.is_none() {
        return Ok(assigned_null());
    }
    if let Ok(b) = obj.extract::<bool>() {
        return Ok(assigned_scalar(ResolvedValue::Bool(b), target));
    }
    if let Ok(i) = obj.extract::<i64>() {
        return Ok(assigned_scalar(ResolvedValue::Int(i), target));
    }
    // A Python int too large for i64 is still an integer (arbitrary precision):
    // store its literal text as a plain scalar so it round-trips as an int
    // rather than being lossily coerced to a float below. Reduce a subclass to
    // a true `int` first: its `__str__` can say anything (an `IntEnum` gives
    // its name).
    if obj.cast::<pyo3::types::PyInt>().is_ok() {
        let base = py.get_type::<pyo3::types::PyInt>().call1((obj,))?;
        let literal = crate::ffi::int_literal(&base)?;
        return Ok(assigned_scalar(ResolvedValue::BigInt(literal), target));
    }
    if let Ok(f) = obj.extract::<f64>() {
        return Ok(assigned_scalar(ResolvedValue::Float(f), target));
    }
    if let Ok(s) = obj.extract::<String>() {
        return Ok(assigned_scalar(ResolvedValue::String(s), target));
    }
    if let Ok(list) = obj.cast::<PyList>() {
        // Snapshot the elements before converting any: conversion runs arbitrary
        // Python code (a value's `__float__`, `__str__`, ...), and if that mutates
        // the list, iterating it live could misbehave. Mirrors the fast path.
        let snapshot: Vec<Bound<'_, PyAny>> = list.iter().collect();
        let mut items = Vec::with_capacity(snapshot.len());
        for item in &snapshot {
            items.push(python_to_node_depth(py, item, target, depth + 1)?);
        }
        return Ok(YamlNode::new(YamlNodeKind::Sequence(items), span));
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        // Snapshot the entries before converting any: conversion runs arbitrary
        // Python code (a key/value's `__float__`, `__index__`, `__str__`, ...),
        // and if that mutates the dict, iterating it live panics ("dictionary
        // changed size during iteration"). Mirrors the fast path's `dict_to_pairs`.
        let snapshot: Vec<(Bound<'_, PyAny>, Bound<'_, PyAny>)> = dict.iter().collect();
        let mut pairs = Vec::with_capacity(snapshot.len());
        for (k, v) in &snapshot {
            pairs.push((
                python_to_node_depth(py, k, target, depth + 1)?,
                python_to_node_depth(py, v, target, depth + 1)?,
            ));
        }
        return Ok(YamlNode::new(YamlNodeKind::Mapping(pairs), span));
    }
    if let Some(error) = round_trip_object_error(obj) {
        return Err(error);
    }

    let repr = obj.repr()?.to_string();
    Err(pyo3::exceptions::PyTypeError::new_err(format!(
        "cannot convert {repr} to a YAML node"
    )))
}

/// The error for assigning a round-trip object, or `None` for anything else.
///
/// A document, view, or node cursor is a live handle onto a document, not data,
/// so it cannot be assigned as a value; its plain data can. The message names
/// the type alone: a handle's `repr()` reads its document, and the error must
/// not depend on that document being readable.
fn round_trip_object_error(obj: &Bound<'_, PyAny>) -> Option<PyErr> {
    use crate::roundtrip::document::{YAMLRocksDocument, YAMLRocksDocumentView, YAMLRocksNode};

    let (name, plain_data) = if obj.is_instance_of::<YAMLRocksDocumentView>() {
        ("YAMLRocksDocumentView", "view.to_dict()")
    } else if obj.is_instance_of::<YAMLRocksNode>() {
        ("YAMLRocksNode", "node.value")
    } else if obj.is_instance_of::<YAMLRocksDocument>() {
        ("YAMLRocksDocument", "doc.to_dict()")
    } else {
        return None;
    };
    Some(pyo3::exceptions::PyTypeError::new_err(format!(
        "cannot convert a {name} to a YAML node; assign its plain data instead, \
         such as {plain_data}"
    )))
}

/// A freshly assigned null. It is marked synthetic so re-emission applies the
/// document's null style without disturbing loaded (untouched) nulls. Like
/// every assigned scalar it gets a serial of its own, so a path step can tell
/// it apart from another assigned key in the same mapping.
pub(crate) fn assigned_null() -> YamlNode {
    let mut node =
        YamlNode::new(YamlNodeKind::Null, crate::scanner::Span::default()).with_fresh_serial();
    node.synthetic = true;
    node
}

/// A freshly assigned scalar holding `value`, written so it reads back as that
/// same value in a document read the way `target` describes: a number or
/// boolean in its plain canonical spelling, and a string quoted where the
/// document would otherwise read it as something else.
pub(crate) fn assigned_scalar(value: ResolvedValue, target: ScalarTarget) -> YamlNode {
    let (text, style) = match value {
        ResolvedValue::Null => return assigned_null(),
        ResolvedValue::Bool(b) => (
            if b { "true" } else { "false" }.to_owned(),
            ScalarStyle::Plain,
        ),
        ResolvedValue::Int(i) => (i.to_string(), ScalarStyle::Plain),
        ResolvedValue::BigInt(digits) => (digits, ScalarStyle::Plain),
        ResolvedValue::Float(f) => (crate::emit_util::canonical_float(f), ScalarStyle::Plain),
        ResolvedValue::String(s) => {
            let style = assigned_string_style(&s, target.double_quotes, target.schema);
            // The quoting rules are the fast encoder's, which know the schema but
            // not whether this document reads timestamps. Under `OPT_TIMESTAMPS`
            // a plain date-shaped string would read back as a `date`.
            let reads_as_date = style == ScalarStyle::Plain
                && target.resolve_timestamps
                && crate::resolver::timestamp::parse(&s).is_some();
            let style = if !reads_as_date {
                style
            } else if crate::emit_util::single_quotable(&s, target.double_quotes) {
                ScalarStyle::SingleQuoted
            } else {
                ScalarStyle::DoubleQuoted
            };
            (s, style)
        }
    };
    YamlNode::new(
        YamlNodeKind::Scalar(text, style),
        crate::scanner::Span::default(),
    )
    .with_fresh_serial()
}

/// Choose the scalar style for a freshly assigned string. Unquoted when it can be
/// plain; otherwise the document's quote preference (double by default). A
/// single-quoted scalar cannot hold a line break or a literal quote, so those
/// fall back to double even in single-quote mode, mirroring the fast encoder.
pub(crate) fn assigned_string_style(
    value: &str,
    double_quotes: bool,
    schema: Schema,
) -> ScalarStyle {
    // Use the fast encoder's quoting rules verbatim rather than a second,
    // weaker check: a divergent copy let edited values (newlines, `...`, number
    // and bool/null look-alikes, leading indicators) emit unquoted and reparse
    // as a different value or as broken YAML, defeating round-trip fidelity. The
    // document's schema governs, so an edit to a 1.1 document quotes a `y`/`1:30`
    // that only 1.1 would re-read as a non-string.
    if !crate::encode::needs_quoting(value, schema) {
        ScalarStyle::Plain
    } else if crate::emit_util::single_quotable(value, double_quotes) {
        ScalarStyle::SingleQuoted
    } else {
        // A line break or a control/non-printable character cannot be single
        // quoted, so double-quote it (where it can be escaped), matching the
        // fast encoder.
        ScalarStyle::DoubleQuoted
    }
}

#[cfg(test)]
mod tests {
    use super::{assigned_scalar, ScalarTarget};
    use crate::resolver::{ResolvedValue, Schema};
    use crate::roundtrip::ast::YamlNodeKind;
    use crate::scanner::ScalarStyle;

    #[test]
    fn a_date_shaped_string_is_quoted_only_where_timestamps_are_read() {
        let style_for = |resolve_timestamps| {
            let target = ScalarTarget {
                double_quotes: true,
                schema: Schema::Yaml12,
                resolve_timestamps,
            };
            match assigned_scalar(ResolvedValue::String("2024-01-02".to_owned()), target).kind {
                YamlNodeKind::Scalar(_, style) => Some(style),
                _ => None,
            }
        };
        assert_eq!(style_for(false), Some(ScalarStyle::Plain));
        assert_eq!(style_for(true), Some(ScalarStyle::DoubleQuoted));
    }
}
