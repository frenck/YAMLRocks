//! The Python-object side of the round-trip AST that is not a read: which
//! mapping keys are `<<` merge keys, the error a read past its copy budget
//! raises, and `python_to_node`, which builds a `YamlNode` from a Python
//! value for assignment back into a `YAMLRocksDocument`. The reads
//! themselves are [`crate::roundtrip::read`].

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use pyo3::prelude::*;
use pyo3::types::{PyDate, PyDict, PyFloat, PyInt, PyList, PyString};

use crate::display::shown;
use crate::ffi::errors::too_deep_to_assign;
use crate::ffi::{YAMLRocksMapping, YAMLRocksScalar, YAMLRocksSequence, YAMLRocksTag};
use crate::include::ResolveTags;
use crate::key_text::Reading;
use crate::limits::MAX_OBJECT_DEPTH;
use crate::parser::TagHandles;
use crate::resolver::{ResolvedValue, Schema};
use crate::roundtrip::anchors::AnchorMap;
use crate::roundtrip::ast::{NodeStyle, NodeTag, YamlNode, YamlNodeKind};
use crate::roundtrip::document::{
    copied_node, Landing, YAMLRocksDocument, YAMLRocksDocumentView, YAMLRocksNode,
};
use crate::roundtrip::key::KeyIdentity;
use crate::roundtrip::restyle;
use crate::scalar_key::KeyEquality;
use crate::scanner::ScalarStyle;
use crate::typeref;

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

/// The error for a read that would copy more than its budget allows of what
/// aliases repeat, raised where the copy starts: the one `loads()` raises for
/// an alias bomb. `files` are the paths of the files read, by `file_id`.
pub(crate) fn alias_bomb_error(
    py: Python<'_>,
    span: crate::scanner::Span,
    files: &[std::path::PathBuf],
) -> PyErr {
    crate::ffi::errors::decode_error(py, &crate::decode::too_many_nodes(span), files)
}

/// How a document reads its scalars, and so how a freshly assigned scalar must
/// be written to read back as the value it was given, and where it is written.
#[derive(Clone, Default)]
pub(crate) struct ScalarTarget {
    /// The document's quote preference: when a string must be quoted, double
    /// or single quotes, to match the style the document re-emits in.
    pub double_quotes: bool,
    /// The schema the document reads its scalars under.
    pub schema: Schema,
    /// The schemas the value is read under: the document's, and that of the
    /// file it is written in, read on its own. A tag must fit the value, and
    /// two keys of a mapping must stay two, under each.
    pub reading_schemas: [Schema; 2],
    /// Whether the document reads a plain timestamp as a `date`/`datetime`.
    pub resolve_timestamps: bool,
    /// The `%TAG` handles of the file the value is written in, which the tag
    /// of a value object (`YAMLRocksTag`, `YAMLRocksScalar`) resolves under.
    pub tag_handles: TagHandles,
    /// The tags the load options resolve, which a value object cannot carry.
    pub resolve_tags: ResolveTags,
    /// Whether the value is written inside a flow collection, where neither
    /// a block scalar nor a block collection has a place.
    pub in_flow: bool,
}

/// How an assigned value is written: as [`ScalarTarget`] says, and for one that
/// holds parsed nodes, with where it goes.
#[derive(Clone)]
pub(crate) struct ValueTarget {
    pub scalars: ScalarTarget,
    /// Where the value goes, for one that holds a parsed node to copy (see
    /// [`holds_parsed_node`]). Without it, a parsed node is refused.
    pub landing: Option<Rc<Landing>>,
}

impl std::ops::Deref for ValueTarget {
    type Target = ScalarTarget;

    fn deref(&self) -> &ScalarTarget {
        &self.scalars
    }
}

/// Where in the value being converted a node sits.
#[derive(Clone, Copy)]
pub(crate) struct Place {
    pub(crate) depth: u32,
    /// The value as a whole, also under a `YAMLRocksTag`, which only tags it.
    pub(crate) is_whole: bool,
    /// Inside a flow collection.
    pub(crate) in_flow: bool,
    /// The key of a mapping entry, which a value object must keep on one line.
    in_key: bool,
}

impl Place {
    /// The place of a child of the node at this place.
    fn child(self, in_flow: bool, in_key: bool) -> Self {
        Self {
            depth: self.depth + 1,
            is_whole: false,
            in_flow,
            in_key,
        }
    }
}

/// Build a fresh AST node from a plain Python value (for assignment) into a
/// document read the way `target` describes.
///
/// A parsed node in it (a document, view, or node cursor) becomes a copy of
/// that node, see [`copied_node`].
///
/// Every node gets a serial of its own, so a path step can tell it apart from
/// another assigned key in the same mapping.
///
/// A value object (`YAMLRocksScalar`, `YAMLRocksTag`, `YAMLRocksSequence`,
/// `YAMLRocksMapping`) brings its tag and style along, by the rules `dumps`
/// writes it by (see [`value_object_node`]).
pub(crate) fn python_to_node(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    target: &ValueTarget,
) -> PyResult<YamlNode> {
    let place = Place {
        depth: 0,
        is_whole: true,
        in_flow: target.in_flow,
        in_key: false,
    };
    python_to_node_depth(py, obj, target, place)
}

/// [`python_to_node`] for a mapping key, which a value object must keep on
/// one line.
pub(crate) fn python_to_key_node(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    target: &ValueTarget,
) -> PyResult<YamlNode> {
    let place = Place {
        depth: 0,
        is_whole: true,
        in_flow: target.in_flow,
        in_key: true,
    };
    python_to_node_depth(py, obj, target, place)
}

fn python_to_node_depth(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    target: &ValueTarget,
    place: Place,
) -> PyResult<YamlNode> {
    // Grow the native stack on demand so assigning a deeply nested object
    // (bounded by `MAX_OBJECT_DEPTH`) cannot overflow a small thread stack; the
    // recursion re-enters here per level. See [`crate::stack`].
    crate::stack::guard(|| python_to_node_depth_inner(py, obj, target, place))
}

fn python_to_node_depth_inner(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    target: &ValueTarget,
    place: Place,
) -> PyResult<YamlNode> {
    use crate::scanner::Span;
    let span = Span::default();

    if place.depth >= MAX_OBJECT_DEPTH {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "value is too deeply nested to assign (possible self-reference)",
        ));
    }

    if obj.is_none() {
        return Ok(assigned_null());
    }
    // Any other object is asked for its value by a method of its own, such as
    // `__index__` or `__float__`, or for the `repr` the error names.
    if crate::stack::on_grown_segment()
        && !is_plain_data(obj)
        && !is_value_object(obj)
        && !is_parsed_node(obj)
    {
        return Err(too_deep_to_assign());
    }
    if is_parsed_node(obj) {
        return match &target.landing {
            Some(landing) if !place.in_key => copied_node(py, obj, target, landing, place),
            _ => Err(parsed_key_error(obj)),
        };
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
    if obj.cast::<PyInt>().is_ok() {
        if crate::typeref::is_exact_int(obj) {
            let literal = crate::ffi::int_literal(obj)?;
            return Ok(assigned_scalar(ResolvedValue::BigInt(literal), target));
        }
        if crate::stack::on_grown_segment() {
            return Err(too_deep_to_assign());
        }

        let base = py.get_type::<PyInt>().call1((obj,))?;
        let literal = crate::ffi::int_literal(&base)?;
        return Ok(assigned_scalar(ResolvedValue::BigInt(literal), target));
    }
    if let Ok(f) = obj.extract::<f64>() {
        return Ok(assigned_scalar(ResolvedValue::Float(f), target));
    }
    if let Ok(s) = obj.extract::<String>() {
        return Ok(assigned_string(s, target, place));
    }
    if let Ok(list) = obj.cast::<PyList>() {
        if place.in_key {
            return Err(collection_key_error());
        }
        // Snapshot the elements before converting any: conversion runs arbitrary
        // Python code (a value's `__float__`, `__str__`, ...), and if that mutates
        // the list, iterating it live could misbehave. Mirrors the fast path.
        let snapshot: Vec<Bound<'_, PyAny>> = list.iter().collect();
        let mut items = Vec::with_capacity(snapshot.len());
        for item in &snapshot {
            let item_place = place.child(place.in_flow, false);
            items.push(converted_item(py, item, target, item_place)?);
        }
        return Ok(YamlNode::new(YamlNodeKind::Sequence(items), span).with_fresh_serial());
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        if place.in_key {
            return Err(collection_key_error());
        }
        // Snapshot the entries before converting any: conversion runs arbitrary
        // Python code (a key/value's `__float__`, `__index__`, `__str__`, ...),
        // and if that mutates the dict, iterating it live panics ("dictionary
        // changed size during iteration"). Mirrors the fast path's `dict_to_pairs`.
        let snapshot = crate::ffi::convert::dict_entries(dict)?;
        // Two keys Python tells apart can be the same one to YAML:
        // `YAMLRocksScalar("x")` and `"x"`, `Decimal("0.1")` and `0.1`, or one
        // moment in the hour a daylight saving change repeats, with a named
        // zone and with its offset.
        let check_keys = !snapshot
            .iter()
            .all(|(key, _)| typeref::is_exact_scalar(key));
        let pairs = mapping_pairs(py, &snapshot, target, place, place.in_flow, check_keys)?;
        return Ok(YamlNode::new(YamlNodeKind::Mapping(pairs), span).with_fresh_serial());
    }
    if let Some(node) = value_object_node(py, obj, target, place)? {
        return Ok(node);
    }
    if obj.is_instance_of::<PyDate>() {
        return timestamp_node(py, obj, target);
    }
    let repr = obj.repr()?.to_string();
    Err(pyo3::exceptions::PyTypeError::new_err(format!(
        "cannot convert {repr} to a YAML node"
    )))
}

/// Whether `obj` is of a type YAML has a kind of node for, so that reading its
/// value runs no method of its own.
///
/// Exact types only: a subclass can define `__index__`, which the integer
/// conversion asks for first. An `int` subclass is the exception, as its value
/// is read straight from the object.
fn is_plain_data(obj: &Bound<'_, PyAny>) -> bool {
    obj.is_instance_of::<PyInt>()
        || obj.is_exact_instance_of::<PyString>()
        || obj.is_exact_instance_of::<PyFloat>()
        || obj.is_exact_instance_of::<PyList>()
        || obj.is_exact_instance_of::<PyDict>()
}

/// Whether `obj` is a live handle onto a node of a round-trip document, which
/// is assigned as a copy of that node.
fn is_parsed_node(obj: &Bound<'_, PyAny>) -> bool {
    obj.is_instance_of::<YAMLRocksDocumentView>()
        || obj.is_instance_of::<YAMLRocksNode>()
        || obj.is_instance_of::<YAMLRocksDocument>()
}

/// Whether `obj` is a parsed node, or a list, dict or value object with one
/// somewhere in it: a write needs to know where such a value goes before it
/// converts it. Runs none of the caller's code.
///
/// What cannot be told counts as well: a value nested past what can be
/// assigned, which the conversion refuses, and one behind an iterator.
pub(crate) fn holds_parsed_node(py: Python<'_>, obj: &Bound<'_, PyAny>) -> bool {
    /// `seen` holds the containers looked into so far, by address. Each is
    /// looked into once: a few lists that each hold the next one twice have
    /// more ways through them than can ever be walked.
    fn holds<'py>(
        py: Python<'py>,
        obj: &Bound<'py, PyAny>,
        depth: u32,
        seen: &mut HashMap<usize, Bound<'py, PyAny>>,
    ) -> bool {
        if is_parsed_node(obj) || depth >= MAX_OBJECT_DEPTH {
            return true;
        }

        let list = obj.cast::<PyList>();
        let dict = obj.cast::<PyDict>();
        let tagged = obj.cast::<YAMLRocksTag>();
        if list.is_err() && dict.is_err() && tagged.is_err() {
            // What these hold can be any iterable, which gives its items once.
            return obj.is_instance_of::<YAMLRocksSequence>()
                || obj.is_instance_of::<YAMLRocksMapping>();
        }
        if seen.insert(obj.as_ptr().addr(), obj.clone()).is_some() {
            return false;
        }

        let mut holds =
            |child: &Bound<'py, PyAny>| crate::stack::guard(|| holds(py, child, depth + 1, seen));
        if let Ok(list) = list {
            return list.iter().any(|item| holds(&item));
        }
        if let Ok(dict) = dict {
            return crate::ffi::convert::dict_table_entries(dict)
                .iter()
                .any(|(_, value)| holds(value));
        }
        tagged.is_ok_and(|tagged| holds(tagged.get().value.bind(py)))
    }

    holds(py, obj, 0, &mut HashMap::new())
}

/// `item`, an item of a list, converted. The comments a parsed node brings
/// along go above the dash.
fn converted_item(
    py: Python<'_>,
    item: &Bound<'_, PyAny>,
    target: &ValueTarget,
    place: Place,
) -> PyResult<YamlNode> {
    let mut node = python_to_node_depth(py, item, target, place)?;
    if let Some(landing) = &target.landing {
        landing.settle_item(&mut node);
    }
    Ok(node)
}

/// Convert the entries of a mapping, the keys on one line, and inside a flow
/// collection when `in_flow`. With `check_keys`, refuse two keys that read as
/// one: pass it unless every key is a [`typeref::is_exact_scalar`].
fn mapping_pairs(
    py: Python<'_>,
    entries: &[(Bound<'_, PyAny>, Bound<'_, PyAny>)],
    target: &ValueTarget,
    place: Place,
    in_flow: bool,
    check_keys: bool,
) -> PyResult<Vec<(YamlNode, YamlNode)>> {
    let mut pairs = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        let mut key = python_to_node_depth(py, key, target, place.child(in_flow, true))?;
        let value = python_to_node_depth(py, value, target, place.child(in_flow, false))?;
        if let Some(landing) = &target.landing {
            landing.settle_pair(&mut key, &value);
        }
        pairs.push((key, value));
    }
    if check_keys {
        refuse_duplicate_keys(&pairs, target)?;
    }
    Ok(pairs)
}

/// Fail when two of the keys of `pairs` read as the same key in a document
/// read the way `target` describes, or in the file it is written in, read on
/// its own: the second would hide the first.
fn refuse_duplicate_keys(pairs: &[(YamlNode, YamlNode)], target: &ValueTarget) -> PyResult<()> {
    let [document_schema, _] = target.reading_schemas;
    for schema in target.reading_schemas {
        let reading = Reading {
            schema,
            resolve_timestamps: target.resolve_timestamps,
        };
        let mut seen = HashSet::with_capacity(pairs.len());
        for (key, _) in pairs {
            let Some(identity) = KeyIdentity::read_as(key, reading, KeyEquality::Python) else {
                continue;
            };
            if seen.insert(identity) {
                continue;
            }
            if schema == document_schema {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "two keys of this mapping read as the same key",
                ));
            }
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "two keys of this mapping read as the same key in the file it is \
                 written in, which reads on its own under YAML {}",
                if schema.is_yaml_11() { "1.1" } else { "1.2" }
            )));
        }
    }
    Ok(())
}

/// Whether `obj` is one of the value objects that bring a tag or a style
/// along.
fn is_value_object(obj: &Bound<'_, PyAny>) -> bool {
    obj.is_instance_of::<YAMLRocksScalar>()
        || obj.is_instance_of::<YAMLRocksTag>()
        || obj.is_instance_of::<YAMLRocksSequence>()
        || obj.is_instance_of::<YAMLRocksMapping>()
}

/// The node for a value object, or `None` for any other object.
///
/// It is built by the rules `dumps` writes the object by, so assigning one
/// writes what dumping it would: the tag and style of a `YAMLRocksScalar`
/// (`style="auto"` picks one, as for a plain `str`), the tag of a
/// `YAMLRocksTag` on its converted value, the tag and layout of a
/// `YAMLRocksSequence` or `YAMLRocksMapping`. On top of those rules, what
/// would not read back as the object says where it is written is refused
/// with a `ValueError`:
///
/// - a style the emitter would trade for another one there, like a block
///   scalar or a block collection inside a flow collection, or a plain
///   scalar holding a flow indicator there,
/// - a collection as a mapping key, or a block scalar as one,
/// - a tag that does not fit the value (`!!int` on `abc`), the merge key
///   tag, or a tag the load options resolve (`!include` with
///   `OPT_INCLUDES`),
/// - two keys of one mapping that read as one,
/// - a comment, which the node cursor sets where the value lands.
///
/// Kept out of line, so its locals stay out of the frames of the recursion
/// through plain lists and dicts.
#[inline(never)]
fn value_object_node(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    target: &ValueTarget,
    place: Place,
) -> PyResult<Option<YamlNode>> {
    if let Ok(tagged) = obj.cast::<YAMLRocksTag>() {
        let tagged = tagged.get();
        crate::ffi::convert::validate_tag(&tagged.tag)?;
        let mut node = python_to_node_depth(
            py,
            tagged.value.bind(py),
            target,
            Place {
                depth: place.depth + 1,
                ..place
            },
        )?;
        if node.tag().is_some() {
            return Err(crate::ffi::convert::nested_tag_error());
        }
        if let Some(source) = node.source() {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "cannot write tag {} on this value: it is written as a '{}' directive, \
                 which is its tag",
                shown(&tagged.tag),
                source.tag.resolved()
            )));
        }
        node.set_tag(Some(NodeTag::from(restyle::value_object_tag(
            tagged.tag.clone(),
            &target.tag_handles,
        ))));
        settle_tag(&mut node, target)?;
        return Ok(Some(node));
    }

    if let Ok(scalar) = obj.cast::<YAMLRocksScalar>() {
        let scalar = scalar.get();
        refuse_value_object_comments(
            &scalar.comment,
            &scalar.comment_before,
            &scalar.comment_after,
        )?;
        let mut node = match (scalar.style, &scalar.tag) {
            // Untagged and unstyled, it is the string it holds.
            (None, None) => assigned_string(scalar.value.clone(), target, place),
            (style, tag) => {
                if let Some(style) = style {
                    refuse_unwritable_style(&scalar.value, style, place)?;
                }
                let mut node = crate::ffi::scalar_node(
                    scalar.value.clone(),
                    style,
                    tag.clone(),
                    target.double_quotes,
                    target.schema,
                    place.in_flow,
                    place.in_key,
                )?
                .with_fresh_serial();
                node.synthetic = false;
                node.set_style_chosen(style.is_some());

                // `dumps` leaves out a core tag the text reads as without it.
                // Here it stays: it overrides the tag of the value it replaces,
                // and it reads as itself whatever the document's schema, with
                // timestamps on too.
                let tag = match node.take_tag() {
                    Some(written) => Some(written.written().to_owned()),
                    None => crate::ffi::descriptor_tag(tag.clone())?,
                };
                let tag = tag.map(|tag| restyle::value_object_tag(tag, &target.tag_handles));
                node.set_tag(tag.map(NodeTag::from));
                node
            }
        };
        settle_tag(&mut node, target)?;
        return Ok(Some(node));
    }

    if let Ok(sequence) = obj.cast::<YAMLRocksSequence>() {
        let sequence = sequence.get();
        refuse_value_object_comments(
            &sequence.comment,
            &sequence.comment_before,
            &sequence.comment_after,
        )?;
        let in_flow = collection_in_flow(sequence.flow, place)?;
        let tag = crate::ffi::descriptor_tag(sequence.tag.clone())?;
        let values: Vec<Bound<'_, PyAny>> = sequence
            .items
            .bind(py)
            .try_iter()?
            .collect::<PyResult<_>>()?;
        let mut items = Vec::with_capacity(values.len());
        for value in &values {
            let item_place = place.child(in_flow, false);
            items.push(converted_item(py, value, target, item_place)?);
        }
        let node = collection_node(YamlNodeKind::Sequence(items), sequence.flow, tag, target)?;
        return Ok(Some(node));
    }

    if let Ok(mapping) = obj.cast::<YAMLRocksMapping>() {
        let mapping = mapping.get();
        refuse_value_object_comments(
            &mapping.comment,
            &mapping.comment_before,
            &mapping.comment_after,
        )?;
        let in_flow = collection_in_flow(mapping.flow, place)?;
        let tag = crate::ffi::descriptor_tag(mapping.tag.clone())?;
        let entries = mapping.entries(py)?;
        let pairs = mapping_pairs(py, &entries, target, place, in_flow, true)?;
        let node = collection_node(YamlNodeKind::Mapping(pairs), mapping.flow, tag, target)?;
        return Ok(Some(node));
    }

    Ok(None)
}

/// Fail when a value object carries a comment. Where an assigned value lands
/// decides where a comment around it is written, and the position keeps its
/// own, so the node cursor sets one once the value is in.
fn refuse_value_object_comments(
    comment: &Option<String>,
    comment_before: &Option<String>,
    comment_after: &Option<String>,
) -> PyResult<()> {
    if comment.is_none() && comment_before.is_none() && comment_after.is_none() {
        return Ok(());
    }
    Err(pyo3::exceptions::PyValueError::new_err(
        "a value object assigned into a round-trip document cannot carry comments; \
         assign it without them and set them through the node cursor",
    ))
}

/// Fail when `text` cannot be written in `style` at `place`.
fn refuse_unwritable_style(text: &str, style: ScalarStyle, place: Place) -> PyResult<()> {
    let block = matches!(style, ScalarStyle::Literal | ScalarStyle::Folded);
    let reason = if block && place.in_key {
        Some("a block scalar cannot be a mapping key")
    } else {
        restyle::unwritable_in(text, style, place.in_flow)
    };
    match reason {
        Some(reason) => Err(pyo3::exceptions::PyValueError::new_err(format!(
            "a {} scalar cannot hold this value here: {reason}",
            style.name()
        ))),
        None => Ok(()),
    }
}

/// The error for a collection as a key of a mapping a value object brings:
/// a list or a dict as much as a `YAMLRocksSequence` or `YAMLRocksMapping`,
/// also under a `YAMLRocksTag`. No check tells two such keys apart, and two
/// pairs keyed `[1]` would be written, of which `to_dict()` keeps one.
fn collection_key_error() -> PyErr {
    pyo3::exceptions::PyValueError::new_err(
        "a collection cannot be a mapping key of a round-trip document",
    )
}

/// Whether the entries of a collection value object at `place`, laid out as
/// `flow` asks, are inside a flow collection. A collection is never a key,
/// and never a block one inside a flow collection.
fn collection_in_flow(flow: Option<bool>, place: Place) -> PyResult<bool> {
    if place.in_key {
        return Err(collection_key_error());
    }
    if place.in_flow && flow == Some(false) {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "a block collection cannot be written inside a flow collection",
        ));
    }
    Ok(place.in_flow || flow == Some(true))
}

/// A collection node of `kind`, laid out as `flow` asks (the emitter's choice
/// for `None`), under `tag`.
fn collection_node(
    kind: YamlNodeKind,
    flow: Option<bool>,
    tag: Option<String>,
    target: &ValueTarget,
) -> PyResult<YamlNode> {
    let mut node = YamlNode::new(kind, crate::scanner::Span::default()).with_fresh_serial();
    if flow == Some(true) {
        node.style = NodeStyle::Flow;
    }
    node.set_tag(tag.map(|tag| NodeTag::from(restyle::value_object_tag(tag, &target.tag_handles))));
    settle_tag(&mut node, target)?;
    Ok(node)
}

/// Resolve the tag of the converted value object `node` under the `%TAG`
/// handles where it is written, and fail when that tag does not fit it (see
/// [`restyle::tag_refusal`]). A null under a tag is no longer one the null
/// style spells, but the tag alone, as a load of `key: !t` gives.
fn settle_tag(node: &mut YamlNode, target: &ValueTarget) -> PyResult<()> {
    let Some(tag) = node.take_tag() else {
        return Ok(());
    };
    let tag = NodeTag::resolving(tag.written().to_owned(), &target.tag_handles);
    if let Some(reason) = restyle::tag_refusal(
        node,
        Some(&tag),
        &target.reading_schemas,
        target.resolve_tags,
    ) {
        return Err(pyo3::exceptions::PyValueError::new_err(format!(
            "cannot write tag {} on this value: {reason}",
            shown(tag.written())
        )));
    }

    node.set_tag(Some(tag));
    if matches!(node.kind, YamlNodeKind::Null) {
        node.synthetic = false;
    }
    Ok(())
}

/// The node for `obj`, a `date` or `datetime`: its ISO text, plain, as `dumps`
/// writes it. Fails where the document would not read that text back as `obj`:
/// one that reads no timestamps gives a string, and an offset with seconds in
/// it is no YAML timestamp.
#[inline(never)]
fn timestamp_node(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    target: &ValueTarget,
) -> PyResult<YamlNode> {
    if !target.resolve_timestamps {
        let repr = obj.repr()?;
        return Err(pyo3::exceptions::PyTypeError::new_err(format!(
            "cannot assign {repr}: this document reads a date as a string; \
             load it with OPT_TIMESTAMPS, or assign its isoformat()"
        )));
    }

    let text: String = obj.call_method0("isoformat")?.extract()?;
    // The texts are compared, not the values: a time in the hour a daylight
    // saving change repeats or skips never equals one in another time zone.
    let reads_back = match crate::resolver::timestamp::parse(&text) {
        Some(timestamp) => crate::ffi::convert::timestamp_to_py(py, &timestamp)?
            .bind(py)
            .call_method0("isoformat")?
            .eq(&text)?,
        None => false,
    };
    if !reads_back {
        let repr = obj.repr()?;
        return Err(pyo3::exceptions::PyValueError::new_err(format!(
            "cannot assign {repr}: YAML has no timestamp that reads back as the same value"
        )));
    }

    Ok(fresh_scalar(text, ScalarStyle::Plain))
}

/// The error for a parsed node, `obj`, as a mapping key: a key is plain data.
/// The message names the type alone: a handle's `repr()` reads its document,
/// and the error must not depend on that document being readable.
fn parsed_key_error(obj: &Bound<'_, PyAny>) -> PyErr {
    let (name, plain_data) = if obj.is_instance_of::<YAMLRocksDocumentView>() {
        ("YAMLRocksDocumentView", "view.to_dict()")
    } else if obj.is_instance_of::<YAMLRocksNode>() {
        ("YAMLRocksNode", "node.value")
    } else {
        ("YAMLRocksDocument", "doc.to_dict()")
    };
    pyo3::exceptions::PyTypeError::new_err(format!(
        "cannot write a {name} as a mapping key; use its plain data instead, \
         such as {plain_data}"
    ))
}

/// A freshly assigned null. It is marked synthetic so re-emission applies the
/// document's null style without disturbing loaded (untouched) nulls.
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
pub(crate) fn assigned_scalar(value: ResolvedValue, target: &ScalarTarget) -> YamlNode {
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
            let style = one_line_string_style(&s, target, target.in_flow);
            (s, style)
        }
    };
    fresh_scalar(text, style)
}

/// The style of a freshly assigned string that is no block scalar, written
/// inside a flow collection when `in_flow`.
fn one_line_string_style(text: &str, target: &ScalarTarget, in_flow: bool) -> ScalarStyle {
    let style = assigned_string_style(text, target.double_quotes, target.schema, in_flow);

    // The quoting rules are the fast encoder's, which know the schema but
    // not whether this document reads timestamps. Under `OPT_TIMESTAMPS`
    // a plain date-shaped string would read back as a `date`.
    let reads_as_date = style == ScalarStyle::Plain
        && target.resolve_timestamps
        && crate::resolver::timestamp::parse(text).is_some();
    if !reads_as_date {
        style
    } else if crate::emit_util::single_quotable(text, target.double_quotes) {
        ScalarStyle::SingleQuoted
    } else {
        ScalarStyle::DoubleQuoted
    }
}

fn fresh_scalar(text: String, style: ScalarStyle) -> YamlNode {
    YamlNode::new(
        YamlNodeKind::Scalar(text, style),
        crate::scanner::Span::default(),
    )
    .with_fresh_serial()
}

/// How a value that picks its own style reads where it is written, which the
/// quotes or the block style of the scalar it replaces are kept by (see
/// [`restyle::keep_style`]).
#[derive(Clone, Copy)]
pub(crate) struct OwnStyle {
    /// The schemas it is read under, as [`ScalarTarget::reading_schemas`].
    pub schemas: [Schema; 2],
    /// Whether the document reads a plain timestamp as a `date`/`datetime`.
    pub resolve_timestamps: bool,
}

/// [`OwnStyle`] for `obj` written the way `target` describes, when it picks
/// its own style: a `str`, or a `YAMLRocksScalar` with neither a style nor a
/// tag, which is the string it holds. `None` for any other value, whose style
/// is its own or not a scalar's.
pub(crate) fn own_style(obj: &Bound<'_, PyAny>, target: &ValueTarget) -> Option<OwnStyle> {
    let picks_its_own = obj.is_instance_of::<pyo3::types::PyString>()
        || obj
            .cast::<YAMLRocksScalar>()
            .is_ok_and(|scalar| scalar.get().style.is_none() && scalar.get().tag.is_none());
    picks_its_own.then_some(OwnStyle {
        schemas: target.reading_schemas,
        resolve_timestamps: target.resolve_timestamps,
    })
}

/// A freshly assigned string at `place`: a literal block scalar (`|`) for a
/// text over more lines, where `dumps` writes one, and where a block scalar
/// can stand, so not inside a flow collection nor as a key. Any other string
/// is plain or quoted, as [`one_line_string_style`] says.
fn assigned_string(text: String, target: &ScalarTarget, place: Place) -> YamlNode {
    let literal = !place.in_flow && !place.in_key && crate::emit_util::use_literal_block(&text);
    let style = if literal {
        ScalarStyle::Literal
    } else {
        one_line_string_style(&text, target, place.in_flow)
    };
    fresh_scalar(text, style)
}

/// Choose the scalar style for a freshly assigned string. Unquoted when it can be
/// plain; otherwise the document's quote preference (double by default). A
/// single-quoted scalar cannot hold a line break or a literal quote, so those
/// fall back to double even in single-quote mode, mirroring the fast encoder.
/// `in_flow` is whether it is written inside a flow collection.
pub(crate) fn assigned_string_style(
    value: &str,
    double_quotes: bool,
    schema: Schema,
    in_flow: bool,
) -> ScalarStyle {
    // Use the fast encoder's quoting rules verbatim rather than a second,
    // weaker check: a divergent copy let edited values (newlines, `...`, number
    // and bool/null look-alikes, leading indicators) emit unquoted and reparse
    // as a different value or as broken YAML, defeating round-trip fidelity. The
    // document's schema governs, so an edit to a 1.1 document quotes a `y`/`1:30`
    // that only 1.1 would re-read as a non-string.
    let quoted = crate::encode::needs_quoting(value, schema)
        || (in_flow && crate::encode::needs_quoting_in_flow(value, schema));
    if !quoted {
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
                ..ScalarTarget::default()
            };
            match assigned_scalar(ResolvedValue::String("2024-01-02".to_owned()), &target).kind {
                YamlNodeKind::Scalar(_, style) => Some(style),
                _ => None,
            }
        };
        assert_eq!(style_for(false), Some(ScalarStyle::Plain));
        assert_eq!(style_for(true), Some(ScalarStyle::DoubleQuoted));
    }
}
