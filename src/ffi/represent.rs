//! The `represent` emitter protocol for `dumps`: an optional host callback that
//! describes how its own Python objects emit, through the `Scalar`/`Sequence`/
//! `Mapping` node descriptors exposed here. See ADR-021.
//!
//! The callback is invoked for every value the emitter is about to emit,
//! builtins included. It returns a descriptor (emit it this way) or `None` (defer
//! to the built-in rendering). The descriptors carry the *original* host child
//! objects, not pre-rendered nodes, so the lowering below drives the recursion
//! and the emitter keeps owning indentation, flow, anchors, and stack depth.
//!
//! Lowering targets the round-trip [`YamlNode`] tree and the round-trip emitter,
//! which already speaks per-node style (`plain`/`single`/`double`/`literal`/
//! `folded`), per-node tags, and block/flow layout, rather than the fast `Value`
//! emitter, which speaks none of them. A value the host defers on is rendered the
//! built-in way: a compound (dict/list/set/dataclass/enum/numpy/tagged, or a
//! `default` result) decomposes into child objects that recurse back through
//! `represent` (so every value is offered to the callback), while a scalar leaf
//! goes through the shared `python_to_value` pipeline and a `Value`-to-node
//! bridge, so `default`/`serializers` and datetime/dataclass/numpy handling
//! compose and deferred output stays byte-for-byte identical to a plain `dumps`.

use std::collections::{HashMap, HashSet};

use pyo3::exceptions::{PyRecursionError, PyValueError};
use pyo3::gc::{PyTraverseError, PyVisit};
use pyo3::prelude::*;
use pyo3::types::{
    PyBool, PyBytes, PyDict, PyFloat, PyFrozenSet, PyInt, PyList, PySet, PyString, PyTuple, PyType,
};

use crate::decode::Value;
use crate::encode::compare_keys;
use crate::ffi::convert::{
    bad_serializer_result, dict_entries, is_enum, nested_tag_error, numpy_child, python_to_value,
    repeated_key_error, set_items, validate_tag, EncodeCtx, ObjectArena,
};
use crate::ffi::options::DumpOptions;
use crate::ffi::YAMLRocksTag;
use crate::limits::MAX_OBJECT_DEPTH;
use crate::parser::TagHandles;
use crate::resolver::{ScalarKind, Schema};
use crate::roundtrip::ast::{HeadComment, NodeStyle, NodeTag, YamlNode, YamlNodeKind};
use crate::roundtrip::composer::repeated_key_in_tree;
use crate::roundtrip::document::{
    foot_comments, inline_comment_text, renders_foot, split_comment_lines,
};
use crate::roundtrip::value::assigned_string_style;
use crate::scanner::{ScalarStyle, Span};

pyo3::import_exception!(yamlrocks.exceptions, YAMLRocksUnserializableError);

/// A scalar node descriptor returned by a `represent` callback: the text to emit,
/// an optional explicit tag, and a style. `style="auto"` lets the emitter apply
/// its implicit-resolver quoting; an explicit style is validated against the
/// value and then honored.
#[pyclass(name = "YAMLRocksScalar", module = "yamlrocks", frozen)]
pub struct YAMLRocksScalar {
    pub(crate) value: String,
    pub(crate) tag: Option<String>,
    /// The chosen style, or `None` for `"auto"` (let the emitter decide).
    pub(crate) style: Option<ScalarStyle>,
    #[pyo3(get)]
    pub(crate) comment: Option<String>,
    #[pyo3(get)]
    pub(crate) comment_before: Option<String>,
    #[pyo3(get)]
    pub(crate) comment_after: Option<String>,
}

#[pymethods]
impl YAMLRocksScalar {
    #[new]
    #[pyo3(signature = (value, *, tag=None, style="auto", comment=None, comment_before=None, comment_after=None))]
    fn new(
        value: String,
        tag: Option<String>,
        style: Option<&str>,
        comment: Option<String>,
        comment_before: Option<String>,
        comment_after: Option<String>,
    ) -> PyResult<Self> {
        Ok(Self {
            value,
            tag,
            style: parse_style(style)?,
            comment: inline_comment_text(comment)?,
            comment_before: comment_lines(comment_before, "comment_before")?,
            comment_after: comment_lines(comment_after, "comment_after")?,
        })
    }

    #[getter]
    fn value(&self) -> &str {
        &self.value
    }

    #[getter]
    fn tag(&self) -> Option<&str> {
        self.tag.as_deref()
    }

    #[getter]
    fn style(&self) -> &'static str {
        self.style.map_or("auto", ScalarStyle::name)
    }

    fn __repr__(&self) -> String {
        let style = self.style.map_or("auto", ScalarStyle::name);
        match &self.tag {
            Some(tag) => format!(
                "YAMLRocksScalar({:?}, tag={tag:?}, style={style:?})",
                self.value
            ),
            None => format!("YAMLRocksScalar({:?}, style={style:?})", self.value),
        }
    }
}

/// Snapshot a descriptor's child iterable. A one-shot iterable (a generator,
/// `dict.items()`, `map`) is drained into a list right away: a descriptor may be
/// lowered more than once (returned for several objects), and consuming the
/// iterable at lowering time would silently emit an empty collection from the
/// second use on. A list or tuple is kept as passed and read at dump time.
///
/// This also pins every reference cycle through a descriptor to pass through a
/// Python container the garbage collector can clear, which is what makes the
/// `__traverse__` support below sufficient without a `__clear__`.
fn snapshot_iterable(py: Python<'_>, iterable: Py<PyAny>) -> PyResult<Py<PyAny>> {
    let bound = iterable.bind(py);
    if bound.is_instance_of::<PyList>() || bound.is_instance_of::<PyTuple>() {
        return Ok(iterable);
    }
    Ok(py.get_type::<PyList>().call1((bound,))?.unbind())
}

/// A sequence node descriptor: its items (original host objects, re-dispatched
/// through `represent`), an optional tag, and an optional flow override.
#[pyclass(name = "YAMLRocksSequence", module = "yamlrocks", frozen)]
pub struct YAMLRocksSequence {
    pub(crate) items: Py<PyAny>,
    pub(crate) tag: Option<String>,
    pub(crate) flow: Option<bool>,
    #[pyo3(get)]
    pub(crate) comment: Option<String>,
    #[pyo3(get)]
    pub(crate) comment_before: Option<String>,
    #[pyo3(get)]
    pub(crate) comment_after: Option<String>,
}

#[pymethods]
impl YAMLRocksSequence {
    #[new]
    #[pyo3(signature = (items, *, tag=None, flow=None, comment=None, comment_before=None, comment_after=None))]
    fn new(
        py: Python<'_>,
        items: Py<PyAny>,
        tag: Option<String>,
        flow: Option<bool>,
        comment: Option<String>,
        comment_before: Option<String>,
        comment_after: Option<String>,
    ) -> PyResult<Self> {
        // The comments are checked first: a refusal after the snapshot would
        // leave a one-shot iterator of the caller drained, with nothing to show
        // for it.
        let comment = inline_comment_text(comment)?;
        let comment_before = comment_lines(comment_before, "comment_before")?;
        let comment_after = comment_lines(comment_after, "comment_after")?;

        Ok(Self {
            items: snapshot_iterable(py, items)?,
            tag,
            flow,
            comment,
            comment_before,
            comment_after,
        })
    }

    #[getter]
    fn items(&self, py: Python<'_>) -> Py<PyAny> {
        self.items.clone_ref(py)
    }

    #[getter]
    fn tag(&self) -> Option<&str> {
        self.tag.as_deref()
    }

    #[getter]
    fn flow(&self) -> Option<bool> {
        self.flow
    }

    /// Report the held items to the garbage collector, so a reference cycle
    /// through a descriptor (an item that reaches back to it) is collectable
    /// instead of leaking.
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.items)
    }
}

/// A mapping node descriptor: its `(key, value)` pairs (original host objects,
/// re-dispatched through `represent`), an optional tag, and a flow override.
#[pyclass(name = "YAMLRocksMapping", module = "yamlrocks", frozen)]
pub struct YAMLRocksMapping {
    pub(crate) pairs: Py<PyAny>,
    pub(crate) tag: Option<String>,
    pub(crate) flow: Option<bool>,
    #[pyo3(get)]
    pub(crate) comment: Option<String>,
    #[pyo3(get)]
    pub(crate) comment_before: Option<String>,
    #[pyo3(get)]
    pub(crate) comment_after: Option<String>,
}

#[pymethods]
impl YAMLRocksMapping {
    #[new]
    #[pyo3(signature = (pairs, *, tag=None, flow=None, comment=None, comment_before=None, comment_after=None))]
    fn new(
        py: Python<'_>,
        pairs: Py<PyAny>,
        tag: Option<String>,
        flow: Option<bool>,
        comment: Option<String>,
        comment_before: Option<String>,
        comment_after: Option<String>,
    ) -> PyResult<Self> {
        // The comments are checked first: a refusal after the snapshot would
        // leave a one-shot iterator of the caller drained, with nothing to show
        // for it.
        let comment = inline_comment_text(comment)?;
        let comment_before = comment_lines(comment_before, "comment_before")?;
        let comment_after = comment_lines(comment_after, "comment_after")?;

        Ok(Self {
            pairs: snapshot_iterable(py, pairs)?,
            tag,
            flow,
            comment,
            comment_before,
            comment_after,
        })
    }

    #[getter]
    fn pairs(&self, py: Python<'_>) -> Py<PyAny> {
        self.pairs.clone_ref(py)
    }

    #[getter]
    fn tag(&self) -> Option<&str> {
        self.tag.as_deref()
    }

    #[getter]
    fn flow(&self) -> Option<bool> {
        self.flow
    }

    /// Report the held pairs to the garbage collector, so a reference cycle
    /// through a descriptor (a pair that reaches back to it) is collectable
    /// instead of leaking.
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.pairs)
    }
}

impl YAMLRocksMapping {
    /// The `(key, value)` pairs, each checked to be a tuple of two.
    pub(crate) fn entries<'py>(
        &self,
        py: Python<'py>,
    ) -> PyResult<Vec<(Bound<'py, PyAny>, Bound<'py, PyAny>)>> {
        let mut entries = Vec::new();
        for pair in self.pairs.bind(py).try_iter()? {
            let pair = pair?;
            // Each pair must be a 2-tuple, as the type advertises. Accepting
            // any 2-item sequence would let a longer tuple silently drop
            // items, or a 2-character string be read as `(key, value)`.
            let pair = pair.cast_into::<PyTuple>().map_err(|_| {
                pyo3::exceptions::PyValueError::new_err(
                    "a YAMLRocksMapping pair must be a (key, value) tuple",
                )
            })?;
            if pair.len() != 2 {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "a YAMLRocksMapping pair must be a (key, value) tuple of exactly two items",
                ));
            }
            entries.push((pair.get_item(0)?, pair.get_item(1)?));
        }
        Ok(entries)
    }
}

/// Validate a descriptor's multi-line comment with the same rules as the node
/// cursor, normalizing every line break to `\n` (the form the getter returns).
fn comment_lines(text: Option<String>, attribute: &str) -> PyResult<Option<String>> {
    if text.is_none() {
        return Ok(None);
    }
    Ok(Some(split_comment_lines(text, attribute)?.join("\n")))
}

/// Attach descriptor comments to the existing emitter's node representation.
///
/// `comment_after` follows the node cursor's rule: it only has a place to render
/// at the end of a collection or at the document root, so anywhere else it is a
/// `ValueError` rather than a comment that silently disappears.
fn with_comments(
    mut node: YamlNode,
    before: Option<&str>,
    inline: Option<&str>,
    after: Option<&str>,
    is_root: bool,
) -> PyResult<YamlNode> {
    if after.is_some() && !is_root && !renders_foot(&node) {
        return Err(PyValueError::new_err(
            "comment_after is only supported on a mapping, a sequence, or the \
             document root",
        ));
    }

    if let Some(text) = before {
        node.set_head_comments(text.lines().map(HeadComment::above).collect());
    }
    node.set_inline_comment(inline.map(str::to_owned));
    if let Some(text) = after {
        let in_brackets = !is_root && node.style == NodeStyle::Flow;
        node.set_foot_comments(foot_comments(text.lines().map(str::to_owned), in_brackets));
    }
    Ok(node)
}

/// Move the last pair's leading value comment onto its key: a comment above an
/// entry renders above the key, just as it does through the live node comment
/// API.
///
/// It works on the pair after it is pushed, and out of line, on purpose:
/// `mapping_node` is part of the recursive lowering, and borrowing the freshly
/// lowered value there kept a whole extra `YamlNode` in every recursion frame
/// (about 270 bytes on Windows x64), cutting the supported nesting depth there
/// by about 5%.
#[inline(never)]
fn lift_head_to_key(pairs: &mut [(YamlNode, YamlNode)]) {
    if let Some((key, value)) = pairs.last_mut() {
        let lifted = value.take_head_comments();
        if !lifted.is_empty() {
            key.head_comments_mut().extend(lifted);
        }
    }
}

/// Drop a partly built mapping and hand back the error that stopped it, for
/// the error paths of [`Lower::mapping_node`].
///
/// Out of line and cold on purpose, like [`key_comment_error`]: `mapping_node`
/// is part of the recursive lowering, and inlined there this rarely taken path
/// grew every recursion frame (by about 270 bytes on Windows x64), which cut the
/// supported nesting depth there by about 5%.
#[cold]
#[inline(never)]
fn abandon_mapping(key: YamlNode, pairs: Vec<(YamlNode, YamlNode)>, err: PyErr) -> PyErr {
    drop(key);
    drop(pairs);
    err
}

/// Why `key` cannot be emitted as a mapping key, if it carries comments that
/// would break it. A key must stay on one line: an inline comment or a comment
/// after it has no place there, and a comment anywhere inside a collection key
/// spreads that key over several lines. A comment *before* the key itself is
/// fine; it renders above the key's line.
///
/// Kept out of line: it runs at every level of the recursive lowering, and its
/// work list would otherwise sit in every recursion frame.
#[inline(never)]
fn key_comment_error(key: &YamlNode) -> Option<PyErr> {
    if key.comments().inline.is_some() || !key.comments().foot.is_empty() {
        return Some(PyValueError::new_err(
            "a mapping key cannot carry an inline comment or comment_after",
        ));
    }

    let mut pending: Vec<&YamlNode> = Vec::new();
    push_children(key, &mut pending);
    while let Some(node) = pending.pop() {
        let commented = !node.comments().head.is_empty()
            || node.comments().inline.is_some()
            || !node.comments().foot.is_empty();
        if commented {
            return Some(PyValueError::new_err(
                "a comment inside a mapping key is not supported, since the key \
                 must stay on one line",
            ));
        }
        push_children(node, &mut pending);
    }
    None
}

/// Queue a node's direct children for an iterative walk.
fn push_children<'a>(node: &'a YamlNode, pending: &mut Vec<&'a YamlNode>) {
    match &node.kind {
        YamlNodeKind::Sequence(items) => pending.extend(items),
        YamlNodeKind::Mapping(pairs) => {
            for (key, value) in pairs {
                pending.push(key);
                pending.push(value);
            }
        }
        YamlNodeKind::Scalar(..) | YamlNodeKind::Alias(_) | YamlNodeKind::Null => {}
    }
}

/// Map a style name to a [`ScalarStyle`], or `None` for `"auto"` (and the
/// unset default). Any other name is a `ValueError`, so a typo fails loudly
/// rather than silently emitting the wrong style.
pub(crate) fn parse_style(style: Option<&str>) -> PyResult<Option<ScalarStyle>> {
    Ok(match style {
        None | Some("auto") => None,
        Some("plain") => Some(ScalarStyle::Plain),
        Some("single") => Some(ScalarStyle::SingleQuoted),
        Some("double") => Some(ScalarStyle::DoubleQuoted),
        Some("literal") => Some(ScalarStyle::Literal),
        Some("folded") => Some(ScalarStyle::Folded),
        Some(other) => {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "invalid scalar style {other:?}: expected one of 'auto', 'plain', \
                 'single', 'double', 'literal', 'folded'"
            )))
        }
    })
}

/// Lower a Python object into a synthetic [`YamlNode`] tree using `represent`,
/// ready for the round-trip emitter. Detects shared objects and emits them once
/// with an anchor, aliasing the repeats.
pub(crate) fn represent_to_node(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    represent: &Bound<'_, PyAny>,
    encode: EncodeCtx<'_>,
    options: &DumpOptions,
) -> PyResult<YamlNode> {
    let mut ctx = Lower {
        py,
        represent,
        encode,
        sort_keys: options.sort_keys,
        flow_all: options.flow_style,
        double_quotes: options.double_quotes,
        schema: options.schema,
        seen: HashSet::new(),
        aliased: HashSet::new(),
        delegated: false,
        retained: Vec::new(),
        arena: ObjectArena::new(),
    };
    let mut root = ctx
        .lower(obj, 0, false, false)
        .map_err(|err| translate_recursion_error(py, err))?;
    // Turn the raw `id()` markers left on shared nodes into real anchor names,
    // dropping them from nodes that were never aliased.
    name_anchors(&mut root, &ctx.aliased, &mut HashMap::new(), &mut 0);

    // Checked on the finished tree: a key can be an alias, and a descriptor can
    // write one as anything.
    match repeated_key_in_tree(&root, options.written_reading())? {
        Some(key) => Err(repeated_key_error(&key)),
        None => Ok(root),
    }
}

/// Carries the lowering invariants plus the shared-object tracking. `seen` holds
/// the `id()` of every aliasable object lowered so far; `aliased` holds those
/// that turned up again (so a name is worth minting). `encode` is the full
/// `dumps` encode context, used to render a deferred scalar leaf through the same
/// pipeline as a plain `dumps` (so `default`/`serializers`/datetime compose).
struct Lower<'py, 'r, 'c> {
    py: Python<'py>,
    represent: &'r Bound<'py, PyAny>,
    encode: EncodeCtx<'c>,
    sort_keys: bool,
    flow_all: bool,
    double_quotes: bool,
    schema: Schema,
    seen: HashSet<usize>,
    aliased: HashSet<usize>,
    /// Whether the node just produced by [`Lower::render`] came from lowering a
    /// *different* Python object in the rendered object's place (an Enum's
    /// value, a numpy `tolist()`/`item()`, a `default` result). Set by the
    /// delegating branches immediately before they return and consumed
    /// (`mem::take`) by `lower_inner` right after `render`, so it is `false`
    /// outside that window. A field rather than a `(YamlNode, bool)` return
    /// value on purpose: the wider return type measurably fattened every
    /// recursion frame in debug builds and shrank the supported nesting depth.
    delegated: bool,
    /// A strong reference to every object recorded in `seen`, so its `id()`
    /// (a raw pointer) stays valid for the whole lowering. Without this a
    /// temporary from `default`/numpy could be freed and its address reused by a
    /// later temporary, which would then be misread as an alias to the first.
    retained: Vec<Py<PyAny>>,
    /// Keeps alive what a scalar leaf's conversion through `python_to_value`
    /// borrows from, while its value becomes a node.
    arena: ObjectArena<'py>,
}

impl<'py> Lower<'py, '_, '_> {
    /// Lower one value. `in_flow` means the node lands inside a flow collection
    /// (block layout and block scalars are invalid there); `in_key` means it is
    /// a mapping key (emitted inline, so collections default to flow and block
    /// scalar styles downgrade to quotes, matching the fast path's key
    /// rendering).
    fn lower(
        &mut self,
        obj: &Bound<'_, PyAny>,
        depth: u32,
        in_flow: bool,
        in_key: bool,
    ) -> PyResult<YamlNode> {
        // This descent re-enters Python at every level (the callback, `default`,
        // serializers), so it cannot grow onto a fresh stack segment the way the
        // pure-Rust descents do ([`crate::stack::guard`]): CPython checks its C
        // stack against the thread's original bounds, and Python code running on
        // a grown segment aborts with a fatal "Unrecoverable stack overflow"
        // instead of raising. When headroom runs low, fail with the same clean
        // error the depth cap gives (the type and message the fast path raises
        // for the same too-deep input).
        if !crate::stack::python_call_headroom() {
            return Err(too_deep_error());
        }
        self.lower_inner(obj, depth, in_flow, in_key)
    }

    fn lower_inner(
        &mut self,
        obj: &Bound<'_, PyAny>,
        depth: u32,
        in_flow: bool,
        in_key: bool,
    ) -> PyResult<YamlNode> {
        if depth >= MAX_OBJECT_DEPTH {
            return Err(too_deep_error());
        }

        // A non-scalar object (matching PyYAML's `ignore_aliases`) is aliasable: a
        // repeat becomes an alias, and a first occurrence is marked before its
        // children are lowered so a cycle resolves to an alias instead of looping.
        let aliasable = is_aliasable(obj);
        let id = obj.as_ptr() as usize;
        if aliasable {
            if self.seen.contains(&id) {
                self.aliased.insert(id);
                return Ok(synthetic(
                    YamlNodeKind::Alias(id.to_string()),
                    NodeStyle::Block,
                    None,
                ));
            }
            self.seen.insert(id);
            // Keep the object alive so its `id()` cannot be reused mid-lowering.
            self.retained.push(obj.clone().unbind());
        }

        let mut node = self.render(obj, depth, in_flow, in_key)?;
        // Consume the delegation flag unconditionally, so it can never leak
        // past this render into a sibling's bookkeeping.
        let delegated_child = std::mem::take(&mut self.delegated);
        if !aliasable {
            return Ok(node);
        }
        // `render` either materializes a *new* node for this object (a
        // container/scalar it built, with no anchor yet) or delegates
        // transparently to a child (enum value, numpy, a `default` result),
        // reported explicitly by `delegated_child`. The node-shape checks stay
        // as a defensive backstop: a delegated child's node may carry the
        // child's anchor or be an alias, and neither may ever be re-owned here.
        let delegated = delegated_child
            || matches!(node.kind, YamlNodeKind::Alias(_))
            || node.anchor().is_some();
        if !delegated {
            // A node this object materialized itself: stamp its id, which
            // `name_anchors` later turns into a real anchor name (or strips if it
            // was never aliased). A cycle back into it (e.g. `d["self"] = d`) has
            // already recorded an alias to this id, which now resolves.
            node.set_anchor(Some(id.to_string()));
            return Ok(node);
        }
        // Delegated: this object produced no node of its own. If something inside
        // the delegated subtree aliased back to *this* object, there is no node
        // bearing its identity for that alias to resolve to (a `default` that
        // returns a container holding the original, or a value that resolves only
        // to itself). Raise, as a plain `dumps` does for such input.
        if self.aliased.contains(&id) {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "cannot serialize a value that refers only to itself",
            ));
        }
        // Otherwise the delegated node keeps the child's identity; untrack this
        // object so a later occurrence re-dispatches rather than aliasing an id no
        // node defines.
        self.seen.remove(&id);
        Ok(node)
    }

    /// The node for `obj`: the representer's result, or the built-in rendering
    /// when the host defers. Alias bookkeeping is the caller's ([`lower_inner`]).
    ///
    /// Delegation (the node came from lowering *another* Python object in this
    /// object's place: an Enum's value, a numpy `tolist()`/`item()`, a `default`
    /// result) is reported through [`Lower::delegated`], set by those branches
    /// in [`Lower::deferred_node`]. A delegating object must not claim the
    /// node's identity, so a per-occurrence conversion reruns for a repeat,
    /// exactly as a plain `dumps` does; inferring delegation from the node shape
    /// instead would misclassify a scalar `default` result (no anchor to see)
    /// and alias the wrapper, caching a stateful `default`'s first result.
    fn render(
        &mut self,
        obj: &Bound<'_, PyAny>,
        depth: u32,
        in_flow: bool,
        in_key: bool,
    ) -> PyResult<YamlNode> {
        let described = self.represent.call1((obj,))?;
        if !described.is_none() {
            // A descriptor describes *this* object, which owns the node.
            return self.descriptor_to_node(&described, depth, in_flow, in_key);
        }
        self.deferred_node(obj, depth, in_flow, in_key)
    }

    /// Built-in rendering for a value the host deferred on. A compound value
    /// decomposes into child objects that recurse back through `represent` (so
    /// every value is offered to the callback); a scalar leaf goes through the
    /// shared `python_to_value` pipeline so datetime/Decimal/... and the
    /// numeric/string formatting match a plain `dumps` byte-for-byte.
    fn deferred_node(
        &mut self,
        obj: &Bound<'_, PyAny>,
        depth: u32,
        in_flow: bool,
        in_key: bool,
    ) -> PyResult<YamlNode> {
        // `None` renders as a null before anything else, including the
        // `serializers` registry, matching the fast path (which short-circuits
        // `is_none` at the top, so a registered `NoneType` serializer never
        // fires there either).
        if obj.is_none() {
            return Ok(synthetic(YamlNodeKind::Null, NodeStyle::Block, None));
        }
        // Primitive scalars, and their subclasses (an `IntEnum`, a `str`/`bytes`
        // subclass), are converted directly, before the `serializers` registry,
        // matching the fast path's dispatch order: a registered primitive
        // subclass is emitted as its builtin, not routed through its serializer.
        if obj.is_instance_of::<PyBool>()
            || obj.is_instance_of::<PyInt>()
            || obj.is_instance_of::<PyFloat>()
            || obj.is_instance_of::<PyString>()
            || obj.is_instance_of::<PyBytes>()
        {
            let value = python_to_value(self.py, self.rebind(obj), &self.arena, self.encode)?;
            return Ok(self.value_to_node(value, in_flow, in_key));
        }
        if let Ok(dict) = obj.cast::<PyDict>() {
            // Snapshot before recursing: `represent` runs arbitrary Python that
            // could mutate the dict mid-walk (which `PyDict_Next` forbids).
            let entries = dict_entries(dict);
            return self.mapping_node(entries, depth, None, None, in_flow, in_key);
        }
        if let Ok(list) = obj.cast::<PyList>() {
            return self.sequence_node(list.iter().collect(), depth, None, None, in_flow, in_key);
        }
        if let Ok(tuple) = obj.cast::<PyTuple>() {
            return self.sequence_node(tuple.iter().collect(), depth, None, None, in_flow, in_key);
        }
        if let Ok(set) = obj.cast::<PySet>() {
            let items = set_items(set.as_any())?.iter().collect();
            return self.sequence_node(items, depth, None, None, in_flow, in_key);
        }
        if let Ok(set) = obj.cast::<PyFrozenSet>() {
            let items = set_items(set.as_any())?.iter().collect();
            return self.sequence_node(items, depth, None, None, in_flow, in_key);
        }
        // A load-side custom-tagged value (`OPT_PASSTHROUGH_TAG` output). The
        // wrapper owns the tagged node it produces (the inner value's identity
        // is untracked by `tagged_node`), so a repeated wrapper aliases: the
        // same tag either way, losslessly.
        if let Ok(tag_obj) = obj.cast::<YAMLRocksTag>() {
            let tagged = tag_obj.get();
            let (tag, inner) = (tagged.tag.clone(), tagged.value.clone_ref(self.py));
            return self.tagged_node(tag, inner.bind(self.py), depth, in_flow, in_key);
        }
        // A `serializers` entry for this exact type: a custom `!tag value`. The
        // registry is keyed on the type, so the serialized object owns its
        // tagged node and a repeat aliases to the same (deterministic) result.
        if let Some(registry) = self.encode.tags {
            if let Some(func) = registry.bind(self.py).get_item(obj.get_type())? {
                let result = func.call1((obj,))?;
                return self.serializer_result_node(&result, depth, in_flow, in_key);
            }
        }
        // datetime/date/time → ISO scalar, checked before Enum and dataclass to
        // match the fast path's `special_type_to_value` order: an Enum or
        // dataclass that also exposes `isoformat()` serializes as that scalar, not
        // as its members or fields. Honors `OPT_PASSTHROUGH_DATETIME` (the
        // converter returns `None` when passthrough is on, falling through to the
        // Enum/dataclass/`default` handling exactly as the fast path does). The
        // datetime itself owns the scalar (a rendering, not a delegation).
        if let Some(value) = crate::ffi::convert::datetime_to_value(obj, self.encode)? {
            return Ok(self.value_to_node(value, in_flow, in_key));
        }
        // Enum: its value, re-dispatched — a delegation, so the member never
        // claims the value's node. Through `lower` (not `render`) so the depth
        // increments and the stack headroom check applies.
        if is_enum(obj)? {
            let node = self.lower(&obj.getattr("value")?, depth + 1, in_flow, in_key)?;
            self.delegated = true;
            return Ok(node);
        }
        // Dataclass instance: a mapping of its fields.
        if !self.encode.passthrough_dataclass
            && obj.hasattr("__dataclass_fields__")?
            && !obj.is_instance_of::<PyType>()
        {
            let fields = obj.getattr("__dataclass_fields__")?;
            let mut entries: Vec<(Bound<'_, PyAny>, Bound<'_, PyAny>)> = Vec::new();
            for name in fields.try_iter()? {
                let name = name?;
                let value = obj.getattr(name.cast::<PyString>()?.to_str()?)?;
                entries.push((name, value));
            }
            return self.mapping_node(entries, depth, None, None, in_flow, in_key);
        }
        // numpy array/scalar (opt-in): re-dispatch its list/scalar form through
        // `lower` (depth-bounded, headroom-checked) — a delegation, since
        // `tolist()`/`item()` mint a fresh child per call.
        if self.encode.serialize_numpy {
            if let Some(child) = numpy_child(self.py, obj)? {
                let node = self.lower(&child, depth + 1, in_flow, in_key)?;
                self.delegated = true;
                return Ok(node);
            }
        }
        // A scalar leaf (str/int/float/bool/None/datetime/Decimal/UUID/Path/...).
        // Render it through the shared pipeline with `default` disabled.
        let no_default = EncodeCtx {
            default: None,
            ..self.encode
        };
        match python_to_value(self.py, self.rebind(obj), &self.arena, no_default) {
            Ok(value) => Ok(self.value_to_node(value, in_flow, in_key)),
            // Only an *unrecognized type* falls back to `default`, matching the
            // fast path; a genuine encode error (non-UTF-8 bytes, a lone
            // surrogate) is propagated unchanged rather than masked by `default`.
            // The result re-dispatches through `lower` so its children reach
            // `represent` and a non-progressing `default` is depth-bounded. A
            // delegation: the callback may mint a fresh result per occurrence
            // (even a stateful scalar), so the original object never claims the
            // result's node and a repeat re-invokes `default`, as a plain
            // `dumps` does.
            Err(err) if err.is_instance_of::<YAMLRocksUnserializableError>(self.py) => {
                match self.encode.default {
                    Some(default) => {
                        let result = default.call1(self.py, (obj,))?;
                        // Disable `default` while lowering its result, matching the
                        // fast path (which converts a `default` result with
                        // `default` off): a result that is itself unsupported
                        // raises rather than re-invoking `default`. `represent`
                        // still sees the result and its children.
                        let prev = self.encode.default.take();
                        let lowered = self.lower(result.bind(self.py), depth + 1, in_flow, in_key);
                        self.encode.default = prev;
                        let node = lowered?;
                        self.delegated = true;
                        Ok(node)
                    }
                    None => Err(err),
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Turn a `represent` return value (a `Scalar`/`Sequence`/`Mapping`) into a
    /// node.
    ///
    /// Kept out of line on purpose: inlined into the recursive `render`, its
    /// locals would be reserved in every recursion frame, including the deferred
    /// path that never calls it, and the supported nesting depth on a small
    /// (1 MB) stack drops by about 6%.
    #[inline(never)]
    fn descriptor_to_node(
        &mut self,
        described: &Bound<'_, PyAny>,
        depth: u32,
        in_flow: bool,
        in_key: bool,
    ) -> PyResult<YamlNode> {
        if let Ok(scalar) = described.cast::<YAMLRocksScalar>() {
            let scalar = scalar.get();
            let node = scalar_node(
                scalar.value.clone(),
                scalar.style,
                scalar.tag.clone(),
                self.double_quotes,
                self.schema,
                in_flow,
                in_key,
            )?;
            return with_comments(
                node,
                scalar.comment_before.as_deref(),
                scalar.comment.as_deref(),
                scalar.comment_after.as_deref(),
                depth == 0,
            );
        }
        if let Ok(seq) = described.cast::<YAMLRocksSequence>() {
            let seq = seq.get();
            let items: Vec<Bound<'_, PyAny>> = seq
                .items
                .bind(self.py)
                .try_iter()?
                .collect::<PyResult<_>>()?;
            let node =
                self.sequence_node(items, depth, seq.tag.clone(), seq.flow, in_flow, in_key)?;
            return with_comments(
                node,
                seq.comment_before.as_deref(),
                seq.comment.as_deref(),
                seq.comment_after.as_deref(),
                depth == 0,
            );
        }
        if let Ok(map) = described.cast::<YAMLRocksMapping>() {
            let map = map.get();
            let entries = map.entries(self.py)?;
            let node =
                self.mapping_node(entries, depth, map.tag.clone(), map.flow, in_flow, in_key)?;
            return with_comments(
                node,
                map.comment_before.as_deref(),
                map.comment.as_deref(),
                map.comment_after.as_deref(),
                depth == 0,
            );
        }
        Err(pyo3::exceptions::PyTypeError::new_err(
            "a represent callback must return a yamlrocks.YAMLRocksScalar, \
             yamlrocks.YAMLRocksSequence, yamlrocks.YAMLRocksMapping, or None",
        ))
    }

    /// Build a mapping node from Python `(key, value)` pairs, sorting keys when
    /// requested and lowering each key and value (so they reach `represent`).
    fn mapping_node(
        &mut self,
        entries: Vec<(Bound<'_, PyAny>, Bound<'_, PyAny>)>,
        depth: u32,
        tag: Option<String>,
        flow: Option<bool>,
        in_flow: bool,
        in_key: bool,
    ) -> PyResult<YamlNode> {
        let tag = descriptor_tag(tag)?;
        let flow = self.flowing(flow, in_flow, in_key);
        let ordered = self.sorted_pairs(entries);
        let mut pairs: Vec<(YamlNode, YamlNode)> = Vec::with_capacity(ordered.len());
        for (key, val) in &ordered {
            // Keys lower with `in_key` set: whatever a key decomposes to — a
            // container, an Enum value, a `default` result — is emitted inline
            // (a flow collection, a quoted scalar), matching the fast path,
            // which has no explicit-key form of its own.
            let key_node = self.lower(key, depth + 1, flow, true)?;
            if let Some(err) = key_comment_error(&key_node) {
                return Err(abandon_mapping(key_node, pairs, err));
            }
            match self.lower(val, depth + 1, flow, false) {
                Ok(val_node) => {
                    pairs.push((key_node, val_node));
                    lift_head_to_key(&mut pairs);
                }
                Err(err) => return Err(abandon_mapping(key_node, pairs, err)),
            }
        }
        Ok(synthetic(
            YamlNodeKind::Mapping(pairs),
            node_style(flow),
            tag,
        ))
    }

    /// Build a sequence node from Python items, lowering each (so they reach
    /// `represent`).
    fn sequence_node(
        &mut self,
        items: Vec<Bound<'_, PyAny>>,
        depth: u32,
        tag: Option<String>,
        flow: Option<bool>,
        in_flow: bool,
        in_key: bool,
    ) -> PyResult<YamlNode> {
        let tag = descriptor_tag(tag)?;
        let flow = self.flowing(flow, in_flow, in_key);
        let mut out: Vec<YamlNode> = Vec::with_capacity(items.len());
        for item in &items {
            out.push(self.lower(item, depth + 1, flow, false)?);
        }
        Ok(synthetic(
            YamlNodeKind::Sequence(out),
            node_style(flow),
            tag,
        ))
    }

    /// A tagged node: lower `inner` (its children still reach `represent`) and
    /// attach the validated tag. `inner` goes through `lower` at the next depth so
    /// it is depth-bounded and headroom-checked; a serializer that returns a tag
    /// wrapping its own input therefore aliases (and is rejected below) instead of
    /// recursing without bound.
    ///
    /// The tag arrives through the shared `YAMLRocksTag`/`serializers` channel,
    /// which a plain `dumps` validates as written: no canonical-URI normalization
    /// here (that is a porting affordance for descriptor tags only), so both
    /// paths accept and reject exactly the same tags.
    fn tagged_node(
        &mut self,
        tag: String,
        inner: &Bound<'_, PyAny>,
        depth: u32,
        in_flow: bool,
        in_key: bool,
    ) -> PyResult<YamlNode> {
        validate_tag(&tag)?;
        let mut node = self.lower(inner, depth + 1, in_flow, in_key)?;
        // An alias cannot carry a tag (nor an anchor); a tag wrapping a
        // self-referential or already-shared value is unrepresentable.
        if matches!(node.kind, YamlNodeKind::Alias(_)) {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "cannot attach a tag to a self-referential or shared value",
            ));
        }
        // One node carries one tag: wrapping an already-tagged value (a nested
        // `YAMLRocksTag`, or an inner value whose type serializes tagged) would
        // silently drop one of the two, so it is rejected on both paths with
        // the same shared error.
        if node.tag().is_some() {
            return Err(nested_tag_error());
        }
        // The tag belongs to *this* occurrence (the wrapper), not to the inner
        // value: untrack the inner value so a later occurrence lowers a fresh
        // copy instead of aliasing the tagged node (an alias would silently
        // inherit the tag). A value that aliased back into this subtree (a
        // self-reference) cannot be untracked, and keeping its anchor is no
        // better: every inner self-alias, and any later bare occurrence, would
        // resolve to the *tagged* node and inherit the tag. Unrepresentable.
        if let Some(marker) = node.anchor() {
            if let Ok(id) = marker.parse::<usize>() {
                if self.aliased.contains(&id) {
                    return Err(pyo3::exceptions::PyValueError::new_err(
                        "cannot attach a tag to a self-referential or shared value",
                    ));
                }
                node.set_anchor(None);
                self.seen.remove(&id);
            }
        }
        node.set_tag(Some(written_tag(tag)));
        Ok(node)
    }

    /// Interpret a `serializers` callback result: a `YAMLRocksTag` or a
    /// `(tag, value)` tuple, both producing a tagged node.
    fn serializer_result_node(
        &mut self,
        result: &Bound<'_, PyAny>,
        depth: u32,
        in_flow: bool,
        in_key: bool,
    ) -> PyResult<YamlNode> {
        if let Ok(tag_obj) = result.cast::<YAMLRocksTag>() {
            let tagged = tag_obj.get();
            let (tag, inner) = (tagged.tag.clone(), tagged.value.clone_ref(self.py));
            return self.tagged_node(tag, inner.bind(self.py), depth, in_flow, in_key);
        }
        if let Ok(tuple) = result.cast::<PyTuple>() {
            if tuple.len() == 2 {
                let tag: String = tuple.get_item(0)?.extract()?;
                let value = tuple.get_item(1)?;
                return self.tagged_node(tag, &value, depth, in_flow, in_key);
            }
        }
        // The shared error the fast path raises for the same malformed registry,
        // so `represent` never changes the `serializers` error contract.
        Err(bad_serializer_result())
    }

    /// Whether a collection emits in flow style: forced when already inside a flow
    /// collection (a block child would be invalid there); else the descriptor's
    /// explicit `flow=` (which can opt a key back into the explicit `? ` block
    /// form); else forced for a mapping key, since the fast path emits a
    /// collection key inline as a flow collection; else the document-wide
    /// `OPT_FLOW_STYLE` default.
    fn flowing(&self, flow: Option<bool>, in_flow: bool, in_key: bool) -> bool {
        in_flow || flow.unwrap_or(in_key || self.flow_all)
    }

    /// Order a mapping's `(key, value)` pairs for emission. With `sort_keys` set,
    /// sort by a key derived directly from the Python key object ([`SortKey::of`]):
    /// null, then booleans, then numbers numerically, then strings lexically, then
    /// everything else in input order. Sorting happens here, before the values are
    /// lowered, so anchor detection follows the final emission order (sorting after
    /// would risk emitting an alias before its anchor).
    ///
    /// A key that needs a conversion beyond the primitives (a `datetime`/`UUID`/
    /// `Path`/`Decimal`, an `Enum`, a container, a custom object) keeps input
    /// order rather than being ranked by its rendered form. Ranking it would mean
    /// running the conversion here and again when the key is lowered (a double
    /// call, observable for a stateful `isoformat`/`__fspath__`), and the sort
    /// must precede lowering for anchor ordering, so the two cannot share one
    /// conversion. A plain `dumps` orders such keys by their converted form and a
    /// container key by input order; this matches the container case and diverges
    /// only for the converting types, an accepted, documented limitation for the
    /// exotic case of a mapping keyed on such objects under `sort_keys`. A
    /// `bytes` key is the exception: its conversion is a pure UTF-8 view, so it
    /// sorts with the strings exactly as a plain `dumps` does.
    fn sorted_pairs<'a>(
        &self,
        pairs: Vec<(Bound<'a, PyAny>, Bound<'a, PyAny>)>,
    ) -> Vec<(Bound<'a, PyAny>, Bound<'a, PyAny>)> {
        if !self.sort_keys {
            return pairs;
        }
        let mut keyed: Vec<(SortKey, Bound<'a, PyAny>, Bound<'a, PyAny>)> = pairs
            .into_iter()
            .enumerate()
            .map(|(i, (k, v))| (SortKey::of(&k, i), k, v))
            .collect();
        keyed.sort_by(|(a, _, _), (b, _, _)| a.cmp(b));
        keyed.into_iter().map(|(_, k, v)| (k, v)).collect()
    }

    /// `obj` as a handle of this lowering's own `'py`, which the arena
    /// requires; a free reborrow, no new reference.
    fn rebind<'a>(&self, obj: &'a Bound<'_, PyAny>) -> &'a Bound<'py, PyAny> {
        obj.as_unbound().bind(self.py)
    }

    /// A fast-path [`Value`] as a node: [`value_to_node`] in the styles of this
    /// dump.
    fn value_to_node(&self, value: Value<'_>, in_flow: bool, in_key: bool) -> YamlNode {
        let written = WrittenAs {
            double_quotes: self.double_quotes,
            schema: self.schema,
            sort_keys: self.sort_keys,
        };
        value_to_node(value, written, in_flow, in_key)
    }
}

/// The tag of a written node, read the way it loads: a verbatim standard tag
/// (`!<tag:yaml.org,2002:str>`) is the tag it names.
fn written_tag(tag: String) -> NodeTag {
    NodeTag::resolving(tag, &TagHandles::default())
}

/// The settings of a dump that decide how a [`Value`] is written.
#[derive(Clone, Copy)]
struct WrittenAs {
    double_quotes: bool,
    schema: Schema,
    sort_keys: bool,
}

/// The mapping key `key` as the node it is written as under `schema`, with the
/// keys of a mapping inside it sorted when `sort_keys` is set.
pub(crate) fn written_key(key: &Value<'_>, schema: Schema, sort_keys: bool) -> YamlNode {
    let written = WrittenAs {
        // Which quotes a string gets makes no difference to what it reads as.
        double_quotes: true,
        schema,
        sort_keys,
    };
    value_to_node(crate::stack::clone_value_tree(key), written, false, true)
}

/// Bridge a fast-path [`Value`] (from the deferred scalar-leaf pipeline) into a
/// synthetic node, choosing the same styles the fast encoder would so the
/// round-trip emitter reproduces its bytes. `in_flow` and `in_key` force a
/// block scalar (`literal`/`folded`) to a quoted style, since it is invalid
/// inside a flow collection and as a key.
fn value_to_node(value: Value<'_>, written: WrittenAs, in_flow: bool, in_key: bool) -> YamlNode {
    // Grow the native stack on demand: the `Value` tree is bounded by the
    // encoder's depth guard, but the walk still recurses per level.
    crate::stack::guard(|| value_to_node_inner(value, written, in_flow, in_key))
}

fn value_to_node_inner(
    value: Value<'_>,
    written: WrittenAs,
    in_flow: bool,
    in_key: bool,
) -> YamlNode {
    use crate::decode::Value as V;

    // A collection as a key is written in flow style.
    let children_in_flow = in_flow || in_key;
    match value {
        V::Null => synthetic(YamlNodeKind::Null, NodeStyle::Block, None),
        V::Bool(b) => scalar_plain(if b { "true" } else { "false" }),
        V::Int(i) => scalar_plain(i.to_string()),
        V::BigInt(s) => scalar_plain(s.into_owned()),
        V::Float(f) => scalar_plain(crate::emit_util::canonical_float(f)),
        V::String(s) => {
            let style = flow_safe_style(
                auto_string_style(&s, written.double_quotes, written.schema, in_flow),
                in_flow || in_key,
            );
            synthetic(
                YamlNodeKind::Scalar(s.into_owned(), style),
                NodeStyle::Block,
                None,
            )
        }
        V::PlainTimestamp(text) => scalar_plain(text.into_owned()),
        V::Timestamp(ts) => scalar_plain(ts.to_iso()),
        V::Sequence(items) => {
            let items = items
                .into_iter()
                .map(|v| value_to_node(v, written, children_in_flow, false))
                .collect();
            synthetic(YamlNodeKind::Sequence(items), NodeStyle::Block, None)
        }
        V::Mapping(mut pairs) => {
            if written.sort_keys {
                pairs.sort_by(|(a, _), (b, _)| compare_keys(a, b));
            }
            let pairs = pairs
                .into_iter()
                .map(|(k, v)| {
                    (
                        value_to_node(k, written, children_in_flow, true),
                        value_to_node(v, written, children_in_flow, false),
                    )
                })
                .collect();
            synthetic(YamlNodeKind::Mapping(pairs), NodeStyle::Block, None)
        }
        V::Tagged(tag, inner) => {
            let mut node = value_to_node(inner.value, written, in_flow, in_key);
            node.set_tag(Some(written_tag(tag)));
            node
        }
        // The value comes from Python objects, which never make one.
        V::Shared(_) => unreachable!("a shared node outside a decoded tree"),
    }
}

/// Whether `obj` is aliasable: shared occurrences should emit an anchor and
/// alias rather than duplicate. Mirrors PyYAML's `ignore_aliases`, which never
/// aliases `None`, `bool`, `int`, `float`, `str`, `bytes`, or the empty tuple
/// (interned/immutable scalars and the `()` singleton, whose `id()` would collide
/// spuriously), and aliases everything else, so a shared mapping/sequence/set or a
/// custom object represented as one is deduped, and a cycle through any of them
/// resolves to an alias.
fn is_aliasable(obj: &Bound<'_, PyAny>) -> bool {
    !(obj.is_none()
        || obj.is_instance_of::<PyBool>()
        || obj.is_instance_of::<PyInt>()
        || obj.is_instance_of::<PyFloat>()
        || obj.is_instance_of::<PyString>()
        || obj.is_instance_of::<PyBytes>()
        // The empty tuple is a CPython singleton, so `[(), ()]` would otherwise
        // alias spuriously; PyYAML excludes it too.
        || obj.cast::<PyTuple>().is_ok_and(|t| t.is_empty()))
}

/// A total-ordered sort key for a mapping key under `sort_keys`, derived directly
/// from the Python key object. Mirrors the fast path's `compare_keys` ranking for
/// primitives (null, bool, number, string): integers within `i64` compare exactly
/// and larger ones as `f64` (as `compare_keys` treats a `BigInt`), and integers
/// and floats share one numeric rank compared numerically, so a primitive key
/// sorts identically to a plain `dumps`. Every other key (a custom object, a
/// container, or a special type like `datetime`/`UUID`/`Path` that the fast path
/// would stringify) falls into `Other`, tie-broken by input index to keep input
/// order; ranking those by their rendered form would require converting the key
/// twice (see `sorted_pairs`), so it is deliberately not done.
#[derive(PartialEq)]
enum SortKey {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Other(usize),
}

impl SortKey {
    fn of(obj: &Bound<'_, PyAny>, index: usize) -> Self {
        if obj.is_none() {
            return SortKey::Null;
        }
        // `bool` is an `int` subclass, so test it first.
        if let Ok(b) = obj.cast::<PyBool>() {
            return SortKey::Bool(b.is_true());
        }
        if obj.is_instance_of::<PyInt>() {
            // Compare exactly within `i64` and fall back to `f64` beyond it,
            // matching the fast path's `compare_keys` (which compares `i64` keys
            // exactly and a `BigInt` as `f64`, so two integers past `i64` that
            // round to the same `f64` tie and keep insertion order).
            return match obj.extract::<i64>() {
                Ok(i) => SortKey::Int(i),
                // Beyond `i64`, compare as `f64` like `compare_keys` does for a
                // `BigInt`. Read the literal rather than `extract::<f64>()`:
                // a value past `f64`'s range makes `extract` raise `OverflowError`
                // (which would drop the key to `Other`, ranked after strings),
                // whereas parsing yields `±inf`, keeping the key numeric (rank 2)
                // and tying on insertion order, exactly as the fast path. Reduce
                // to a base `int` first (`int(obj)`), like `int_to_value`: a
                // subclass could override `__str__` to return non-numeric text,
                // which would parse as `NaN` while the fast path sorts by the real
                // numeric value.
                Err(_) => {
                    let f = obj
                        .py()
                        .get_type::<PyInt>()
                        .call1((obj,))
                        .ok()
                        .and_then(|base| crate::ffi::int_literal(&base).ok())
                        .map_or(f64::NAN, |literal| {
                            crate::resolver::bigint::to_f64(&literal)
                        });
                    SortKey::Float(f)
                }
            };
        }
        if obj.is_instance_of::<PyFloat>() {
            if let Ok(f) = obj.extract::<f64>() {
                return SortKey::Float(f);
            }
        }
        if let Ok(s) = obj.cast::<PyString>() {
            if let Ok(text) = s.to_str() {
                return SortKey::Str(text.to_owned());
            }
        }
        // The fast path converts `bytes` to its UTF-8 text and sorts it with the
        // strings; mirror that. Invalid UTF-8 falls to `Other` — lowering such a
        // key raises the same encode error as a plain `dumps`, so its rank is
        // never observable.
        if let Ok(bytes) = obj.cast::<PyBytes>() {
            if let Ok(text) = std::str::from_utf8(bytes.as_bytes()) {
                return SortKey::Str(text.to_owned());
            }
        }
        SortKey::Other(index)
    }

    fn rank(&self) -> u8 {
        match self {
            SortKey::Null => 0,
            SortKey::Bool(_) => 1,
            // Integers and floats share the numeric rank, as in `compare_keys`.
            SortKey::Int(_) | SortKey::Float(_) => 2,
            SortKey::Str(_) => 3,
            SortKey::Other(_) => 4,
        }
    }

    /// A number's `f64` value, for cross-representation numeric ordering.
    fn as_f64(&self) -> f64 {
        match self {
            SortKey::Int(i) => *i as f64,
            SortKey::Float(f) => *f,
            _ => f64::NAN,
        }
    }

    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        self.rank()
            .cmp(&other.rank())
            .then_with(|| match (self, other) {
                (SortKey::Bool(a), SortKey::Bool(b)) => a.cmp(b),
                // Two exact integers compare exactly; a mix with a float compares
                // numerically as `f64`.
                (SortKey::Int(a), SortKey::Int(b)) => a.cmp(b),
                (SortKey::Str(a), SortKey::Str(b)) => a.cmp(b),
                (SortKey::Other(a), SortKey::Other(b)) => a.cmp(b),
                _ if self.rank() == 2 => self.as_f64().total_cmp(&other.as_f64()),
                _ => Ordering::Equal,
            })
    }
}

/// Replace the raw `id()` markers left on aliasable nodes with real anchor names.
/// An object that turned up more than once (in `aliased`) gets a sequential
/// `id001`-style name shared by its anchor and every alias; one that never
/// repeated has its marker stripped. Pre-order, so an anchor is named before the
/// aliases that reference it.
fn name_anchors(
    node: &mut YamlNode,
    aliased: &HashSet<usize>,
    names: &mut HashMap<usize, String>,
    counter: &mut usize,
) {
    // Grow the native stack on demand so walking a deeply nested synthetic tree
    // (bounded by `MAX_OBJECT_DEPTH`) cannot overflow a small thread stack,
    // matching every other `YamlNode` descent. See [`crate::stack`].
    crate::stack::guard(|| name_anchors_inner(node, aliased, names, counter))
}

fn name_anchors_inner(
    node: &mut YamlNode,
    aliased: &HashSet<usize>,
    names: &mut HashMap<usize, String>,
    counter: &mut usize,
) {
    if let Some(marker) = node.take_anchor() {
        // A marker is always a decimal `id()`; a real anchor never reaches here.
        if let Ok(id) = marker.parse::<usize>() {
            if aliased.contains(&id) {
                let name = names.entry(id).or_insert_with(|| {
                    *counter += 1;
                    format!("id{counter:03}")
                });
                node.set_anchor(Some(name.clone()));
            }
        }
    }
    match &mut node.kind {
        YamlNodeKind::Alias(marker) => {
            if let Ok(id) = marker.parse::<usize>() {
                if let Some(name) = names.get(&id) {
                    *marker = name.clone();
                }
            }
        }
        YamlNodeKind::Mapping(pairs) => {
            for (key, val) in pairs {
                name_anchors(key, aliased, names, counter);
                name_anchors(val, aliased, names, counter);
            }
        }
        YamlNodeKind::Sequence(items) => {
            for item in items {
                name_anchors(item, aliased, names, counter);
            }
        }
        _ => {}
    }
}

/// A synthetic plain scalar node, for a value that is inherently plain-safe (a
/// bool/int/float/timestamp token from the fast-path `Value`).
fn scalar_plain(text: impl Into<String>) -> YamlNode {
    synthetic(
        YamlNodeKind::Scalar(text.into(), ScalarStyle::Plain),
        NodeStyle::Block,
        None,
    )
}

/// Build a synthetic node (edited-in, not parsed) with the given kind, layout,
/// and tag. Synthetic nulls follow the document's null style on re-emission.
fn synthetic(kind: YamlNodeKind, style: NodeStyle, tag: Option<String>) -> YamlNode {
    let mut node = YamlNode::new(kind, Span::default());
    node.synthetic = true;
    node.style = style;
    node.set_tag(tag.map(written_tag));
    node
}

/// The error for input nested too deeply to lower: the same type and message
/// the fast path raises for the same input (`convert::encode`'s depth guard),
/// so the two paths keep one error contract for deep nesting.
fn too_deep_error() -> PyErr {
    crate::ffi::errors::unserializable_error(
        "object is too deeply nested to serialize (possible self-reference)".to_string(),
    )
}

/// Turn a `RecursionError` that escaped the lowering into [`too_deep_error`],
/// keeping the original as its cause; any other error passes through.
///
/// CPython can run out of stack before [`crate::stack::python_call_headroom`]
/// does: on musl it budgets a fixed C stack (about 1 MB) instead of asking the
/// OS, and raises a clean `RecursionError` at its own limit. This runs once the
/// lowering has fully unwound, because building the replacement exception calls
/// into Python, which at the depth the error was raised would just hit the
/// limit again.
fn translate_recursion_error(py: Python<'_>, err: PyErr) -> PyErr {
    if !err.is_instance_of::<PyRecursionError>(py) {
        return err;
    }

    let translated = too_deep_error();
    translated.set_cause(py, Some(err));
    translated
}

/// Block or flow layout for a collection node.
fn node_style(flow: bool) -> NodeStyle {
    if flow {
        NodeStyle::Flow
    } else {
        NodeStyle::Block
    }
}

/// Why an explicit scalar `style` cannot represent `value` without changing it
/// on reload, or `None` if it can. Double quotes escape anything and are never
/// rejected; every other style has content it cannot hold:
///
/// - No style but double quotes can hold a YAML 1.1 line break (NEL, LS, PS):
///   written raw, PyYAML reads it as the end of the line, so the rest of the
///   value can turn into new structure there. Only an escape (`\N`, `\L`,
///   `\P`) is safe.
/// - A block scalar (`literal`/`folded`) normalizes line endings and cannot hold
///   a `\r` or a non-printable control. Anything else it holds exactly: the
///   emitter writes an indentation indicator for leading spaces and spells a
///   folded scalar's line breaks so they read back unchanged.
/// - A `single` scalar cannot escape: a line break folds (or fails to parse)
///   and a control character would be written raw, which `loads` rejects.
/// - A `plain` scalar has no quoting at all: content that re-reads as
///   structure, a comment, another node, or trimmed whitespace silently changes
///   the document ([`plain_lossiness`]). Content that merely re-reads as another
///   *type* (`"true"`, `"1.5"`) stays allowed — that type change is the
///   documented use of an explicit plain style.
pub(crate) fn style_lossiness(value: &str, style: ScalarStyle) -> Option<&'static str> {
    if style != ScalarStyle::DoubleQuoted && crate::emit_util::contains_yaml_11_line_break(value) {
        return Some(YAML_11_LINE_BREAK_REASON);
    }

    match style {
        ScalarStyle::DoubleQuoted => None,
        ScalarStyle::Plain => plain_lossiness(value),
        ScalarStyle::SingleQuoted => {
            if value.contains('\n') || value.contains('\r') {
                Some("single quotes cannot hold a line break")
            } else if value
                .chars()
                .any(|c| c != '\t' && ((c as u32) < 0x20 || crate::emit_util::is_non_printable(c)))
            {
                Some("single quotes cannot escape a control character")
            } else {
                None
            }
        }
        ScalarStyle::Literal | ScalarStyle::Folded => {
            // A block scalar normalizes line endings and cannot hold a `\r` or a
            // non-printable control.
            if value.contains('\r') {
                return Some("it contains a carriage return");
            }
            if value.chars().any(crate::emit_util::is_non_printable) {
                return Some("it contains a non-printable control character");
            }
            None
        }
    }
}

/// The reason [`style_lossiness`] gives for a YAML 1.1 line break (NEL, LS,
/// PS) in any style but double quotes.
const YAML_11_LINE_BREAK_REASON: &str =
    "it contains a NEL, LS, or PS character, which YAML 1.1 readers such as PyYAML \
     read as a line break";

/// Why an explicit `plain` style cannot represent `value`: with no quotes, any
/// content the scanner reads as structure, a comment, another node kind, a
/// document marker, or foldable whitespace silently changes the document on
/// reload. Mirrors the hazards `needs_quoting` guards on the auto path, minus
/// the type-resolution rules: re-reading as another type is the point of
/// forcing `plain`.
fn plain_lossiness(value: &str) -> Option<&'static str> {
    if value.is_empty() {
        return Some("an empty string has no plain rendering");
    }
    if value.contains('\n') || value.contains('\r') {
        return Some("a plain scalar cannot hold a line break");
    }
    if value
        .chars()
        .any(|c| c == '\t' || (c as u32) < 0x20 || crate::emit_util::is_non_printable(c))
    {
        return Some("it contains a tab or control character");
    }
    if value.starts_with('\u{feff}') {
        return Some("a leading byte order mark would be stripped on reload");
    }
    let bytes = value.as_bytes();
    if bytes[0] == b' ' || bytes[bytes.len() - 1] == b' ' {
        return Some("leading or trailing spaces would be trimmed on reload");
    }
    // `-`/`?`/`:` are indicators only before whitespace (or alone); any other
    // leading indicator re-scans the value as something else entirely (an
    // alias, an anchor, a tag, a comment, a quote, a directive, ...).
    match bytes[0] {
        b'-' | b'?' | b':' if bytes.len() == 1 || bytes[1] == b' ' => {
            return Some("it begins with a YAML indicator");
        }
        b',' | b'[' | b']' | b'{' | b'}' | b'#' | b'&' | b'*' | b'!' | b'|' | b'>' | b'\''
        | b'"' | b'%' | b'@' | b'`' => {
            return Some("it begins with a YAML indicator");
        }
        _ => {}
    }
    if value == "---" || value == "..." || value.starts_with("--- ") || value.starts_with("... ") {
        return Some("it re-reads as a document marker");
    }
    for i in 0..bytes.len() {
        match bytes[i] {
            b':' if i + 1 == bytes.len() || bytes[i + 1] == b' ' => {
                return Some("it contains a ':' mapping indicator");
            }
            b'#' if i > 0 && bytes[i - 1] == b' ' => {
                return Some("it contains a ' #' comment starter");
            }
            _ => {}
        }
    }
    None
}

/// Downgrade a block scalar style (`literal`/`folded`) to double-quoted when the
/// scalar sits in an inline-only position: inside a flow collection or as a
/// mapping key, where a block scalar is invalid. This is also what renders a
/// deferred multi-line string key as `"a\nb": v`, matching the fast path.
fn flow_safe_style(style: ScalarStyle, inline: bool) -> ScalarStyle {
    if inline && matches!(style, ScalarStyle::Literal | ScalarStyle::Folded) {
        ScalarStyle::DoubleQuoted
    } else {
        style
    }
}

/// Build a scalar node from a descriptor's value, style, and tag, applying
/// PyYAML-faithful auto styling when the style is unset. Any provided tag is
/// validated with the emit-side tag rules.
///
/// An explicit style is validated against the value ([`style_lossiness`]) and
/// then honored, tag kept. For `auto` we mirror PyYAML's rule so a host's
/// representers port without hand-annotating styles:
///
/// - No tag: quote only when a plain rendering would reload as a different type
///   ([`assigned_string_style`]).
/// - A standard tag the plain value already resolves to (`!!bool` on `true`,
///   `!!float` on `1.0e17`): elide the tag, render like an untagged value. The
///   tag is redundant.
/// - `!!str` on a value that would plainly resolve to a non-string (`"true"`):
///   quote it so it stays a string, and elide the (now-implied) tag.
/// - Any other tag, including every custom tag (`!extend`, `!secret`, ...):
///   keep the tag and force quotes, matching PyYAML's default style for a tagged
///   scalar. The tag survives a plain scalar too (`!extend my_id` keeps
///   `!extend`); the quoting is the style PyYAML emits, not what preserves the
///   tag. This is why `!extend my_id` emits as `!extend 'my_id'`.
///
/// A block scalar style inside a flow collection, or on a mapping key, is
/// downgraded to a quoted style, since block scalars are invalid in those
/// positions.
pub(crate) fn scalar_node(
    value: String,
    style: Option<ScalarStyle>,
    tag: Option<String>,
    double_quotes: bool,
    schema: Schema,
    in_flow: bool,
    in_key: bool,
) -> PyResult<YamlNode> {
    let inline = in_flow || in_key;
    let tag = descriptor_tag(tag)?;
    if let Some(style) = style {
        let style = flow_safe_style(style, inline);
        // A style that cannot round-trip the value is rejected rather than
        // silently emitted lossy or unparsable: a lossy block scalar, a plain
        // scalar that re-reads as structure, a single-quoted control character.
        // An inline position has already downgraded a block style to
        // double-quoted above, so the downgrade rescues what it can.
        if let Some(reason) = style_lossiness(&value, style) {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "a {} scalar cannot represent this value without changing it on \
                 reload ({reason}); use \"double\" or the default style",
                style.name(),
            )));
        }
        return Ok(synthetic(
            YamlNodeKind::Scalar(value, style),
            NodeStyle::Block,
            tag,
        ));
    }
    let Some(tag) = tag else {
        let style = flow_safe_style(
            auto_string_style(&value, double_quotes, schema, in_flow),
            inline,
        );
        return Ok(synthetic(
            YamlNodeKind::Scalar(value, style),
            NodeStyle::Block,
            None,
        ));
    };
    let plain_kind = schema.classify(&value, ScalarStyle::Plain, None);
    let node = match standard_tag_kind(&tag) {
        // The plain value already resolves to the tag's type: the tag is
        // redundant, so drop it. A string still runs through the quoting rule
        // (a plain `[x]` would be unsafe); a bool/int/float/null token is
        // inherently plain-safe (`true`, `1.0e17`), so emit it plain.
        Some(std) if kind_matches(plain_kind, std) => {
            let style = if matches!(std, StdKind::Str) {
                flow_safe_style(
                    auto_string_style(&value, double_quotes, schema, in_flow),
                    inline,
                )
            } else {
                ScalarStyle::Plain
            };
            synthetic(YamlNodeKind::Scalar(value, style), NodeStyle::Block, None)
        }
        // A `!!str` on a value that would resolve to a non-string: quote to keep
        // it a string; the quoting implies the str tag, so drop it.
        Some(StdKind::Str) => {
            let style = forced_quote_style(&value);
            synthetic(YamlNodeKind::Scalar(value, style), NodeStyle::Block, None)
        }
        // A custom tag (or a standard one the value does not match): keep the tag
        // and force quotes to match PyYAML's default style for a tagged scalar.
        // The tag survives a plain scalar too, so this is styling for parity, not
        // a tag-preservation requirement.
        _ => {
            let style = forced_quote_style(&value);
            synthetic(
                YamlNodeKind::Scalar(value, style),
                NodeStyle::Block,
                Some(tag),
            )
        }
    };
    Ok(node)
}

/// A YAML standard scalar type, recognized in both `!!x` and full
/// `tag:yaml.org,2002:x` spellings.
#[derive(Clone, Copy)]
enum StdKind {
    Null,
    Bool,
    Int,
    Float,
    Str,
}

/// Normalize a descriptor tag and validate it with the emit-side tag rules.
/// Only descriptor tags are normalized: the shared `YAMLRocksTag`/`serializers`
/// channel keeps plain-`dumps` validation as written ([`Lower::tagged_node`]).
pub(crate) fn descriptor_tag(tag: Option<String>) -> PyResult<Option<String>> {
    let tag = tag.map(normalize_tag);
    if let Some(tag) = &tag {
        validate_tag(tag)?;
    }
    Ok(tag)
}

/// Normalize a canonical core tag (`tag:yaml.org,2002:X`) to its `!!X` shorthand,
/// so a callback ported from a PyYAML representer (which uses the canonical URI
/// tags) both passes tag validation and gets the standard-tag elision. Any other
/// tag is passed through as written.
fn normalize_tag(tag: String) -> String {
    match tag.strip_prefix("tag:yaml.org,2002:") {
        Some(suffix) => format!("!!{suffix}"),
        None => tag,
    }
}

/// Classify a tag as a standard YAML scalar type, or `None` for a custom tag.
fn standard_tag_kind(tag: &str) -> Option<StdKind> {
    match tag {
        "!!null" | "tag:yaml.org,2002:null" => Some(StdKind::Null),
        "!!bool" | "tag:yaml.org,2002:bool" => Some(StdKind::Bool),
        "!!int" | "tag:yaml.org,2002:int" => Some(StdKind::Int),
        "!!float" | "tag:yaml.org,2002:float" => Some(StdKind::Float),
        "!!str" | "tag:yaml.org,2002:str" => Some(StdKind::Str),
        _ => None,
    }
}

/// Whether a resolved plain-scalar kind is the type a standard tag names.
fn kind_matches(kind: ScalarKind, std: StdKind) -> bool {
    matches!(
        (kind, std),
        (ScalarKind::Null, StdKind::Null)
            | (ScalarKind::Bool(_), StdKind::Bool)
            | (ScalarKind::Int(_) | ScalarKind::BigInt, StdKind::Int)
            | (ScalarKind::Float(_), StdKind::Float)
            | (ScalarKind::Str, StdKind::Str)
    )
}

/// The quote style for a scalar that must be quoted (a custom-tagged value, or a
/// string that would otherwise reparse as another type). Single quotes, matching
/// PyYAML's tagged-scalar style, unless single quotes cannot hold the value (a
/// line break or a control/non-printable character), which forces double quotes,
/// where it can be escaped. An apostrophe stays single-quoted by doubling
/// (`!x 'it''s'`), exactly as PyYAML emits it.
fn forced_quote_style(value: &str) -> ScalarStyle {
    if crate::emit_util::single_capable(value) {
        ScalarStyle::SingleQuoted
    } else {
        ScalarStyle::DoubleQuoted
    }
}

/// The style for an untagged string under `auto`: a `|` literal block for
/// multi-line content it can represent (matching the fast encoder), otherwise the
/// shared quoting rule. Keeps a deferred multi-line string from double-quoting.
fn auto_string_style(
    value: &str,
    double_quotes: bool,
    schema: Schema,
    in_flow: bool,
) -> ScalarStyle {
    if crate::emit_util::use_literal_block(value) {
        ScalarStyle::Literal
    } else {
        assigned_string_style(value, double_quotes, schema, in_flow)
    }
}
