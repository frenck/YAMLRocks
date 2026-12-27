//! The one walk from the round-trip AST to Python objects.
//!
//! Every read of a composed document turns its `YamlNode` tree into Python the
//! same way: `to_dict()` and the views, `OPT_ROUND_TRIP` data reads, annotated
//! loads and include loads. [`NodeReader`] is that walk. It follows aliases
//! (one object per anchor, under the read's alias budget), applies `<<` merges
//! (by the one merge plan, `crate::merge_plan`, over the objects it built),
//! reads mapping keys, and hands custom-tagged values to the load's tag
//! handlers. What it builds for each node is up to its [`Sink`]:
//!
//! - [`Plain`]: plain `dict`, `list` and scalar objects.
//! - `Annotated` (`crate::ffi::convert::annotate`): `dict`/`list` subclasses
//!   and `str` (and, opted in, number) subclasses carrying where each node was
//!   written.
//!
//! The fast path reads its `Value` tree with a walk of its own
//! (`crate::ffi::convert::decode`), for speed.

use std::collections::HashMap;
use std::path::PathBuf;

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyFloat, PyList, PyString, PyTuple};

use crate::ffi::convert::merge::{merge_size, DictTree};
use crate::ffi::convert::{dict_key_error, fails_to_hash, resolve_tagged, TagPolicy};
use crate::key_text::Reading;
use crate::merge_plan::Merge;
use crate::resolver::timestamp::Timestamp;
use crate::resolver::{ResolvedValue, Schema};
use crate::roundtrip::anchors::{AnchorMap, DefinitionId};
use crate::roundtrip::ast::{YamlNode, YamlNodeKind};
use crate::roundtrip::value::{alias_bomb_error, is_ast_merge_key, mapping_has_merge_key};
use crate::scanner::{ScalarStyle, Span};

/// A per-read cache from anchor definition to the single Python object built
/// for the anchored node. Sharing this across a whole-document walk makes
/// every `*alias` resolve to the *same* Python object as its `&anchor`, matching
/// PyYAML (so `d['base'] is d['ref']`), instead of an independent copy. Keyed by
/// definition rather than name, because a redefined name has several, and by
/// whether it is a collection read inside a key: a `<<` merges in a value and
/// not in a key, so there one definition can be two different mappings.
pub(crate) type ObjectCache = HashMap<(DefinitionId, bool), Py<PyAny>>;

/// What a read builds for each node: its containers, and the object a scalar
/// becomes. Everything else about a read (aliases, merges, keys, tag handlers)
/// is the [`NodeReader`]'s, the same for every sink.
pub(crate) trait Sink {
    /// An empty `dict` (or `dict` subclass) for the mapping `node`.
    fn mapping<'py>(&self, py: Python<'py>, node: &YamlNode) -> PyResult<Bound<'py, PyDict>>;

    /// An empty `list` (or `list` subclass) for the sequence `node`.
    fn sequence<'py>(&self, py: Python<'py>, node: &YamlNode) -> PyResult<Bound<'py, PyList>>;

    /// The object the scalar `node`, holding `value` written in `style`,
    /// reads as under `schema`, resolving a plain timestamp when
    /// `resolve_timestamps` is set.
    fn scalar(
        &self,
        py: Python<'_>,
        node: &YamlNode,
        value: &str,
        style: ScalarStyle,
        schema: Schema,
        resolve_timestamps: bool,
    ) -> PyResult<Scalar>;
}

/// The object a [`Sink`] makes of a scalar.
pub(crate) enum Scalar {
    /// The scalar's object, which goes through the tag handlers and stands
    /// for the node's aliases like any other.
    Object(Py<PyAny>),
    /// An object that goes to no tag handler and is not recorded. The node's
    /// aliases share one object, made by the first alias read; the definition
    /// shares it only when an alias was read before it (`&a 2024-01-15: *a`
    /// reads the value first), and otherwise keeps its own. Only annotated
    /// loads that resolve timestamps give one, for a plain timestamp, which they
    /// hand back as a plain `date`/`datetime` before any handler or cache.
    Unshared(Py<PyAny>),
}

/// Plain Python objects: `dict`, `list`, and the scalar each node reads as.
pub(crate) struct Plain;

impl Sink for Plain {
    fn mapping<'py>(&self, py: Python<'py>, _node: &YamlNode) -> PyResult<Bound<'py, PyDict>> {
        Ok(PyDict::new(py))
    }

    fn sequence<'py>(&self, py: Python<'py>, _node: &YamlNode) -> PyResult<Bound<'py, PyList>> {
        Ok(PyList::empty(py))
    }

    fn scalar(
        &self,
        py: Python<'_>,
        node: &YamlNode,
        value: &str,
        style: ScalarStyle,
        schema: Schema,
        resolve_timestamps: bool,
    ) -> PyResult<Scalar> {
        scalar_to_py(
            py,
            value,
            style,
            node.resolved_tag(),
            schema,
            resolve_timestamps,
        )
        .map(Scalar::Object)
    }
}

/// One read of a document's nodes into Python, building through the sink `S`.
///
/// Every definition is converted once per read, whatever part of the document
/// the read starts at, and an `*alias` is its definition's object (a new
/// reference to it), never a copy. When the definition was not converted yet
/// (it lies outside the converted subtree, or is a key converted after its own
/// value), the alias converts it as it is written, which records it in turn.
/// So a read of a subtree gives exactly what the same subtree of `to_dict()`
/// holds, and an alias bomb is one object per definition.
///
/// Small in memory is not small as data: whatever encodes what the read
/// hands out writes every alias out in full. So each alias the read meets is
/// charged what it expands to, as the fast path's decoder charges it, and a
/// read whose aliases expand past [`MAX_NODES`](crate::limits::MAX_NODES)
/// raises the error `loads()` raises for the same document (see
/// [`AnchorMap::charge_alias`]). A definition an alias converts out of place
/// is part of what that alias paid for, so the aliases inside it are free:
/// a read of a subtree pays for what the subtree expands to, not for the
/// whole document. A collection key is charged whole before it is built (see
/// [`NodeReader::key`]), to the same count.
///
/// Two exceptions. A collection read as a mapping key becomes a `tuple`, built
/// in full, never the `list` or `dict` its aliases in value position share
/// (see [`NodeReader::key`]). And a [`Scalar::Unshared`] definition is
/// not recorded, so it shares its aliases' object only when one of them was
/// read first.
pub(crate) struct NodeReader<'r, 'a, 'py, S> {
    py: Python<'py>,
    sink: S,
    /// The schema scalars read under.
    schema: Schema,
    /// Whether a plain timestamp reads as a `date`/`datetime`.
    resolve_timestamps: bool,
    /// The anchors `*alias` nodes resolve against. They hold the read's copy
    /// budget too.
    anchors: &'r AnchorMap<'a>,
    /// The load's tag handlers, or `None` for a read of a document's own data
    /// (`to_dict()`, the views): no tag goes to a handler there.
    tags: Option<TagPolicy<'r, 'py>>,
    /// The object of each definition converted so far.
    cache: &'r mut ObjectCache,
    /// Whether this reads what a tag handler gets inside a collection key,
    /// where a `<<` stays an ordinary key (see [`NodeReader::key`]).
    in_key: bool,
    /// Whether the aliases this reads are paid for already: inside a
    /// definition an alias converts out of place, which that alias paid for,
    /// and inside a collection key, which is charged whole before it is built.
    paid: bool,
}

/// An entry of a mapping, as [`NodeReader::entries`] lists it.
pub(crate) enum Entry<'n> {
    /// The mapping writes the value itself, at this node.
    Own(&'n YamlNode),
    /// A merge key brings the value in. It is the object the mapping merged
    /// in holds, or what did not merge and is kept under `<<`.
    Merged(Py<PyAny>),
}

/// Stands for the value a mapping writes at this position of its pairs, while
/// [`NodeReader::entries`] merges. A class of its own, so it is never taken
/// for a value a merge brought in.
#[pyclass(frozen)]
struct WrittenAt(usize);

impl<'r, 'a, 'py> NodeReader<'r, 'a, 'py, Plain> {
    /// A read of a document's own data, into plain objects: no tag handlers,
    /// scalars under `schema`, plain timestamps resolved when
    /// `resolve_timestamps` is set.
    pub(crate) fn data(
        py: Python<'py>,
        schema: Schema,
        resolve_timestamps: bool,
        anchors: &'r AnchorMap<'a>,
        cache: &'r mut ObjectCache,
    ) -> Self {
        Self {
            py,
            sink: Plain,
            schema,
            resolve_timestamps,
            anchors,
            tags: None,
            cache,
            in_key: false,
            paid: false,
        }
    }

    /// The entries of the mapping `pairs` as `to_dict()` has them: each key
    /// once, in its order, with its merges applied. A value the mapping writes
    /// itself stays a node, so the caller decides how to read it.
    ///
    /// This is the merge [`merged_mapping`](Self::merged_mapping) does, with a
    /// placeholder for each of those values. A mapping merged in is read once
    /// and its values are shared, so listing the entries of every mapping in
    /// a long chain of merges takes no more than converting it.
    pub(crate) fn entries<'n>(
        &mut self,
        pairs: &'n [(YamlNode, YamlNode)],
    ) -> PyResult<Vec<(Bound<'py, PyAny>, Entry<'n>)>> {
        let py = self.py;
        let mut tree = DictTree(PyDict::new(py));
        let mut merge = Merge::new(&mut tree);
        for (position, (key, value)) in pairs.iter().enumerate() {
            if is_ast_merge_key(key, self.anchors) {
                let source = self.read(value)?.into_bound(py);
                self.charge_merge(value, &source)?;
                merge.merge(source, || Ok(self.key(key)?.into_bound(py)))?;
            } else {
                let written = Bound::new(py, WrittenAt(position))?.into_any();
                merge.write(self.key(key)?.into_bound(py), written)?;
            }
        }

        let entries = tree.0.iter().map(|(key, value)| {
            let entry = match value.cast::<WrittenAt>() {
                Ok(written) => Entry::Own(&pairs[written.get().0].1),
                Err(_) => Entry::Merged(value.unbind()),
            };
            (key, entry)
        });
        Ok(entries.collect())
    }

    /// Charge the path of `steps` steps `walk()` writes out for a value the
    /// mapping `at` merges in, to the read's copy budget.
    ///
    /// The merge charged the entry itself. The path holds the steps to the
    /// mapping once more for each, so merges deep in a document would multiply
    /// its depth by every entry they bring in. A path of usual length weighs
    /// less than the entry, and is free.
    pub(crate) fn charge_path(&self, at: &YamlNode, steps: usize) -> PyResult<()> {
        const STEPS_PER_NODE: usize = 8;
        if self.anchors.spend_on_copies(steps / STEPS_PER_NODE) {
            return Ok(());
        }

        Err(alias_bomb_error(self.py, at.span, self.anchors.files()))
    }
}

impl<'r, 'a, 'py, S: Sink> NodeReader<'r, 'a, 'py, S> {
    /// A read for a load with tag handlers `tags`, building through `sink`.
    pub(crate) fn with_tags(
        py: Python<'py>,
        sink: S,
        reading: Reading,
        tags: TagPolicy<'r, 'py>,
        anchors: &'r AnchorMap<'a>,
        cache: &'r mut ObjectCache,
    ) -> Self {
        Self {
            py,
            sink,
            schema: reading.schema,
            resolve_timestamps: reading.resolve_timestamps,
            anchors,
            tags: Some(tags),
            cache,
            in_key: false,
            paid: false,
        }
    }

    /// `node` as Python.
    pub(crate) fn read(&mut self, node: &YamlNode) -> PyResult<Py<PyAny>> {
        // Grow the native stack on demand so reading a deeply nested document
        // (bounded by the parser's `MAX_DEPTH`) cannot overflow a small thread
        // stack; the recursion re-enters here at each level. See
        // [`crate::stack`].
        crate::stack::guard(|| self.read_node(node))
    }

    fn read_node(&mut self, node: &YamlNode) -> PyResult<Py<PyAny>> {
        let py = self.py;
        let anchors = self.anchors;

        // An alias is a reference to an existing object, never a new one: its
        // definition's object, converted from the definition as written the
        // first time an alias reaches it.
        if let YamlNodeKind::Alias(_) = &node.kind {
            let (Some(definition), Some(target)) =
                (anchors.definition_id(node), anchors.definition(node))
            else {
                return Ok(py.None());
            };

            // Every use of an alias is charged, shared object or not: what the
            // read hands out repeats the definition once more for each.
            if !self.paid && !anchors.charge_alias(node) {
                return Err(alias_bomb_error(py, node.span, anchors.files()));
            }

            let slot = (definition, self.in_key && is_collection(target));
            if let Some(obj) = self.cache.get(&slot) {
                return Ok(obj.clone_ref(py));
            }

            let outer = std::mem::replace(&mut self.paid, true);
            let obj = anchors.converting(definition, || self.read(target));
            self.paid = outer;
            let obj =
                obj.unwrap_or_else(|| Err(alias_bomb_error(py, node.span, anchors.files())))?;
            // Not every definition records itself (see `Scalar::Unshared`),
            // so record it here as well, or every alias of it would make an
            // object of its own.
            self.cache.insert(slot, obj.clone_ref(py));
            return Ok(obj);
        }

        // A definition an alias already converted (a key anchored after the value
        // that refers to it) is that same object, not a second one.
        let slot = anchors
            .definition_of(node)
            .map(|definition| (definition, self.in_key && is_collection(node)));
        if let Some(obj) = slot.and_then(|slot| self.cache.get(&slot)) {
            // Its aliases were paid for by the alias that converted it, not
            // by this place. Read here it would charge each of them, as the
            // decoder does for a definition where it is written, so charge
            // them now: the data holds the definition once more.
            if !self.paid && !anchors.charge_expansion(aliased_size(node, anchors)) {
                return Err(alias_bomb_error(py, node.span, anchors.files()));
            }

            return Ok(obj.clone_ref(py));
        }

        let obj = match &node.kind {
            // An empty node can still carry a tag (`k: !!str` is "", `!!int` a
            // typed error, and so on), so resolve the tag against empty content
            // the way the fast decoder does. An untagged null, or a tag that
            // resolves to null, stays `None`.
            YamlNodeKind::Null => match node.resolved_tag() {
                Some(tag) => {
                    resolved_to_py(py, self.schema.resolve("", ScalarStyle::Plain, Some(tag)))?
                }
                None => py.None(),
            },
            YamlNodeKind::Scalar(value, style) => match self.sink.scalar(
                py,
                node,
                value,
                *style,
                self.schema,
                self.resolve_timestamps,
            )? {
                Scalar::Object(obj) => obj,
                Scalar::Unshared(obj) => return Ok(obj),
            },
            YamlNodeKind::Sequence(items) => {
                let list = self.sink.sequence(py, node)?;
                for item in items {
                    list.append(self.read(item)?)?;
                }
                list.into_any().unbind()
            }
            YamlNodeKind::Mapping(pairs) => self.mapping(node, pairs)?,
            // Handled above.
            YamlNodeKind::Alias(_) => unreachable!("alias handled before this match"),
        };

        let obj = match self.tags {
            Some(tags) => apply_tag_policy(py, node, obj, tags, self.anchors.files())?,
            None => obj,
        };
        // Record this anchor's object so a later alias yields the same instance.
        if let Some(slot) = slot {
            self.cache.insert(slot, obj.clone_ref(py));
        }
        Ok(obj)
    }

    /// The mapping `node`, holding `pairs`, with its `<<` merges applied the
    /// way the fast path applies them, so every read gives the data `loads()`
    /// gives. Merged-in entries keep the objects (and so the annotations) of
    /// the mapping they come from.
    fn mapping(&mut self, node: &YamlNode, pairs: &[(YamlNode, YamlNode)]) -> PyResult<Py<PyAny>> {
        let py = self.py;
        let anchors = self.anchors;
        let dict = self.sink.mapping(py, node)?;

        if self.in_key || !mapping_has_merge_key(pairs, anchors) {
            // A read of a document's own data converts a key before its
            // value, the order `to_dict()` has always read a mapping without
            // `<<` in. It decides which of a failing key and value raises.
            if self.tags.is_none() {
                for (key, value) in pairs {
                    dict.set_item(self.key(key)?, self.read(value)?)?;
                }
            } else {
                for (key, value) in pairs {
                    let value = self.read(value)?;
                    let py_key = self.key(key)?.into_bound(py);
                    dict.set_item(&py_key, value)
                        .map_err(|error| self.key_error(error, key, &py_key))?;
                }
            }
            return Ok(dict.into_any().unbind());
        }

        self.merged_mapping(dict, pairs)
    }

    /// The mapping `pairs`, which has a `<<` key, read into `dict` with its
    /// merges applied.
    ///
    /// A value is read before its key and before it merges, so a source
    /// merges as what its tag handler made of it. A `<<` key is read only
    /// when leftovers need it.
    ///
    /// A call of its own: in line, the merge costs the read of every mapping
    /// that has none.
    #[inline(never)]
    fn merged_mapping(
        &mut self,
        dict: Bound<'py, PyDict>,
        pairs: &[(YamlNode, YamlNode)],
    ) -> PyResult<Py<PyAny>> {
        let py = self.py;
        let anchors = self.anchors;
        let mut tree = DictTree(dict);
        let mut merge = Merge::new(&mut tree);
        for (key, value) in pairs {
            let py_value = self.read(value)?.into_bound(py);
            if is_ast_merge_key(key, anchors) {
                self.charge_merge(value, &py_value)?;
                merge
                    .merge(py_value, || Ok(self.key(key)?.into_bound(py)))
                    .map_err(|error| {
                        dict_key_error(py, error, || Ok(Some(key.span)), anchors.files())
                    })?;
            } else {
                let py_key = self.key(key)?.into_bound(py);
                merge
                    .write(py_key.clone(), py_value)
                    .map_err(|error| self.key_error(error, key, &py_key))?;
            }
        }
        Ok(tree.0.into_any().unbind())
    }

    /// The error to raise for `original`, raised putting `key`, read as
    /// `object`, into a `dict` (see [`dict_key_error`]). It names the tag at
    /// fault, or the key itself when no part of it is.
    fn key_error(&self, original: PyErr, key: &YamlNode, object: &Bound<'py, PyAny>) -> PyErr {
        let start = || {
            let tag = self.tag_at_fault(key, object, false)?;
            Ok(Some(tag.unwrap_or(key.span)))
        };
        dict_key_error(self.py, original, start, self.anchors.files())
    }

    /// Where the tag starts that keeps `key`, read as `object`, out of a
    /// `dict`, as the fast path finds it.
    fn tag_at_fault(
        &self,
        key: &YamlNode,
        object: &Bound<'py, PyAny>,
        is_part: bool,
    ) -> PyResult<Option<Span>> {
        if has_handled_tag(key, self.tags)? {
            let is_at_fault = !is_part || fails_to_hash(object)?;
            return Ok(key.tagged_start().filter(|_| is_at_fault));
        }

        crate::stack::guard(|| {
            match &key.kind {
                YamlNodeKind::Alias(_) => {
                    if let Some(target) = self.anchors.definition(key) {
                        return self.tag_at_fault(target, object, is_part);
                    }
                }
                YamlNodeKind::Sequence(items) => {
                    for (item, part) in items.iter().zip(object.cast::<PyTuple>()?) {
                        if let Some(start) = self.tag_at_fault(item, &part, true)? {
                            return Ok(Some(start));
                        }
                    }
                }
                YamlNodeKind::Mapping(pairs) => {
                    for ((key, value), entry) in pairs.iter().zip(object.cast::<PyTuple>()?) {
                        for (index, node) in [key, value].into_iter().enumerate() {
                            let part = entry.get_item(index)?;
                            if let Some(start) = self.tag_at_fault(node, &part, true)? {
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

    /// Charge merging the `<<` value `at`, read as `value`, to the read's copy
    /// budget, or raise the alias bomb error once it is used up.
    ///
    /// A converted alias is the object of its definition, not a copy of it,
    /// so a `<<` value repeating something through aliases is small in
    /// memory. Merging it is not: each mapping it merges adds its entries to
    /// the mapping merging it, and what of a merge list does not merge is
    /// copied out, item by item, once per repeat. Where the fast path charges
    /// the copies an alias makes, a merge charges what it copies of what
    /// aliases bring in, to the same bound (see
    /// [`AnchorMap::spend_on_copies`]) and before it copies anything. So a
    /// value that repeats the same list again and again through aliases
    /// raises the alias bomb error at once instead of filling memory. What a
    /// document writes out is never charged. What a tag handler returned is,
    /// aliased or not: each short `<<: !t x` can bring in any number of
    /// entries.
    fn charge_merge(&self, at: &YamlNode, value: &Bound<'py, PyAny>) -> PyResult<()> {
        let copied = aliased_merge_size(at, value, self.tags, &mut HashMap::new())?;
        if self.anchors.spend_on_copies(copied) {
            return Ok(());
        }

        Err(alias_bomb_error(self.py, at.span, self.anchors.files()))
    }

    /// Convert a mapping-key node to a Python object that can actually index a
    /// `dict`. A scalar key reads as the scalar does as a value: a tag handler
    /// runs on it, and an annotated key carries where it was written (still
    /// hashable, and equal to the plain key, as the annotated scalars subclass
    /// `str`, `int` and `float`).
    ///
    /// A collection key (a sequence or mapping, which YAML permits) is
    /// unhashable as a Python `list`/`dict`, so it is rendered as its hashable
    /// counterpart: a sequence becomes a `tuple`, and a mapping a `tuple` of
    /// `(key, value)` tuples (order-preserving and round-trip-stable),
    /// recursively. This mirrors the fast path's `value_to_hashable_key`, so
    /// both paths produce the same key. What a tag handler resolves in there,
    /// the key itself included, is whatever the handler makes of it. A `<<`
    /// inside a collection key does not merge, also not in what a handler gets.
    ///
    /// A tuple is built in full: unlike a value, a key cannot share what aliases
    /// repeat in it, as Python hashes a tuple by going through all of it. So a
    /// collection key with aliases in it is charged to the read's copy budget
    /// first, as the fast path charges the copy it makes, and a key that aliases
    /// repeat past it raises the alias bomb error. Aliases can also nest a key
    /// deeper than anything the parser reads, and Python hashes a tuple by
    /// recursing into it, so a key nested past [`crate::limits::MAX_DEPTH`]
    /// raises the error `loads()` raises for nesting that deep. That goes for
    /// what a tag handler gets too, as it can return a tuple at every level.
    pub(crate) fn key(&mut self, node: &YamlNode) -> PyResult<Py<PyAny>> {
        // A scalar key copies nothing.
        if !key_is_collection(node, self.anchors) {
            return self.read(node);
        }

        // A key inside a key was paid for and measured with the outermost one.
        if self.in_key {
            return self.key_part(node, &mut ObjectCache::new());
        }

        let copied = aliased_size(node, self.anchors);
        if !self.anchors.spend_on_copies(copied) {
            return Err(alias_bomb_error(self.py, node.span, self.anchors.files()));
        }

        // What the key's aliases expand to counts toward the read's alias
        // budget as well, as the decoder counts an alias in a key like any
        // other, and the alias that goes past it is the one the error names.
        // Unless the key lies in a definition an alias paid for.
        if !self.paid {
            if let Some(alias) = first_key_alias_past_budget(node, self.anchors) {
                return Err(alias_bomb_error(self.py, alias, self.anchors.files()));
            }
        }

        if self.anchors.expanded_height(node) > crate::limits::MAX_DEPTH {
            return Err(crate::ffi::errors::parse_error(
                self.py,
                &crate::parser::nesting_too_deep(node.span),
                self.anchors.files(),
            ));
        }

        // The whole key is paid for now, so nothing in it is charged again:
        // not an alias a tag handler's part reads either.
        let outer = std::mem::replace(&mut self.paid, true);
        let key = self.key_part(node, &mut ObjectCache::new());
        self.paid = outer;
        key
    }

    /// [`key`](Self::key) for `node`, a part of a collection key that is paid
    /// for and measured.
    ///
    /// `plain` shares the objects of the key's plain scalars within the key. A
    /// load with tag handlers keeps them out of its own cache: a plain object
    /// must not stand in for a definition that is annotated elsewhere.
    fn key_part(&mut self, node: &YamlNode, plain: &mut ObjectCache) -> PyResult<Py<PyAny>> {
        let py = self.py;

        if has_handled_tag(node, self.tags)? {
            let outer = std::mem::replace(&mut self.in_key, true);
            let handled = self.read(node);
            self.in_key = outer;
            return handled;
        }

        match &node.kind {
            // A `*alias` key resolves to its definition, then becomes hashable
            // like any other key. The key was measured before this started, so a
            // cycle cannot get here: it measures past every budget.
            YamlNodeKind::Alias(_) => match self.anchors.definition(node) {
                Some(target) => self.key_part(target, plain),
                None => Ok(py.None()),
            },
            // Grow the native stack on demand: a collection key nests as deep as
            // the input does. See [`crate::stack`].
            YamlNodeKind::Sequence(items) => crate::stack::guard(|| {
                let elements = items
                    .iter()
                    .map(|item| self.key_part(item, plain))
                    .collect::<PyResult<Vec<_>>>()?;
                Ok(PyTuple::new(py, elements)?.into_any().unbind())
            }),
            YamlNodeKind::Mapping(pairs) => crate::stack::guard(|| {
                let entries = pairs
                    .iter()
                    .map(|(key, value)| {
                        let entry_key = self.key_part(key, plain)?;
                        let entry_value = self.key_part(value, plain)?;
                        Ok(PyTuple::new(py, [entry_key, entry_value])?
                            .into_any()
                            .unbind())
                    })
                    .collect::<PyResult<Vec<_>>>()?;
                Ok(PyTuple::new(py, entries)?.into_any().unbind())
            }),
            // A scalar (or null) is hashable already, and plain inside a tuple
            // on every load.
            _ if self.tags.is_none() => self.read(node),
            _ => NodeReader::data(
                py,
                self.schema,
                self.resolve_timestamps,
                self.anchors,
                plain,
            )
            .read(node),
        }
    }
}

/// Resolve a node to a plain Python value (scalars, and `to_dict`/`unwrap`),
/// using `schema` for scalar typing (so under 1.1 `yes`/`no` are booleans and
/// `0777` an octal int). `anchors` resolves `*alias` nodes.
pub fn node_to_python_with(
    py: Python<'_>,
    node: &YamlNode,
    schema: Schema,
    resolve_timestamps: bool,
    anchors: &AnchorMap<'_>,
) -> PyResult<Py<PyAny>> {
    let mut cache = ObjectCache::new();
    node_to_python_cached(
        py,
        node,
        schema,
        resolve_timestamps,
        anchors,
        &mut cache,
        false,
    )
}

/// [`node_to_python_with`], sharing the objects of definitions with the
/// other reads that use `cache`.
///
/// `paid` says an alias the caller charged already brought `node` in, so the
/// aliases in it are not charged again (see [`AnchorMap::charge_alias`]).
pub(crate) fn node_to_python_cached(
    py: Python<'_>,
    node: &YamlNode,
    schema: Schema,
    resolve_timestamps: bool,
    anchors: &AnchorMap<'_>,
    cache: &mut ObjectCache,
    paid: bool,
) -> PyResult<Py<PyAny>> {
    let mut reader = NodeReader::data(py, schema, resolve_timestamps, anchors, cache);
    reader.paid = paid;
    reader.read(node)
}

/// The mapping key `node` as `to_dict()` keys a `dict` with it (see
/// [`NodeReader::key`]), sharing the objects of definitions with the
/// other reads that use `cache`.
///
/// This is how a lookup compares a key, not data a read hands out. The tuple
/// it builds is paid for as a copy, but it is not charged to the alias
/// budget: finding a view must not use up what reading the view may expand
/// to.
pub(crate) fn node_to_python_key(
    py: Python<'_>,
    node: &YamlNode,
    schema: Schema,
    resolve_timestamps: bool,
    anchors: &AnchorMap<'_>,
    cache: &mut ObjectCache,
) -> PyResult<Py<PyAny>> {
    let mut reader = NodeReader::data(py, schema, resolve_timestamps, anchors, cache);
    reader.paid = true;
    reader.key(node)
}

/// The mapping key `node` as `keys()` and `items()` hand it out: the key of
/// [`node_to_python_key`], charged to the alias budget as `to_dict()` charges
/// it, since this one is data the caller gets.
pub(crate) fn node_to_python_entry_key(
    py: Python<'_>,
    node: &YamlNode,
    schema: Schema,
    resolve_timestamps: bool,
    anchors: &AnchorMap<'_>,
    cache: &mut ObjectCache,
) -> PyResult<Py<PyAny>> {
    NodeReader::data(py, schema, resolve_timestamps, anchors, cache).key(node)
}

/// Hand a custom-tagged node's object to the load's tag handlers (see
/// [`TagPolicy`]). Any other node keeps its object. `files` are the paths of
/// the files the load read, by `file_id`, to name the one `node` is in.
fn apply_tag_policy(
    py: Python<'_>,
    node: &YamlNode,
    obj: Py<PyAny>,
    tags: TagPolicy<'_, '_>,
    files: &[PathBuf],
) -> PyResult<Py<PyAny>> {
    let Some(tag) = node
        .resolved_tag()
        .filter(|tag| crate::decode::is_custom_tag(tag))
    else {
        return Ok(obj);
    };

    resolve_tagged(py, tag, obj, tags, node.tagged_start(), files)
}

/// Whether `node` carries a custom tag the load's `tags` handle. No tag is
/// handled on a read of a document's own data, which has none.
fn has_handled_tag(node: &YamlNode, tags: Option<TagPolicy<'_, '_>>) -> PyResult<bool> {
    match (tags, node.resolved_tag()) {
        (Some(tags), Some(tag)) if crate::decode::is_custom_tag(tag) => tags.handles(tag),
        _ => Ok(false),
    }
}

/// Whether a mapping-key node is (or, for an alias, resolves to) a collection.
/// Such a key is unhashable as a plain Python container and must be read as
/// a [`key`](NodeReader::key), as a tuple.
pub(crate) fn key_is_collection(node: &YamlNode, anchors: &AnchorMap<'_>) -> bool {
    match &node.kind {
        YamlNodeKind::Alias(_) => anchors.definition(node).is_some_and(is_collection),
        _ => is_collection(node),
    }
}

/// Whether `node` itself is a sequence or mapping.
fn is_collection(node: &YamlNode) -> bool {
    matches!(
        node.kind,
        YamlNodeKind::Sequence(_) | YamlNodeKind::Mapping(_)
    )
}

/// The nodes the aliases in `node` bring in, as written out: what reading
/// `node` where it is written charges. What is written is no larger than the
/// input, so only the aliases are charged.
pub(crate) fn aliased_size(node: &YamlNode, anchors: &AnchorMap<'_>) -> usize {
    // A collection key nests as deep as the input does.
    crate::stack::guard(|| match &node.kind {
        YamlNodeKind::Alias(_) => anchors.expanded_size(node),
        YamlNodeKind::Sequence(items) => items.iter().fold(0usize, |size, item| {
            size.saturating_add(aliased_size(item, anchors))
        }),
        YamlNodeKind::Mapping(pairs) => pairs.iter().fold(0usize, |size, (key, value)| {
            size.saturating_add(aliased_size(key, anchors))
                .saturating_add(aliased_size(value, anchors))
        }),
        YamlNodeKind::Scalar(..) | YamlNodeKind::Null => 0,
    })
}

/// Charge each alias in the key `node` what it expands to, in the order they
/// are written (see [`AnchorMap::charge_alias`]). Where the first alias past
/// the budget is, or `None` when the key fits.
fn first_key_alias_past_budget(node: &YamlNode, anchors: &AnchorMap<'_>) -> Option<Span> {
    // A collection key nests as deep as the input does.
    crate::stack::guard(|| match &node.kind {
        YamlNodeKind::Alias(_) => (!anchors.charge_alias(node)).then_some(node.span),
        YamlNodeKind::Sequence(items) => items
            .iter()
            .find_map(|item| first_key_alias_past_budget(item, anchors)),
        YamlNodeKind::Mapping(pairs) => pairs.iter().find_map(|(key, value)| {
            first_key_alias_past_budget(key, anchors)
                .or_else(|| first_key_alias_past_budget(value, anchors))
        }),
        YamlNodeKind::Scalar(..) | YamlNodeKind::Null => None,
    })
}

/// The entries merging `value`, converted from the `<<` value `node`, reads
/// of what aliases bring in: the [`merge_size`] of every alias in a merge
/// list as written, or of the whole value when it is one.
///
/// What is written out is not counted. It is no larger than the input, and a
/// mapping, even one built by merges of its own, is converted once and so
/// merged once per place the input names it. Only an alias repeats a value
/// without writing it again. A value a tag handler returned is counted whole:
/// the handler can bring in any number of entries, whatever is written under
/// the tag.
fn aliased_merge_size(
    node: &YamlNode,
    value: &Bound<'_, PyAny>,
    tags: Option<TagPolicy<'_, '_>>,
    sizes: &mut HashMap<*mut pyo3::ffi::PyObject, usize>,
) -> PyResult<usize> {
    if has_handled_tag(node, tags)? {
        return Ok(counted_merge_size(value, sizes));
    }

    let size = match &node.kind {
        YamlNodeKind::Alias(_) => counted_merge_size(value, sizes),
        YamlNodeKind::Sequence(items) => match value.cast::<PyList>() {
            Ok(list) if list.len() == items.len() => {
                // Merge lists nest as deep as the input does.
                crate::stack::guard(|| {
                    items
                        .iter()
                        .zip(list.iter())
                        .try_fold(0usize, |size, (item, value)| {
                            let item_size = aliased_merge_size(item, &value, tags, sizes)?;
                            PyResult::Ok(size.saturating_add(item_size))
                        })
                })?
            }
            _ => counted_merge_size(value, sizes),
        },
        YamlNodeKind::Mapping(_) if value.is_instance_of::<PyDict>() => 0,
        _ if value.is_instance_of::<PyDict>() || value.is_instance_of::<PyList>() => {
            counted_merge_size(value, sizes)
        }
        _ => 0,
    };
    Ok(size)
}

/// The [`merge_size`] of `value`, counting a list once however often it comes
/// up. A merge list can hold one wide list many times over, through aliases or
/// through a tag handler that returns the same one for each item, and would
/// otherwise go through all of it each time before the budget is checked.
fn counted_merge_size(
    value: &Bound<'_, PyAny>,
    sizes: &mut HashMap<*mut pyo3::ffi::PyObject, usize>,
) -> usize {
    let Ok(list) = value.cast::<PyList>() else {
        return merge_size(value, sizes);
    };
    if let Some(&counted) = sizes.get(&list.as_ptr()) {
        return counted;
    }

    let counted = merge_size(value, sizes);
    sizes.insert(list.as_ptr(), counted);
    counted
}

/// Resolve a scalar node to a Python object, honoring timestamp resolution. When
/// `resolve_timestamps` is set (`OPT_TIMESTAMPS`, or `OPT_PYYAML_COMPAT` which
/// implies it), a plain, untagged scalar matching a timestamp shape becomes a
/// `date`/`datetime`, as on the fast path; every other case falls through to the
/// normal scalar resolution.
fn scalar_to_py(
    py: Python<'_>,
    value: &str,
    style: ScalarStyle,
    tag: Option<&str>,
    schema: Schema,
    resolve_timestamps: bool,
) -> PyResult<Py<PyAny>> {
    if let Some(ts) = plain_timestamp(value, style, tag, resolve_timestamps) {
        if let Ok(obj) = crate::ffi::convert::timestamp_to_py(py, &ts) {
            return Ok(obj);
        }
    }
    resolved_to_py(py, schema.resolve(value, style, tag))
}

/// The timestamp a scalar reads as: only a plain, untagged one, and only when
/// `resolve_timestamps` is set. A quoted or tagged scalar keeps its string
/// form, as on the fast path. Shared with the duplicate-key check and its
/// message, so a key compares and reads the way the value conversion gives it
/// to Python.
pub(crate) fn plain_timestamp(
    value: &str,
    style: ScalarStyle,
    tag: Option<&str>,
    resolve_timestamps: bool,
) -> Option<Timestamp> {
    if !resolve_timestamps || style != ScalarStyle::Plain || tag.is_some() {
        return None;
    }

    crate::resolver::timestamp::parse(value)
}

/// Convert a resolved scalar value into its Python object. Only a big integer
/// can fail: Python refuses decimal text past `sys.get_int_max_str_digits()`.
pub(crate) fn resolved_to_py(py: Python<'_>, resolved: ResolvedValue) -> PyResult<Py<PyAny>> {
    Ok(match resolved {
        ResolvedValue::Null => py.None(),
        ResolvedValue::Bool(b) => b.into_pyobject(py).unwrap().to_owned().into_any().unbind(),
        ResolvedValue::Int(i) => i.into_pyobject(py).unwrap().into_any().unbind(),
        ResolvedValue::BigInt(s) => crate::ffi::py_int_from_literal(py, &s)?,
        ResolvedValue::Float(f) => PyFloat::new(py, f).into_any().unbind(),
        ResolvedValue::String(s) => PyString::new(py, &s).into_any().unbind(),
    })
}
