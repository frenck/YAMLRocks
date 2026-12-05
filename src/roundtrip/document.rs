//! Python-facing wrappers for the round-trip AST.
//!
//! [`YAMLRocksDocument`] is the root object returned by `loads(..., OPT_ROUND_TRIP)`. It
//! exposes mapping/sequence access that reads through to the live AST so that
//! edits, including deep edits like `doc["a"][0]["b"] = 1`, are retained and
//! reflected when the document is re-emitted or written back to include files.
//!
//! Deep access returns a [`YAMLRocksDocumentView`]: a lightweight proxy holding a handle
//! to the root [`YAMLRocksDocument`] plus the path to a nested node. Every read or write
//! re-navigates from the root, so views never hold stale references.

use std::collections::HashMap;
use std::path::PathBuf;

use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};

use super::anchors::{
    alias_bindings, alias_bindings_and_use_of, alias_paths_of, alias_resolves, alias_target_path,
    build_anchor_map, collect_anchor_paths, collect_edited_nodes, detached_clone, entry_file,
    find_anchor_path, first_rebound_alias, path_precedes, AnchorIndex, AnchorMap, Binding,
    ReboundAlias,
};
use super::ast::{
    Comments, DocumentLayout, EmptyDocument, EmptyDocuments, HeadComment, IncludeSource, Included,
    NodeStyle, YamlNode, YamlNodeKind,
};
use super::emit;
use super::emit::{emit_rootless_stream, emit_roundtrip_all_with, emit_roundtrip_with};
use super::key::{
    has_literal_merge_string, lookup, lookup_str, reads_as_str, str_addresses_merge, KeyId, KeyStep,
};
use super::value::{
    assigned_scalar, node_to_python_key, node_to_python_with, python_to_node, ObjectCache,
    ScalarTarget,
};
use crate::encode::NullStyle;
use crate::key_text::Reading;
use crate::resolver::bigint::{self, Identity};
use crate::resolver::{ResolvedValue, Schema};
use crate::version::declared_version;

/// A single step along a path into the AST: a mapping value (by key), a sequence
/// element (by index), or a mapping *key node* itself.
///
/// A mapping entry is found by its key's identity, the value the key reads as
/// (see [`KeyStep`]), never by how the key is spelled: `"1"` and `1` are two
/// keys, as they are to `to_dict()`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PathSeg {
    /// The value of the mapping entry this step finds.
    Key(KeyStep),
    /// The element at this index of a sequence.
    Index(usize),
    /// The key node of the mapping entry this step finds. Only the
    /// anchor/alias traversal produces this (an anchor may sit on a key,
    /// `&a foo: bar`); indexed access from Python never does, so a key node is
    /// reachable for discovery but not addressed by `doc["foo"]`.
    KeyNode(KeyStep),
    /// The document at `index` of an object holding `documents` documents with
    /// content. Only ever the first step of a path, and only into an object
    /// holding several documents: a single-document object *is* its document,
    /// so its paths start inside it (see [`document_index`]).
    ///
    /// The count pins the path to the stream it was taken from. Deleting a
    /// document changes the count, so a handle taken before that resolves to
    /// nothing, instead of to whichever document moved into its position.
    Document { index: usize, documents: usize },
}

/// `key` as a position in a sequence: `Some` index, or `None` for a string,
/// which is a key but names no position. A key that is neither is no key at
/// all (missing, for `get()`), and one whose own `__index__` raised is a
/// failed lookup.
fn index_from_key(key: &Bound<'_, PyAny>) -> Result<Option<usize>, LookupFailure> {
    if let Some(index) = index_of(key)? {
        // A negative or oversized index is no position, as for any key that
        // is neither an index nor a string.
        if let Ok(index) = index.extract::<usize>() {
            return Ok(Some(index));
        }
    } else if key.is_instance_of::<PyString>() {
        return Ok(None);
    }
    Err(LookupFailure::Missing(not_a_key()))
}

/// The error for a key that addresses nothing: neither a string nor an index.
fn not_a_key() -> PyErr {
    pyo3::exceptions::PyTypeError::new_err("mapping keys must be str or int")
}

/// `key` as a Python `int`, through its `__index__`, or `None` when it has no
/// `__index__` at all. An exception that `__index__` raises is raised: hiding
/// it as "not an index" would report the callback's failure as a missing key.
fn index_of<'py>(key: &Bound<'py, PyAny>) -> PyResult<Option<Bound<'py, PyInt>>> {
    if let Ok(index) = key.cast_exact::<PyInt>() {
        return Ok(Some(index.clone()));
    }
    let py = key.py();
    if !key.get_type().hasattr(pyo3::intern!(py, "__index__"))? {
        return Ok(None);
    }
    let index = py
        .import(pyo3::intern!(py, "operator"))?
        .call_method1(pyo3::intern!(py, "index"), (key,))?;
    Ok(Some(index.cast_into::<PyInt>()?))
}

/// A structure-preserving YAML document returned by `loads(..., OPT_ROUND_TRIP)`.
///
/// Holds the rich AST (comments, styles, anchors, include boundaries) and, when
/// loaded with includes, the `file_id` → source-path map used for write-back.
#[pyclass(name = "YAMLRocksDocument")]
#[derive(Debug, Clone)]
pub struct YAMLRocksDocument {
    pub nodes: Vec<YamlNode>,
    pub source: Option<String>,
    /// Source files indexed by `file_id`; empty when includes are not used.
    pub file_map: Vec<PathBuf>,
    /// Original source text of each included file, indexed by `file_id`
    /// (parallel to `file_map`). Lets an unmodified included file re-emit
    /// byte-for-byte on write-back; empty when includes are not used.
    pub file_sources: Vec<Option<String>>,
    /// The path this document was loaded from, enabling `save()` with no
    /// argument to write back to the same file.
    pub origin_path: Option<String>,
    /// How a synthetic (edited-in) null is rendered on re-emission. Captured from
    /// the load-time option flags; loaded nulls are unaffected.
    pub null_style: NullStyle,
    /// Whether a freshly assigned string that needs quoting uses double quotes
    /// (the default) or single. Captured from the load-time option flags; loaded
    /// strings keep their original quoting.
    pub double_quotes: bool,
    /// Whether this document was loaded with `OPT_UPGRADE_1_1`. When set,
    /// re-emission stamps a `%YAML 1.2` directive so the written-back file
    /// declares its version and is read back as 1.2 (not re-upgraded).
    pub upgraded: bool,
    /// The schema the document was loaded under. A freshly assigned scalar is
    /// quoted by this schema's rules so an edit stays the type it reads as (e.g.
    /// a string `y` keeps quotes under strict 1.1); loaded scalars keep their
    /// original text. Defaults to 1.2. This is the first document's schema;
    /// with [`Self::options_schema`] set, each document reads under its own
    /// (see [`Self::root_schema`]).
    pub schema: Schema,
    /// The schema the load's options select, which a document without a
    /// `%YAML` directive of its own reads under. `None` for a document not
    /// loaded from text, which reads everything under [`Self::schema`].
    options_schema: Option<Schema>,
    /// Whether reads (`to_dict`, indexing, `walk`, `keys`) resolve a plain
    /// timestamp scalar to a `date`/`datetime` (`OPT_TIMESTAMPS`, or
    /// `OPT_PYYAML_COMPAT` which implies it). Off by default.
    pub resolve_timestamps: bool,
    /// Advances with every write borrow of the tree (see [`write_document`]).
    /// An operation that must run Python code between finding its target and
    /// writing it records this first and checks it again under the write
    /// borrow, so it never writes into a tree that changed in between.
    revision: u64,
    /// Whether an include directive itself was edited, like an anchor set on
    /// the value it resolved to. Such an edit sits outside the content the
    /// modified flags track, so [`root_bytes`](Self::root_bytes) asks this
    /// instead of looking at every directive on each call. An upgrade that
    /// stamps `%YAML 1.2` on a later document sets it too (see
    /// [`with_upgraded`](Self::with_upgraded)).
    directive_edited: bool,
    /// The empty documents of a stream without a single root, which has no
    /// root to carry them (see [`ComposedStream`]). Always empty when there
    /// are roots.
    ///
    /// [`ComposedStream`]: super::composer::ComposedStream
    rootless_empty_documents: Vec<EmptyDocument>,
    /// Whether a stream without a root started with a byte order mark. A root
    /// records that itself ([`YamlNode::leading_bom`]).
    rootless_leading_bom: bool,
}

/// Borrow a round-trip document for reading.
///
/// Every borrow this module takes by hand goes through this or
/// [`write_document`], which turn a document that is already borrowed into an
/// ordinary `RuntimeError` instead of a panic. That happens when Python code that
/// runs during an operation (a key's `__eq__`, a value's `__float__`, a
/// callback) touches the same document, or when two threads use one document at
/// once on a free-threaded build. A `&self` method borrows through PyO3 itself,
/// which raises a `RuntimeError` the same way.
pub(crate) fn read_document<'py>(
    doc: &Bound<'py, YAMLRocksDocument>,
) -> PyResult<PyRef<'py, YAMLRocksDocument>> {
    doc.try_borrow().map_err(|_| document_in_use())
}

/// Borrow a round-trip document for writing. Each write borrow advances the
/// document's revision, so an operation that prepared its write earlier can
/// tell that something may have changed since (see [`write_unchanged`]).
pub(crate) fn write_document<'py>(
    doc: &Bound<'py, YAMLRocksDocument>,
) -> PyResult<PyRefMut<'py, YAMLRocksDocument>> {
    let mut doc = doc.try_borrow_mut().map_err(|_| document_in_use())?;
    doc.revision = doc.revision.wrapping_add(1);
    Ok(doc)
}

/// Borrow a round-trip document for writing a change that was prepared while
/// the document stood at `revision`. Raises, and writes nothing, when any write
/// borrow was taken in between: the target found earlier may no longer be
/// there, or something else may have moved into its place.
fn write_unchanged<'py>(
    doc: &Bound<'py, YAMLRocksDocument>,
    revision: u64,
) -> PyResult<PyRefMut<'py, YAMLRocksDocument>> {
    let mut doc = doc.try_borrow_mut().map_err(|_| document_in_use())?;
    if doc.revision != revision {
        return Err(document_changed());
    }
    doc.revision = doc.revision.wrapping_add(1);
    Ok(doc)
}

/// Borrow a round-trip document for reading the target a lookup found while the
/// document stood at `revision`, raising when it was written to in between.
fn read_unchanged<'py>(
    doc: &Bound<'py, YAMLRocksDocument>,
    revision: u64,
) -> PyResult<PyRef<'py, YAMLRocksDocument>> {
    let doc = read_document(doc)?;
    if doc.revision != revision {
        return Err(document_changed());
    }
    Ok(doc)
}

/// The error for a document that is already borrowed in a way that conflicts
/// with the one requested.
fn document_in_use() -> PyErr {
    pyo3::exceptions::PyRuntimeError::new_err(
        "the round-trip document is in use by another call or thread",
    )
}

/// The error for an operation whose own Python code (a key's `__eq__` or
/// `__index__`, a value's conversion), or another thread, changed the document
/// while the operation was preparing.
fn document_changed() -> PyErr {
    pyo3::exceptions::PyRuntimeError::new_err(
        "the round-trip document changed while the key or value was being \
         converted; nothing was changed",
    )
}

#[pymethods]
impl YAMLRocksDocument {
    fn __repr__(&self) -> String {
        format!("YAMLRocksDocument(documents={})", self.nodes.len())
    }

    fn __len__(&self, py: Python<'_>) -> PyResult<usize> {
        if self.nodes.len() == 1 {
            let anchors = build_anchor_map(&self.nodes);
            container_len(
                py,
                &self.nodes[0],
                self.root_schema(&self.nodes[0]),
                &anchors,
                self.resolve_timestamps,
            )
        } else {
            Ok(self.nodes.len())
        }
    }

    fn __getitem__(slf: &Bound<'_, Self>, key: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        Ok(lookup_item(slf, key)?)
    }

    fn __setitem__(
        slf: &Bound<'_, Self>,
        key: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let py = slf.py();
        let (documents, revision) = {
            let this = read_document(slf)?;
            (this.nodes.len(), this.revision)
        };
        if documents == 1 {
            return set_child(py, slf, &[], key, value, stale_view);
        }

        // Replace a whole document. The index and the value are converted with
        // no borrow held; the write then checks that no document was added,
        // removed or changed meanwhile, so the index still means the same one.
        let idx: usize = key.extract()?;
        if idx >= documents {
            return Err(index_out_of_range());
        }
        // The value is written the way the document it replaces reads.
        let target =
            read_unchanged(slf, revision)?.scalar_target_at(&document_prefix(documents, idx));
        let mut new_root = python_to_node(py, value, target)?;

        let mut this = write_unchanged(slf, revision)?;
        let node = this.nodes.get_mut(idx).ok_or_else(index_out_of_range)?;
        keep_document_header(node, &mut new_root);
        keep_directory_include(node, &mut new_root);
        *node = new_root;
        node.mark_modified();
        Ok(())
    }

    fn __delitem__(slf: &Bound<'_, Self>, key: &Bound<'_, PyAny>) -> PyResult<()> {
        let revision = {
            let this = read_document(slf)?;
            if this.nodes.len() == 1 {
                drop(this);
                return del_child(slf.py(), slf, &[], key, stale_view);
            }
            this.revision
        };

        // Delete a whole document, its index converted with no borrow held.
        let idx: usize = key.extract()?;
        let mut this = write_unchanged(slf, revision)?;
        if idx >= this.nodes.len() {
            return Err(index_out_of_range());
        }
        let removed = this.nodes.remove(idx);
        if let Some(empty_documents) = removed.empty_documents {
            keep_empty_documents(&mut this.nodes, idx, *empty_documents);
        }
        // The cached source still contains the removed document; drop it so
        // the stream re-emits from the AST instead of replaying verbatim.
        this.source = None;
        Ok(())
    }

    fn __contains__(slf: &Bound<'_, Self>, key: &Bound<'_, PyAny>) -> PyResult<bool> {
        if read_document(slf)?.nodes.len() != 1 {
            return Ok(false);
        }
        contains_child(slf.py(), slf, &[], key, stale_view)
    }

    /// The value at `key`, or `default` (`None` unless given) when there is no
    /// such entry. Mirrors `dict.get`.
    #[pyo3(signature = (key, default=None))]
    fn get(
        slf: &Bound<'_, Self>,
        key: &Bound<'_, PyAny>,
        default: Option<Py<PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        lookup_item(slf, key).or_else(|failure| failure.or_default(slf.py(), default))
    }

    fn keys(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        if self.nodes.len() == 1 {
            let anchors = build_anchor_map(&self.nodes);
            node_keys(
                py,
                &self.nodes[0],
                &anchors,
                self.root_schema(&self.nodes[0]),
                self.resolve_timestamps,
            )
        } else {
            Err(pyo3::exceptions::PyTypeError::new_err(
                "keys() is only available on a single mapping document",
            ))
        }
    }

    /// Serialize the document back to YAML bytes, preserving structure.
    ///
    /// If the document has not been modified since loading, the original source
    /// is returned **byte-for-byte**. Once any value is changed, the document is
    /// re-emitted from the AST (preserving comments, styles, and include
    /// directives). When loaded with includes, directives are restored.
    pub fn to_yaml(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(PyBytes::new(py, &self.root_bytes()).into_any().unbind())
    }

    /// Record the path this document was loaded from (used by `save`).
    fn set_origin(&mut self, path: String) {
        self.origin_path = Some(path);
    }

    /// The path this document was loaded from, if any.
    #[getter]
    fn origin(&self) -> Option<String> {
        self.origin_path.clone()
    }

    /// Write the document back to disk, saving **only the changed files**.
    ///
    /// * Included files whose content was modified are rewritten in place;
    ///   untouched includes are left exactly as they were.
    /// * The root file is rewritten only if root-level content changed, or when
    ///   an explicit `path` is given (a save-as).
    ///
    /// With no `path`, the document must have been loaded from disk (so it knows
    /// its origin). Returns the list of paths that were written.
    #[pyo3(signature = (path=None))]
    fn save(&self, py: Python<'_>, path: Option<String>) -> PyResult<Py<PyAny>> {
        use std::path::PathBuf;

        let mut written: Vec<String> = Vec::new();

        // The root file is written when an explicit path is given, or when
        // root-level content (outside any include) changed. A directive edit,
        // like an upgrade's `%YAML 1.2` on a later document, is root-level
        // too, and no node's modified flag records it. Its destination is
        // settled first, so a save that cannot write the root writes nothing.
        let explicit = path.is_some();
        let root_changed =
            explicit || self.directive_edited || self.nodes.iter().any(emit::place_modified);
        let root_target = if root_changed {
            let target = path.or_else(|| self.origin_path.clone()).ok_or_else(|| {
                pyo3::exceptions::PyValueError::new_err(
                    "save() needs a path: this document was not loaded from a file",
                )
            })?;
            Some(PathBuf::from(target))
        } else {
            None
        };

        // 1. Included files whose own content changed.
        //    Conflicting edits to one file are refused before any write.
        let changed = crate::include::compute_changed_include_changes(&self.nodes, &self.file_map)
            .map_err(|error| crate::ffi::errors::include_error(py, &error))?;
        for (target, bytes) in changed {
            write_file(&target, &bytes)?;
            written.push(target.to_string_lossy().into_owned());
        }

        // 2. The root file.
        if let Some(target) = root_target {
            write_file(&target, &self.root_bytes())?;
            written.push(target.to_string_lossy().into_owned());
        }

        Ok(PyList::new(py, written)?.into_any().unbind())
    }

    /// The 1-based source range `(start_line, start_col, end_line, end_col)` of
    /// the document's root node.
    fn range(&self, py: Python<'_>) -> Py<PyAny> {
        match self.nodes.first() {
            Some(node) => node_range(py, node),
            None => py.None(),
        }
    }

    /// Whether the first document used an explicit `---` start marker.
    /// Read directly from the parsed tree, including before any edits.
    #[getter]
    fn explicit_start(&self) -> bool {
        self.nodes.first().is_some_and(|node| node.explicit_start)
    }

    /// The root [`YAMLRocksNode`] cursor: a metadata-bearing handle from which any node
    /// in the tree can be reached by indexing (`doc.node["server"]["port"]`).
    /// Unlike item access, indexing a `YAMLRocksNode` always yields another `YAMLRocksNode`, so
    /// comments, source location, style, anchor, and tag stay reachable down to
    /// individual scalars.
    ///
    /// In a stream of several documents this is the first document's root, as
    /// with `locate` and `anchors`; `doc[n].node` reaches any other
    /// mapping or sequence document (a scalar document reads as its plain value).
    #[getter]
    fn node(slf: &Bound<'_, Self>) -> PyResult<Py<YAMLRocksNode>> {
        let py = slf.py();
        let path = read_document(slf)?.first_document_path(Vec::new());
        Py::new(
            py,
            YAMLRocksNode {
                root: slf.clone().unbind(),
                path,
            },
        )
    }

    /// A mapping of every anchor name (`&name`) to the list of [`YAMLRocksNode`]s that
    /// define it, in source order, for discovering and navigating the document's
    /// anchors. A name can be defined more than once: a document may define it
    /// again, and every included file has anchors of its own. The list holds them
    /// all, so it does not say which one an alias reads: a definition's
    /// `YAMLRocksNode.aliases` (or an alias's `target`) does.
    #[getter]
    fn anchors(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let this = read_document(slf)?;
        let mut found: Vec<(String, Vec<PathSeg>)> = Vec::new();
        if let Some(root) = this.nodes.first() {
            collect_anchor_paths(
                root,
                this.reading_at(&this.first_document_path(Vec::new())),
                &mut Vec::new(),
                &mut found,
            );
        }
        // The walk meets each definition where it starts in the source, so
        // each name's list is in source order, and the names in the order
        // they are first defined.
        let dict = PyDict::new(py);
        for (name, path) in found {
            let node = Py::new(
                py,
                YAMLRocksNode {
                    root: slf.clone().unbind(),
                    path: this.first_document_path(path),
                },
            )?;
            match dict.get_item(&name)? {
                Some(definitions) => definitions.cast::<PyList>()?.append(node)?,
                None => dict.set_item(name, PyList::new(py, [node])?)?,
            }
        }
        Ok(dict.into_any().unbind())
    }

    /// Snapshot one document's values and metadata in a single tree traversal.
    /// Empty input returns None; use `loads_all` for a multi-document stream.
    fn to_tree(&self, py: Python<'_>) -> PyResult<Option<Py<super::tree::YAMLRocksTreeNode>>> {
        if self.nodes.len() > 1 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "to_tree() requires one document; use loads_all(option=OPT_ROUND_TRIP)",
            ));
        }
        self.nodes
            .first()
            .map(|node| {
                super::tree::snapshot(py, node, self.root_schema(node), self.resolve_timestamps)
            })
            .transpose()
    }

    /// Return the document as plain Python objects (a resolved snapshot).
    fn to_dict(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        if self.nodes.len() == 1 {
            let anchors = build_anchor_map(&self.nodes);
            node_to_python_with(
                py,
                &self.nodes[0],
                self.root_schema(&self.nodes[0]),
                self.resolve_timestamps,
                &anchors,
            )
        } else {
            let list = PyList::empty(py);
            for node in &self.nodes {
                // Each document resolves its aliases against its own anchors.
                let anchors = build_anchor_map(std::slice::from_ref(node));
                list.append(node_to_python_with(
                    py,
                    node,
                    self.root_schema(node),
                    self.resolve_timestamps,
                    &anchors,
                )?)?;
            }
            Ok(list.into_any().unbind())
        }
    }

    /// Walk every scalar leaf, yielding ``(path, value)`` pairs where ``path``
    /// is a tuple of mapping keys and sequence indices. Combine with item
    /// access to perform bulk edits:
    ///
    /// ```python
    /// for path, value in doc.walk():
    ///     if value == "TODO":
    ///         node = doc
    ///         for key in path[:-1]:
    ///             node = node[key]
    ///         node[path[-1]] = "done"
    /// ```
    fn walk(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let mut out: Vec<(Vec<Py<PyAny>>, Py<PyAny>)> = Vec::new();
        if let Some(root) = self.nodes.first() {
            let anchors = build_anchor_map(std::slice::from_ref(root));
            collect_leaves(
                py,
                root,
                &mut Vec::new(),
                &mut out,
                &anchors,
                self.root_schema(root),
                self.resolve_timestamps,
            )?;
        }
        leaves_to_list(py, out)
    }

    /// Resolve a data path to the [`YAMLRocksNode`] at that location, scalar leaves
    /// included, or ``None`` when the path does not resolve.
    ///
    /// ``path`` is a sequence of mapping keys (``str``) and sequence indices
    /// (``int``), the shape a validator emits when it reports where in the data a
    /// failure occurred (``["servers", 1, "port"]``). Unlike item access, which
    /// unwraps a scalar to its plain value, this always returns a positioned node,
    /// so ``.line`` / ``.column`` / ``.file`` / ``.range()`` are available right
    /// down to a leaf. The position is the value's own (not its key's).
    ///
    /// Returns ``None`` if any segment is absent (a missing key or an out-of-range
    /// index), so a caller can retry with shorter prefixes to fall back to the
    /// nearest enclosing container. Addresses the first document of a stream.
    ///
    /// ```python
    /// doc = yamlrocks.loads(b"port: 8080\n", option=yamlrocks.OPT_ROUND_TRIP)
    /// node = doc.locate(["port"])
    /// node.line, node.column  # (1, 7), the value 8080, 1-indexed
    /// ```
    fn locate(
        slf: &Bound<'_, Self>,
        path: &Bound<'_, PyAny>,
    ) -> PyResult<Option<Py<YAMLRocksNode>>> {
        // A bare string is iterable, so accepting one would silently walk its
        // characters; reject it so the `str | int` segments are explicit.
        if path.is_instance_of::<PyString>() {
            return Err(pyo3::exceptions::PyTypeError::new_err(
                "locate() takes a sequence of str/int path segments, not a str",
            ));
        }
        // Each segment is read before the document is borrowed, since an
        // index can run its own `__index__`.
        let mut wanted: Vec<LocateStep> = Vec::new();
        for item in path.try_iter()? {
            wanted.push(LocateStep::of(&item?)?);
        }

        let this = read_document(slf)?;
        let reading = this.reading_at(&this.first_document_path(Vec::new()));
        let Some(mut node) = resolve_path(&this.nodes, &this.first_document_path(Vec::new()))
        else {
            return Ok(None);
        };
        let mut steps = Vec::with_capacity(wanted.len());
        for want in &wanted {
            let step = match &node.kind {
                // Two of its identities can each match a key, a hex and a
                // long decimal spelling of one value: the later key wins, as
                // it does for `[]`.
                YamlNodeKind::Mapping(pairs) => want
                    .keys
                    .iter()
                    .filter_map(|key| lookup(pairs, key, reading))
                    .max()
                    .and_then(|position| {
                        KeyStep::of(&pairs[position].0, reading).map(PathSeg::Key)
                    }),
                YamlNodeKind::Sequence(_) => want.index.map(PathSeg::Index),
                _ => None,
            };
            let Some(child) = step.as_ref().and_then(|step| child_ref(node, step)) else {
                return Ok(None);
            };
            node = child;
            steps.extend(step);
        }

        let path = this.first_document_path(steps);
        drop(this);
        let node = Py::new(
            slf.py(),
            YAMLRocksNode {
                root: slf.clone().unbind(),
                path,
            },
        )?;
        Ok(Some(node))
    }
}

/// One segment of a `locate()` path, read as both of what it can address:
/// the mapping key it is, and the sequence position it names.
struct LocateStep {
    /// Every identity a key equal to the segment can have, tried in order.
    keys: Vec<KeyId>,
    index: Option<usize>,
}

impl LocateStep {
    /// Read the segment `item`: a `str`, or an `int` (anything with an
    /// `__index__`), which can be a mapping key as well as a position.
    fn of(item: &Bound<'_, PyAny>) -> PyResult<Self> {
        if let Ok(text) = item.cast::<PyString>() {
            // A `str` subclass can define `__index__` too, and then it is a
            // position in a sequence as well, as cursor indexing reads it.
            let index = if item.is_exact_instance_of::<PyString>() {
                None
            } else {
                index_of(item)?.and_then(|number| number.extract().ok())
            };
            return Ok(Self {
                keys: vec![KeyId::Str(text.to_str()?.to_owned())],
                index,
            });
        }

        let Some(number) = index_of(item)? else {
            return Err(not_a_key());
        };
        let keys = match exact_key_id(item) {
            Some(key) => vec![key],
            // The value its `__index__` gives, for an `int` of another kind,
            // and for one too large for that: `[]` compares such an `int`
            // with `==`, which `locate()` has no room for, so it matches by
            // the identities a key of that value can have instead.
            None => match exact_key_id(number.as_any()) {
                Some(key) => vec![key],
                None => huge_int_key_ids(&number),
            },
        };
        Ok(Self {
            keys,
            index: number.extract().ok(),
        })
    }
}

/// The key identities of an `int` too large for [`exact_key_id`]. Its hex
/// digits match a key written in hex, octal, binary or a decimal short enough
/// to have a hex identity. Past that length, a decimal key keeps its own
/// digits, so the `int` is written in decimal too. That only works with
/// Python's digit limit raised, the one way such a key loads at all.
fn huge_int_key_ids(number: &Bound<'_, PyInt>) -> Vec<KeyId> {
    let mut keys = Vec::with_capacity(2);
    if let Ok(hex) = number
        .call_method1("__format__", ("x",))
        .and_then(|hex| hex.extract::<String>())
    {
        keys.push(KeyId::BigInt(Identity::Big(hex)));
    }

    let bits: u64 = number
        .call_method0("bit_length")
        .and_then(|bits| bits.extract())
        .unwrap_or(0);
    if bits > bigint::HEX_IDENTITY_MAX_BITS {
        if let Ok(decimal) = number.str().and_then(|text| text.extract::<String>()) {
            keys.push(KeyId::BigInt(Identity::Decimal(decimal)));
        }
    }

    keys
}

impl YAMLRocksDocument {
    pub fn new(nodes: Vec<YamlNode>) -> Self {
        Self {
            nodes,
            source: None,
            file_map: Vec::new(),
            file_sources: Vec::new(),
            origin_path: None,
            null_style: NullStyle::Empty,
            double_quotes: true,
            upgraded: false,
            schema: Schema::Yaml12,
            resolve_timestamps: false,
            revision: 0,
            directive_edited: false,
            options_schema: None,
            rootless_empty_documents: Vec::new(),
            rootless_leading_bom: false,
        }
    }

    /// Construct a document that tracks the source files of resolved includes,
    /// along with each file's original text for byte-exact write-back.
    pub fn with_file_map(
        nodes: Vec<YamlNode>,
        file_map: Vec<PathBuf>,
        file_sources: Vec<Option<String>>,
    ) -> Self {
        Self {
            nodes,
            source: None,
            file_map,
            file_sources,
            origin_path: None,
            null_style: NullStyle::Empty,
            double_quotes: true,
            upgraded: false,
            schema: Schema::Yaml12,
            resolve_timestamps: false,
            revision: 0,
            directive_edited: false,
            options_schema: None,
            rootless_empty_documents: Vec::new(),
            rootless_leading_bom: false,
        }
    }

    pub fn with_source(mut self, source: String) -> Self {
        self.source = Some(source);
        self
    }

    /// Keep the empty documents of a stream that has no root, and whether it
    /// started with a byte order mark, so the stream re-emits from the tree
    /// with every document its source had.
    pub fn with_rootless_stream(
        mut self,
        empty_documents: Vec<EmptyDocument>,
        leading_bom: bool,
    ) -> Self {
        self.rootless_empty_documents = empty_documents;
        self.rootless_leading_bom = leading_bom;
        self
    }

    /// Set the null style applied to synthetic (edited-in) nulls on re-emission.
    pub fn with_null_style(mut self, null_style: NullStyle) -> Self {
        self.null_style = null_style;
        self
    }

    /// Mark the document as loaded with `OPT_UPGRADE_1_1` so re-emission stamps a
    /// `%YAML 1.2` directive on every document of the stream.
    ///
    /// The first document gets its stamp on the way out (see [`Self::stamped`]).
    /// A later one carries it in the tree, and then the stream re-emits from
    /// the tree rather than the cached source, which has no such directive.
    /// Call it after [`Self::with_rootless_stream`], so a stream of only empty
    /// documents is stamped too.
    pub fn with_upgraded(mut self, upgraded: bool) -> Self {
        self.upgraded = upgraded;
        if upgraded
            && super::upgrade::stamp_documents_yaml_1_2(
                &mut self.nodes,
                &mut self.rootless_empty_documents,
            )
        {
            self.directive_edited = true;
        }
        self
    }

    /// Set whether freshly assigned strings that need quoting use double quotes.
    pub fn with_double_quotes(mut self, double_quotes: bool) -> Self {
        self.double_quotes = double_quotes;
        self
    }

    /// Set the schema whose rules govern quoting of freshly assigned scalars, so
    /// an edit to a document loaded under YAML 1.1 stays 1.1-safe.
    pub fn with_schema(mut self, schema: Schema) -> Self {
        self.schema = schema;
        self
    }

    /// Set the schema the load's options select, so each document of the
    /// stream reads under its own `%YAML` directive, or under this one
    /// without a directive (see [`Self::root_schema`]).
    pub fn with_options_schema(mut self, options_schema: Schema) -> Self {
        self.options_schema = Some(options_schema);
        self
    }

    /// Set whether reads resolve plain timestamp scalars to `date`/`datetime`
    /// (`OPT_TIMESTAMPS` or `OPT_PYYAML_COMPAT`).
    pub fn with_resolve_timestamps(mut self, resolve_timestamps: bool) -> Self {
        self.resolve_timestamps = resolve_timestamps;
        self
    }

    /// The serialized bytes of the root document (verbatim when unmodified),
    /// stamped with a `%YAML 1.2` directive when the document was upgraded.
    fn root_bytes(&self) -> Vec<u8> {
        let bytes = match &self.source {
            Some(source) if !self.directive_edited && !nodes_modified(&self.nodes) => {
                source.as_bytes().to_vec()
            }
            _ => self.emit_nodes(),
        };
        self.stamped(bytes)
    }

    /// The serialized bytes of the root document, always rendered from the
    /// tree, even when it is unmodified and its cached source would do.
    ///
    /// The test suite uses this to run the round-trip emitter over documents
    /// that `to_yaml` would answer from the cache, so a fidelity regression in
    /// the composer or the emitter cannot hide behind it.
    pub fn root_bytes_from_tree(&self) -> Vec<u8> {
        self.stamped(self.emit_nodes())
    }

    /// `bytes`, stamped with a `%YAML 1.2` directive when the document was
    /// upgraded.
    ///
    /// A stream without a single document (empty, or only a byte order mark,
    /// comments and blank lines) is left alone: a directive needs a document
    /// to belong to, so stamping one would add a document the source never had.
    fn stamped(&self, mut bytes: Vec<u8>) -> Vec<u8> {
        if self.upgraded && self.has_documents() {
            stamp_yaml_1_2(&mut bytes);
        }
        bytes
    }

    /// Whether the stream holds at least one document, a root or an empty one.
    fn has_documents(&self) -> bool {
        !self.nodes.is_empty() || !self.rootless_empty_documents.is_empty()
    }

    /// The full path to a node at `inner` steps below the first document's
    /// root, which the document-wide accessors (`node`, `locate`, `anchors`)
    /// address.
    fn first_document_path(&self, inner: Vec<PathSeg>) -> Vec<PathSeg> {
        let mut path = document_prefix(self.nodes.len(), 0);
        path.extend(inner);
        path
    }

    /// The schema the document root `root` reads under.
    ///
    /// A `%YAML` directive covers only the document it opens, so in a stream
    /// each root reads under its own, or under the options' schema without
    /// one, as the load's checks read it. An upgraded stream reads as 1.2
    /// throughout, every document declared so, and a document built without
    /// options (a dump) reads everything under [`Self::schema`].
    fn root_schema(&self, root: &YamlNode) -> Schema {
        match self.options_schema {
            Some(options_schema) if !self.upgraded => root.document_schema(options_schema),
            _ => self.schema,
        }
    }

    /// The schema of the document `path` addresses, see [`Self::root_schema`].
    fn schema_at(&self, path: &[PathSeg]) -> Schema {
        match split_document(&self.nodes, path) {
            Some(split) => self.root_schema(&split.document[0]),
            None => self.schema,
        }
    }

    /// How the document `path` addresses reads scalars, and so which key a
    /// mapping entry has.
    fn reading_at(&self, path: &[PathSeg]) -> Reading {
        Reading {
            schema: self.schema_at(path),
            resolve_timestamps: self.resolve_timestamps,
        }
    }

    /// How a scalar freshly assigned at `path` must be written, so that it
    /// reads back as what was assigned. See [`Self::write_schema_at`].
    fn scalar_target_at(&self, path: &[PathSeg]) -> ScalarTarget {
        ScalarTarget {
            double_quotes: self.double_quotes,
            schema: self.write_schema_at(path),
            resolve_timestamps: self.resolve_timestamps,
        }
    }

    /// The schema a value written at `path` is quoted for.
    ///
    /// The document reads it under its own schema, included content too. But
    /// a value written into included content lands in that file, which reads
    /// on its own under its own `%YAML` directive, or the load's options
    /// without one. Quoting is safe under either, so the value is quoted for
    /// a 1.1 schema when any file along the path reads under one: `1:20` is
    /// then quoted, and comes back a string both in this document and from
    /// the file on its own.
    fn write_schema_at(&self, path: &[PathSeg]) -> Schema {
        let document_schema = self.schema_at(path);
        if document_schema.is_yaml_11() {
            return document_schema;
        }
        let Some(split) = split_document(&self.nodes, path) else {
            return document_schema;
        };
        let options_schema = self.options_schema.unwrap_or(self.schema);

        // The node the path ends at counts too: a value is written into it,
        // or in its place, and quoting is safe either way.
        let mut node = &split.document[0];
        let mut path_nodes = vec![node];
        for step in split.inner {
            let child = match (&node.kind, step) {
                (YamlNodeKind::Mapping(pairs), PathSeg::Key(key)) => {
                    key.position(pairs).map(|at| &pairs[at].1)
                }
                (YamlNodeKind::Mapping(pairs), PathSeg::KeyNode(key)) => {
                    key.position(pairs).map(|at| &pairs[at].0)
                }
                (YamlNodeKind::Sequence(items), PathSeg::Index(at)) => items.get(*at),
                _ => None,
            };
            let Some(child) = child else {
                break;
            };
            node = child;
            path_nodes.push(node);
        }

        path_nodes
            .into_iter()
            .filter_map(|node| node.source.as_ref())
            .find_map(|source| included_yaml_11_schema(source, options_schema))
            .unwrap_or(document_schema)
    }

    /// Re-emit the document from the AST (used when modified or sourceless).
    /// Always as a stream, even for one root: the empty documents around it
    /// are part of the stream, not of the root.
    fn emit_nodes(&self) -> Vec<u8> {
        if self.nodes.is_empty() {
            return emit_rootless_stream(&self.rootless_empty_documents, self.rootless_leading_bom);
        }

        emit_roundtrip_all_with(&self.nodes, self.null_style)
    }
}

/// Hand the empty documents of a root removed from `nodes` at `idx` to a
/// remaining neighbour, so deleting a document removes only that document.
/// The ones before it now precede the root that followed it; with no root
/// after it, they and any that ended the stream move to the new last root.
/// With no root left at all, there is nothing to carry them.
fn keep_empty_documents(nodes: &mut [YamlNode], idx: usize, removed: EmptyDocuments) {
    if let Some(next) = nodes.get_mut(idx) {
        let carried = next.empty_documents.get_or_insert_with(Default::default);
        carried.before.splice(0..0, removed.before);
    } else if let Some(last) = nodes.last_mut() {
        let carried = last.empty_documents.get_or_insert_with(Default::default);
        carried.after.extend(removed.before);
        carried.after.extend(removed.after);
    }
}

/// Prepend a `%YAML 1.2` version directive to `buf` so an upgraded document
/// declares its version (and is read back as 1.2, not re-upgraded). A leading
/// byte order mark stays first; an existing `---` document-start marker is
/// reused, otherwise one is added. Any `%YAML` directive among the leading
/// directives is dropped (the canonical 1.2 declaration replaces it); a `%TAG`
/// directive is kept in place, with `%YAML 1.2` inserted ahead of it. Comment
/// and blank lines may sit before, between, or after those directives; the
/// stamp goes ahead of all of them.
fn stamp_yaml_1_2(buf: &mut Vec<u8>) {
    const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
    let at = if buf.starts_with(&BOM) { BOM.len() } else { 0 };
    // Walk the leading lines up to the first document's marker or content. A
    // `%YAML` line is dropped (the canonical 1.2 declaration below replaces it;
    // this also keeps re-stamping idempotent); any other directive (a `%TAG`
    // handle) is kept and skipped over so the marker is found past it, not
    // before it. Inserting `%YAML 1.2\n---\n` ahead of a `%TAG` would strand the
    // handle after a document start and fail to reload. Comment and blank lines
    // are skipped too: a `---` after them is still the first document's marker,
    // and adding another one ahead of them would add a document.
    let mut cursor = at;
    loop {
        let rest = &buf[cursor..];
        let line_len = line_length(rest);
        if rest.starts_with(b"%YAML") {
            buf.drain(cursor..cursor + line_len);
        } else if rest.starts_with(b"%") || is_comment_or_blank_line(&rest[..line_len]) {
            if line_len == 0 {
                break;
            }
            cursor += line_len;
        } else {
            break;
        }
    }
    let body = &buf[cursor..];
    let has_marker = body.starts_with(b"---")
        && body
            .get(3)
            .is_none_or(|&b| matches!(b, b'\n' | b'\r' | b' ' | b'\t'));
    let mut stamp: Vec<u8> = b"%YAML 1.2\n".to_vec();
    if !has_marker {
        // No directives precede us here (a directive always carries its own
        // `---`), so the marker can sit right after the version line.
        stamp.extend_from_slice(b"---\n");
    }
    buf.splice(at..at, stamp);
}

/// The length of the first line of `text`, its line break included (`\n`,
/// `\r\n`, or a lone `\r`), or all of `text` when it has no line break.
fn line_length(text: &[u8]) -> usize {
    match text.iter().position(|&b| b == b'\n' || b == b'\r') {
        Some(at) if text[at] == b'\r' && text.get(at + 1) == Some(&b'\n') => at + 2,
        Some(at) => at + 1,
        None => text.len(),
    }
}

/// Whether `line` holds nothing but whitespace, optionally ending in a comment.
fn is_comment_or_blank_line(line: &[u8]) -> bool {
    let content = line
        .iter()
        .position(|&b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
    content.is_none_or(|at| line[at] == b'#')
}

/// A live proxy onto a nested node of a [`YAMLRocksDocument`], addressed by path.
///
/// A view never changes after it is made, so it is frozen: calls on it borrow
/// only its document, never the view itself.
#[pyclass(name = "YAMLRocksDocumentView", frozen)]
pub struct YAMLRocksDocumentView {
    root: Py<YAMLRocksDocument>,
    path: Vec<PathSeg>,
}

#[pymethods]
impl YAMLRocksDocumentView {
    fn __len__(&self, py: Python<'_>) -> PyResult<usize> {
        let doc = read_document(self.root.bind(py))?;
        let (document, node) =
            resolve_in_document(&doc.nodes, &self.path).ok_or_else(stale_view)?;
        let anchors = build_anchor_map(document);
        container_len(
            py,
            node,
            doc.schema_at(&self.path),
            &anchors,
            doc.resolve_timestamps,
        )
    }

    fn __getitem__(&self, py: Python<'_>, key: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        Ok(get_child(
            py,
            self.root.bind(py),
            &self.path,
            key,
            stale_view,
        )?)
    }

    fn __setitem__(
        &self,
        py: Python<'_>,
        key: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        set_child(py, self.root.bind(py), &self.path, key, value, stale_view)
    }

    fn __delitem__(&self, py: Python<'_>, key: &Bound<'_, PyAny>) -> PyResult<()> {
        del_child(py, self.root.bind(py), &self.path, key, stale_view)
    }

    fn __contains__(&self, py: Python<'_>, key: &Bound<'_, PyAny>) -> PyResult<bool> {
        contains_child(py, self.root.bind(py), &self.path, key, stale_view)
    }

    /// The value at `key`, or `default` (`None` unless given) when there is no
    /// such entry. Mirrors `dict.get`.
    #[pyo3(signature = (key, default=None))]
    fn get(
        &self,
        py: Python<'_>,
        key: &Bound<'_, PyAny>,
        default: Option<Py<PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        get_child(py, self.root.bind(py), &self.path, key, stale_view)
            .or_else(|failure| failure.or_default(py, default))
    }

    fn keys(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let doc = read_document(self.root.bind(py))?;
        let (document, node) =
            resolve_in_document(&doc.nodes, &self.path).ok_or_else(stale_view)?;
        let anchors = build_anchor_map(document);
        node_keys(
            py,
            node,
            &anchors,
            doc.schema_at(&self.path),
            doc.resolve_timestamps,
        )
    }

    /// The [`YAMLRocksNode`] cursor for this view's node: a metadata-bearing handle
    /// exposing comments, source location, style, anchor, and tag.
    #[getter]
    fn node(&self, py: Python<'_>) -> PyResult<Py<YAMLRocksNode>> {
        Py::new(
            py,
            YAMLRocksNode {
                root: self.root.clone_ref(py),
                path: self.path.clone(),
            },
        )
    }

    /// The resolved plain-Python value of this node (dict/list/scalar).
    fn unwrap(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let doc = read_document(self.root.bind(py))?;
        let (document, node) =
            resolve_in_document(&doc.nodes, &self.path).ok_or_else(stale_view)?;
        let anchors = build_anchor_map(document);
        node_to_python_with(
            py,
            node,
            doc.schema_at(&self.path),
            doc.resolve_timestamps,
            &anchors,
        )
    }

    /// Alias for [`unwrap`](Self::unwrap): the resolved plain-Python value.
    fn to_dict(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.unwrap(py)
    }

    /// The node's 1-based source range `(start_line, start_col, end_line,
    /// end_col)`.
    fn range(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_view)?;
        Ok(node_range(py, node))
    }

    /// Walk every scalar leaf below this view, yielding ``(path, value)`` pairs
    /// relative to this node.
    fn walk(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let doc = read_document(self.root.bind(py))?;
        let (document, node) =
            resolve_in_document(&doc.nodes, &self.path).ok_or_else(stale_view)?;
        let anchors = build_anchor_map(document);
        let mut out: Vec<(Vec<Py<PyAny>>, Py<PyAny>)> = Vec::new();
        collect_leaves(
            py,
            node,
            &mut Vec::new(),
            &mut out,
            &anchors,
            doc.schema_at(&self.path),
            doc.resolve_timestamps,
        )?;
        leaves_to_list(py, out)
    }

    /// Serialize just this nested node back to YAML bytes.
    fn to_yaml(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_view)?;
        Ok(PyBytes::new(py, &emit_roundtrip_with(node, doc.null_style))
            .into_any()
            .unbind())
    }

    fn __repr__(&self, py: Python<'_>) -> String {
        format!(
            "YAMLRocksDocumentView({})",
            describe_target(self.root.bind(py), &self.path)
        )
    }
}

/// What a view or cursor's `repr()` shows for the node at `path`: its kind,
/// `<stale>` when the path no longer resolves, or `<in use>` when the document
/// cannot be read right now. A `repr()` that raised would get in the way of
/// the very error messages and debuggers that call it.
fn describe_target(root: &Bound<'_, YAMLRocksDocument>, path: &[PathSeg]) -> &'static str {
    let Ok(doc) = read_document(root) else {
        return "<in use>";
    };
    resolve_path(&doc.nodes, path).map_or("<stale>", node_kind_name)
}

/// A metadata-bearing handle onto a single node of a [`YAMLRocksDocument`].
///
/// Where [`YAMLRocksDocumentView`] targets containers and resolves scalars to plain
/// Python values, a `YAMLRocksNode` is returned for *every* node (scalars included), so
/// comments, source location, scalar/collection style, anchor, and tag are
/// always reachable without knowing the node's path in advance. Obtain the root
/// cursor with `YAMLRocksDocument.node`, then index into it (`doc.node["server"]["port"]`)
/// to address any node in the tree; each index step returns another `YAMLRocksNode`.
///
/// Comments follow YAML's own placement. `comment_before` is the standalone
/// comment above a node (above its key, for a mapping value) and `comment` is
/// the comment trailing the entry: after the value on its own line, or after the
/// `key:`/`-` that introduces it when the value is a block written below. Both
/// read and write the bare comment text, without the leading `#`.
///
/// Like a view, a cursor never changes after it is made (its setters write to
/// the document), so it is frozen.
#[pyclass(name = "YAMLRocksNode", frozen)]
pub struct YAMLRocksNode {
    root: Py<YAMLRocksDocument>,
    path: Vec<PathSeg>,
}

#[pymethods]
impl YAMLRocksNode {
    /// The resolved plain-Python value of this node (scalar, dict, or list).
    #[getter]
    fn value(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let doc = read_document(self.root.bind(py))?;
        let (document, node) =
            resolve_in_document(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        let anchors = build_anchor_map(document);
        node_to_python_with(
            py,
            node,
            doc.schema_at(&self.path),
            doc.resolve_timestamps,
            &anchors,
        )
    }

    /// Replace this node's value, preserving its comments, anchor, and tag.
    #[setter]
    fn set_value(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
        let root = self.root.bind(py);
        let (revision, target) = {
            let doc = read_document(root)?;
            resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
            (doc.revision, doc.scalar_target_at(&self.path))
        };
        // Converting the value runs its own Python code, which may read this
        // document (or copy it, when the value is a view of it), so it happens
        // with no borrow held.
        let mut new_val = python_to_node(py, value, target)?;

        let mut guard = write_unchanged(root, revision)?;
        let doc = &mut *guard;
        let (document_root, steps) =
            split_document_mut(&mut doc.nodes, &self.path).ok_or_else(stale_node)?;
        if let Some(file_id) = file_at(document_root, steps) {
            place_in_file(&mut new_val, file_id);
        }
        replace_in_document(document_root, &doc.file_map, new_val, stale_node, |root| {
            descend_mut(root, steps)
        })
    }

    /// The node's 1-based source line.
    #[getter]
    fn line(&self, py: Python<'_>) -> PyResult<u32> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node.span.line + 1)
    }

    /// The node's 1-based source column.
    #[getter]
    fn column(&self, py: Python<'_>) -> PyResult<u32> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node.span.column + 1)
    }

    /// The node's 1-based ``(start_line, start_col, end_line, end_col)`` source
    /// range, for underlining the exact span in an editor. The start matches
    /// [`line`](Self::line)/[`column`](Self::column); the end is the node's source
    /// end (a collection spans to the furthest end of any child).
    fn range(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node_range(py, node))
    }

    /// The 0-based byte offset of the node's first source character.
    ///
    /// Together with [`end_offset`](Self::end_offset) this gives the node's exact
    /// source extent, so the original bytes can be sliced directly
    /// (`source[node.offset : node.end_offset]`) — something line/column alone
    /// cannot do without re-deriving offsets.
    #[getter]
    fn offset(&self, py: Python<'_>) -> PyResult<usize> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node.span.offset)
    }

    /// The 0-based byte offset just past the node's last source character.
    ///
    /// Exact (not the approximation [`range`](Self::range) derives from the
    /// post-scan text): the scanner records each scalar's true source end, and a
    /// collection spans to the furthest end of any child.
    #[getter]
    fn end_offset(&self, py: Python<'_>) -> PyResult<usize> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node.end_offset)
    }

    /// The path of the source file this node came from, or `None` when the
    /// document was not loaded with includes (so there is a single source).
    #[getter]
    fn file(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(doc
            .file_map
            .get(node.span.file_id as usize)
            .map(|p| p.to_string_lossy().into_owned()))
    }

    /// The comment trailing this node, or `None`. The returned text has no
    /// leading `#` or surrounding whitespace.
    ///
    /// For a value written on the key's own line this is the comment after it
    /// (`port: 8080  # the http port`). For a block mapping or sequence, whose
    /// value starts on the line below, YAML puts that comment after the key
    /// instead (`servers: # the whole pool`), and it is read there. A sequence
    /// item written under its own dash (`- # note`) works the same way.
    #[getter]
    fn comment(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node.comments.inline.clone())
    }

    /// Set or clear the trailing comment. Pass the bare text (no `#`) or `None`.
    /// It is written where YAML puts it for this node: after the value, or after
    /// the `key:`/`-` when the value is a block written on the lines below.
    #[setter]
    fn set_comment(&self, py: Python<'_>, text: Option<String>) -> PyResult<()> {
        let text = inline_comment_text(text)?;
        let mut doc = write_document(self.root.bind(py))?;
        let node = resolve_path_mut(&mut doc.nodes, &self.path).ok_or_else(stale_node)?;
        node.comments.inline = text;
        // A freshly set comment uses default spacing (one space), not whatever
        // alignment padding the previous comment on this node happened to have.
        node.comments.inline_spaces = 0;
        node.mark_modified();
        Ok(())
    }

    /// The standalone comment line(s) above this node, joined by newlines, or
    /// `None`. For a mapping value this is the comment above its key.
    ///
    /// A sequence item's head block can straddle its `-`: the item itself
    /// reports the comments above the dash, while the first key inside it
    /// reports the ones written below a comment on that dash, which is where
    /// they sit relative to that key. Each writes back the part it reads.
    #[getter]
    fn comment_before(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let doc = read_document(self.root.bind(py))?;
        let (node, scope) = resolve_head(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(head_comment_text(node, scope))
    }

    /// Set or clear the standalone comment above this node. A multi-line string
    /// becomes one comment line per line; `None` removes it.
    #[setter]
    fn set_comment_before(&self, py: Python<'_>, text: Option<String>) -> PyResult<()> {
        let mut doc = write_document(self.root.bind(py))?;
        let (node, scope) = resolve_head_mut(&mut doc.nodes, &self.path).ok_or_else(stale_node)?;
        // Replace only the part this cursor reads, and keep the other side of the
        // dash: the caller never saw it, so overwriting it would delete a comment
        // out from under them.
        let kept: Vec<HeadComment> = match scope {
            HeadScope::All => Vec::new(),
            HeadScope::AboveDash | HeadScope::BelowDash => node
                .comments
                .head
                .iter()
                .filter(|comment| comment.below_introducer == (scope == HeadScope::AboveDash))
                .cloned()
                .collect(),
        };
        let written = split_comment_lines(text)?
            .into_iter()
            .map(|text| HeadComment {
                text: text.into_boxed_str(),
                below_introducer: scope == HeadScope::BelowDash,
            });
        // Source order: everything above the dash, then everything below it.
        node.comments.head = if scope == HeadScope::BelowDash {
            kept.into_iter().chain(written).collect()
        } else {
            written.chain(kept).collect()
        };
        node.mark_modified();
        Ok(())
    }

    /// The trailing comment line(s) after this node, joined by newlines, or
    /// `None`. For a block collection this is the comment block at the end of the
    /// mapping or sequence, indented with its contents; for the document root it
    /// is the comment block at the end of the file.
    #[getter]
    fn comment_after(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(join_comment_lines(&node.comments.foot))
    }

    /// Set or clear the trailing comment after this node. A multi-line string
    /// becomes one comment line per line; `None` removes it. On a block mapping or
    /// sequence the block is emitted at the collection's own indent, after its
    /// last entry; on the document root it is a comment at the end of the file.
    ///
    /// A foot comment only has a well-defined rendered position after a block
    /// collection or at the document root. Setting one on a scalar or a flow
    /// collection (anywhere but the root) has nowhere to emit, so it is rejected
    /// with `ValueError` rather than stored and silently dropped on re-emit.
    /// Clearing (`None`) is always allowed.
    #[setter]
    fn set_comment_after(&self, py: Python<'_>, text: Option<String>) -> PyResult<()> {
        let mut doc = write_document(self.root.bind(py))?;
        let (root, inner) =
            split_document_mut(&mut doc.nodes, &self.path).ok_or_else(stale_node)?;
        let is_document_root = inner.is_empty();
        let node = descend_mut(root, inner).ok_or_else(stale_node)?;
        // A document root renders a foot for any node kind; elsewhere only a
        // non-empty block mapping or sequence does.
        if text.is_some() && !is_document_root && !renders_foot(node) {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "comment_after is only supported on a block mapping, a block \
                 sequence, or the document root",
            ));
        }
        node.comments.foot = split_comment_lines(text)?;
        node.mark_modified();
        Ok(())
    }

    /// The presentation style: a scalar's quoting (`plain`, `single`, `double`,
    /// `literal`, `folded`), a collection's layout (`block`, `flow`), `alias`,
    /// or `null`.
    #[getter]
    fn style(&self, py: Python<'_>) -> PyResult<&'static str> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node_style_name(node))
    }

    /// The node's anchor name (`&name`), or `None`.
    #[getter]
    fn anchor(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node.anchor.clone())
    }

    /// Set or clear this node's anchor (`&name`). The name must be unique: it is
    /// an error to assign a name already defined on another node, so the document
    /// can never emit two `&name` definitions. Pass `None` to remove the anchor.
    ///
    /// An alias carries no anchor of its own, so setting one on an alias node
    /// is refused. Renaming or removing an anchor an alias still refers to is
    /// refused too, as deleting the node would be: the alias would be left
    /// without its anchor, or fall back to an earlier one of the same name.
    #[setter]
    fn set_anchor(&self, py: Python<'_>, name: Option<String>) -> PyResult<()> {
        if name.as_deref() == Some("") {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "anchor name cannot be empty",
            ));
        }

        let mut doc = write_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;

        // YAML gives an alias no properties: `&y *x` does not load. Clearing
        // the anchor an alias never has is harmless, so only setting one fails.
        if let (Some(name), YamlNodeKind::Alias(target)) = (&name, &node.kind) {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "cannot set anchor '&{name}' on an alias ('*{target}'): an alias stands for \
                 the node it refers to and cannot carry an anchor of its own. Set the anchor \
                 on that node (the alias's `target`), or detach() the alias first."
            )));
        }
        if node.anchor == name {
            return Ok(());
        }

        if let Some(ref name) = name {
            // The name must be a single anchor token: an emitted `&name` is read
            // back by the same rule, so whitespace, a line break, or a flow
            // indicator (`,[]{}`) would split it and corrupt the document
            // (`anchor = "a b"` -> `&a b value`, reloading as the value `b value`).
            if let Some(bad) = name.chars().find(|&c| !crate::scanner::is_anchor_char(c)) {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "invalid anchor name {name:?}: cannot contain whitespace, line breaks, \
                     or flow indicators (found {bad:?})"
                )));
            }
            // Anchor names are scoped to their document: another document of
            // the stream may define the same name.
            let split = split_document(&doc.nodes, &self.path).ok_or_else(stale_node)?;
            if let Some(existing) =
                find_anchor_path(split.document, name, doc.reading_at(&self.path))
            {
                if existing != split.inner {
                    return Err(pyo3::exceptions::PyValueError::new_err(format!(
                        "anchor name '{name}' is already used by another node"
                    )));
                }
            }
        }

        // An alias means the nearest definition of its name before it. So
        // renaming or removing this definition can orphan an alias, or hand it
        // to an earlier definition of the name, and a new name here can take
        // over an alias of an earlier one. Make the change, and undo it when
        // any alias now refers to another definition than it did.
        let (document_root, steps) =
            split_document_mut(&mut doc.nodes, &self.path).ok_or_else(stale_node)?;
        let node = descend(document_root, steps).ok_or_else(stale_node)?;
        let edited = std::collections::HashSet::from([std::ptr::from_ref(node)]);
        let (before, new_name_in_use) = match &name {
            Some(new_name) => alias_bindings_and_use_of(document_root, &edited, new_name),
            None => (alias_bindings(document_root, &edited), false),
        };

        // Only the aliases using the old anchor can lose it, and only those
        // written with the new name can be taken over by it. With neither,
        // nothing can move, and the walk after the change is spared.
        let can_move_an_alias = new_name_in_use || before.contains(&Binding::Edited);

        let node = descend_mut(document_root, steps).ok_or_else(stale_node)?;
        let old_anchor = std::mem::replace(&mut node.anchor, name.clone());
        let rebound = can_move_an_alias
            .then(|| first_rebound_alias(document_root, &edited, &before))
            .flatten();
        if let Some(rebound) = rebound {
            let action = match (&old_anchor, &name) {
                (Some(_), Some(new_name)) => {
                    format!("renaming this node's anchor to '&{new_name}'")
                }
                (Some(_), None) => "clearing this node's anchor".to_owned(),
                (None, Some(new_name)) => format!("setting anchor '&{new_name}' on this node"),
                // Unreachable: setting no anchor on a node without one
                // returned early above.
                (None, None) => "changing this node's anchor".to_owned(),
            };
            let root_file = document_root.span.file_id;
            let node = descend_mut(document_root, steps).ok_or_else(stale_node)?;
            node.anchor = old_anchor;
            return Err(rebound_alias_error(
                &action,
                &rebound,
                root_file,
                &doc.file_map,
            ));
        }

        // The anchor on a value an include directive resolved to is written
        // with the directive, so the change is the including file's. Marking
        // the content would rewrite the included file instead, and leave the
        // file holding the directive as it was.
        let node = descend_mut(document_root, steps).ok_or_else(stale_node)?;
        match node.source {
            Some(_) => {
                place_comments_mut(node).modified = true;
                doc.directive_edited = true;
            }
            None => node.mark_modified(),
        }
        Ok(())
    }

    /// Turn this node into an alias (`*name`) of an existing anchor, replacing
    /// its current value. The anchor must already be defined **earlier in the
    /// document** (YAML resolves an alias to a prior anchor), so this can never
    /// produce a dangling or forward reference. Use it after marking the target
    /// with `anchor = "name"`. The node's own anchor and tag go, since an
    /// alias carries neither. A node written as a directive (`!include*`,
    /// `!secret`, `!env_var`) is refused: replace or remove the directive first.
    fn make_alias(&self, py: Python<'_>, name: String) -> PyResult<()> {
        let mut doc = write_document(self.root.bind(py))?;

        // A directive's value is written elsewhere: in the file an include
        // read, or as the argument of `!secret`/`!env_var`. Write-back puts an
        // alias there, where it either means another file's anchor or breaks
        // the tag, so the directive has to go before the node can be an alias.
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        if let Some(source) = &node.source {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "this node is written as a '{}' directive; replace or remove the directive \
                 before making it an alias",
                source.tag.resolved()
            )));
        }

        // An alias can only refer to an anchor of its own document.
        let split = split_document(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        let anchor_path = find_anchor_path(split.document, &name, doc.reading_at(&self.path))
            .ok_or_else(|| {
                pyo3::exceptions::PyValueError::new_err(format!(
                    "no anchor '&{name}' is defined in this document"
                ))
            })?;
        // `path_precedes` treats an ancestor as preceding its descendant, so an
        // anchored ancestor passes this check. Whether the alias would refer to
        // it, a cycle, is left to the scoped check below: the first definition
        // in the document need not be the one in the alias's file.
        if !split.inner.starts_with(&anchor_path)
            && !path_precedes(split.document, &anchor_path, split.inner)
        {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "anchor '&{name}' must be defined before the alias that references it"
            )));
        }

        // The checks above go by the document, but an anchor is scoped to the
        // document of the file it is written in. So make the alias, and undo
        // it when it does not resolve there, or when the anchor or content the
        // node loses was what another alias still needs.
        let (document_root, steps) =
            split_document_mut(&mut doc.nodes, &self.path).ok_or_else(stale_node)?;
        let slot = PinnedSlot::of(document_root, steps).ok_or_else(stale_node)?;
        let node = slot.get(document_root).ok_or_else(stale_node)?;
        let replaced = edited_nodes(node);
        let before = alias_bindings(document_root, &replaced);

        let node = slot.get_mut(document_root).ok_or_else(stale_node)?;
        // YAML gives an alias no properties: `!tag *x` and `&y *x` do not
        // load. The target carries its own, so the node's anchor and tag go.
        let old_kind = std::mem::replace(&mut node.kind, YamlNodeKind::Alias(name.clone()));
        let old_anchor = node.anchor.take();
        let old_tag = node.tag.take();

        let alias = slot.get(document_root).ok_or_else(stale_node)?;
        let new_alias = edited_nodes(alias);
        let rebound = first_rebound_alias(document_root, &new_alias, &before);
        let resolves = alias_resolves(document_root, alias);
        let root_file = document_root.span.file_id;

        let node = slot.get_mut(document_root).ok_or_else(stale_node)?;
        if rebound.is_some() || !resolves {
            node.kind = old_kind;
            node.anchor = old_anchor;
            node.tag = old_tag;
        }
        if let Some(rebound) = rebound {
            return Err(rebound_alias_error(
                "making this node an alias",
                &rebound,
                root_file,
                &doc.file_map,
            ));
        }
        if !resolves {
            // An anchor completes only after its content, so an alias inside
            // the anchored node can never mean it: expanding it would re-insert
            // that container forever.
            if anchored_ancestor(document_root, steps, &name) {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "anchor '&{name}' contains the alias that would reference it, which is a \
                     cycle"
                )));
            }
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "no anchor '&{name}' is defined before this node in the document and file it \
                 is written in"
            )));
        }

        node.mark_modified();
        Ok(())
    }

    /// The node's explicit tag (e.g. `!!str`, `!custom`), or `None`.
    #[getter]
    fn tag(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node.tag.as_deref().map(str::to_owned))
    }

    /// The config/custom tag that produced this node (`!secret`, `!env_var`,
    /// `!include*`, or a custom `!mytag`), or `None`. Provenance for a resolved
    /// node, distinct from `tag` (the node's own YAML type tag).
    #[getter]
    fn source_tag(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node.source_tag().map(str::to_owned))
    }

    /// The directive argument that produced this node (the secret name, include
    /// path, or env-var spec), or `None`. With `source_tag`, reconstructs the
    /// directive (e.g. `!secret db_password`).
    #[getter]
    fn source_target(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node.source_target().map(str::to_owned))
    }

    /// Whether this node's value was produced by a `!secret` directive.
    #[getter]
    fn is_secret(&self, py: Python<'_>) -> PyResult<bool> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node.source_tag() == Some("!secret"))
    }

    /// Whether this node's value was produced by an `!env_var` directive.
    #[getter]
    fn is_env_var(&self, py: Python<'_>) -> PyResult<bool> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node.source_tag() == Some("!env_var"))
    }

    /// Whether this node's value was produced by any `!include` directive.
    #[getter]
    fn is_include(&self, py: Python<'_>) -> PyResult<bool> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(crate::roundtrip::ast::is_include_tag(node.source_tag()))
    }

    /// Whether this node is an alias (`*name`).
    #[getter]
    fn is_alias(&self, py: Python<'_>) -> PyResult<bool> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(matches!(node.kind, YamlNodeKind::Alias(_)))
    }

    /// For an alias, the `YAMLRocksNode` of the anchor definition it points at; `None`
    /// for any non-alias node (or an alias whose anchor is undefined).
    #[getter]
    fn target(&self, py: Python<'_>) -> PyResult<Option<Py<YAMLRocksNode>>> {
        let doc = read_document(self.root.bind(py))?;
        let split = split_document(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        split.node().ok_or_else(stale_node)?;
        if let Some(inner) =
            alias_target_path(split.document, split.inner, doc.reading_at(&self.path))
        {
            return Ok(Some(Py::new(
                py,
                YAMLRocksNode {
                    root: self.root.clone_ref(py),
                    path: split.path_to(inner),
                },
            )?));
        }
        Ok(None)
    }

    /// If this node defines an anchor (`&name`), the alias `YAMLRocksNode`s that
    /// reference it, in document order. Empty for a node with no anchor.
    #[getter]
    fn aliases(&self, py: Python<'_>) -> PyResult<Vec<Py<YAMLRocksNode>>> {
        let doc = read_document(self.root.bind(py))?;
        let split = split_document(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        let node = split.node().ok_or_else(stale_node)?;
        let paths = match split.document.first() {
            Some(root) => alias_paths_of(root, node, doc.reading_at(&self.path)),
            None => Vec::new(),
        };
        paths
            .into_iter()
            .map(|inner| {
                Py::new(
                    py,
                    YAMLRocksNode {
                        root: self.root.clone_ref(py),
                        path: split.path_to(inner),
                    },
                )
            })
            .collect()
    }

    /// Replace an alias (`*name`) with an independent deep copy of the anchor it
    /// points at, returning the new `YAMLRocksNode`. The copy carries the anchored node's
    /// styles and comments but no anchor of its own, and any aliases inside it
    /// are expanded, so editing it no longer affects the original. Raises if
    /// this node is not an alias.
    fn detach(&self, py: Python<'_>) -> PyResult<Py<YAMLRocksNode>> {
        let mut doc = write_document(self.root.bind(py))?;
        let (document, node) =
            resolve_in_document(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        let name = match &node.kind {
            YamlNodeKind::Alias(name) => name.clone(),
            _ => {
                return Err(pyo3::exceptions::PyTypeError::new_err(
                    "detach() is only valid on an alias node",
                ));
            }
        };
        // The alias refers to an anchor of its own document.
        let refs = AnchorIndex::build(document);
        let target = refs.target(node).ok_or_else(|| {
            pyo3::exceptions::PyKeyError::new_err(format!("alias *{name} has no anchor to detach"))
        })?;
        let mut clone = detached_clone(target, &refs);
        // The copy is written where the alias is, whichever file the
        // definition came from: an anchor set on it, or an alias made inside
        // it, belongs to that file.
        place_in_file(&mut clone, node.span.file_id);
        clone.mark_modified();
        let slot = resolve_path_mut(&mut doc.nodes, &self.path).ok_or_else(stale_node)?;
        *slot = clone;
        Py::new(
            py,
            YAMLRocksNode {
                root: self.root.clone_ref(py),
                path: self.path.clone(),
            },
        )
    }

    /// Index into a child by mapping key or sequence index, returning its
    /// `YAMLRocksNode`. Indexing an alias transparently follows it to the anchor it
    /// points at, so the child is a live handle into the shared definition.
    /// Scalars have no children, so indexing one raises.
    fn __getitem__(&self, py: Python<'_>, key: &Bound<'_, PyAny>) -> PyResult<Py<YAMLRocksNode>> {
        let root = self.root.bind(py);
        let mut path = {
            let doc = read_document(root)?;
            alias_followed_path(&doc.nodes, &self.path, doc.reading_at(&self.path))
        };

        // The child is found the way `[]` on a view finds it, any Python code
        // of the key's running with no borrow held.
        let (doc, step) = find_step(py, root, &path, key, stale_node)?;
        let node = resolve_path(&doc.nodes, &path).ok_or_else(stale_node)?;
        // A key step is only made for an entry the lookup found, so only an
        // index still has to be checked against the sequence's length.
        let found = step.filter(|step| match step {
            PathSeg::Index(_) => child_ref(node, step).is_some(),
            _ => true,
        });
        let Some(step) = found else {
            let in_sequence = matches!(node.kind, YamlNodeKind::Sequence(_));
            drop(doc);
            return Err(missing_child(in_sequence, key));
        };
        drop(doc);

        path.push(step);
        Py::new(
            py,
            YAMLRocksNode {
                root: self.root.clone_ref(py),
                path,
            },
        )
    }

    fn __contains__(&self, py: Python<'_>, key: &Bound<'_, PyAny>) -> PyResult<bool> {
        let root = self.root.bind(py);
        let base = {
            let doc = read_document(root)?;
            alias_followed_path(&doc.nodes, &self.path, doc.reading_at(&self.path))
        };
        contains_child(py, root, &base, key, stale_node)
    }

    fn __repr__(&self, py: Python<'_>) -> String {
        format!(
            "YAMLRocksNode({})",
            describe_target(self.root.bind(py), &self.path)
        )
    }
}

/// Error for a `YAMLRocksNode` whose target no longer exists.
fn stale_node() -> PyErr {
    pyo3::exceptions::PyKeyError::new_err("stale node")
}

/// Error for a `YAMLRocksDocumentView` whose target no longer exists.
fn stale_view() -> PyErr {
    pyo3::exceptions::PyKeyError::new_err("stale view")
}

/// The path to index below for a cursor at `path`: the anchor an alias there
/// points at, looked up in the alias's own document, or `path` itself for
/// anything that is not an alias with a defined anchor.
fn alias_followed_path(roots: &[YamlNode], path: &[PathSeg], reading: Reading) -> Vec<PathSeg> {
    split_document(roots, path)
        .and_then(|split| {
            let inner = alias_target_path(split.document, split.inner, reading)?;
            Some(split.path_to(inner))
        })
        .unwrap_or_else(|| path.to_vec())
}

/// The presentation-style name reported by `YAMLRocksNode.style`.
pub(crate) fn node_style_name(node: &YamlNode) -> &'static str {
    match &node.kind {
        YamlNodeKind::Scalar(_, style) => style.name(),
        YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_) => match node.style {
            NodeStyle::Block => "block",
            NodeStyle::Flow => "flow",
        },
        YamlNodeKind::Alias(_) => "alias",
        YamlNodeKind::Null => "null",
    }
}

/// The `comment_before` text stored on `node` for the part `scope` addresses,
/// or `None`. The single definition shared by the cursor and the tree snapshot.
pub(crate) fn head_comment_text(node: &YamlNode, scope: HeadScope) -> Option<String> {
    let lines: Vec<String> = match scope {
        HeadScope::All => node
            .comments
            .head
            .iter()
            .map(|comment| comment.text.to_string())
            .collect(),
        HeadScope::AboveDash => node
            .comments
            .head_above_introducer()
            .map(str::to_owned)
            .collect(),
        HeadScope::BelowDash => node
            .comments
            .head_below_introducer()
            .map(str::to_owned)
            .collect(),
    };
    join_comment_lines(&lines)
}

/// Join stored comment lines (text without `#`) for return to Python.
fn join_comment_lines(lines: &[String]) -> Option<String> {
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

/// The line breaks only a YAML 1.1 reader honors (NEL, LS, PS). This library
/// does not break lines on them, but PyYAML does, so one inside a comment would
/// end it there and turn the rest of the text into document content.
const YAML_11_LINE_BREAKS: [char; 3] = ['\u{85}', '\u{2028}', '\u{2029}'];

/// Validate a user-supplied inline comment. It must stay on one line: a line
/// break would end the comment and emit the rest as document content (`k: v #
/// a\nnot: comment` adds a `not` key), so any break is a `ValueError`.
pub(crate) fn inline_comment_text(text: Option<String>) -> PyResult<Option<String>> {
    let has_break = text
        .as_deref()
        .is_some_and(|text| text.contains(['\n', '\r']) || text.contains(YAML_11_LINE_BREAKS));
    if has_break {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "an inline comment cannot contain a line break; use comment_before or \
             comment_after for a multi-line comment",
        ));
    }
    Ok(text)
}

/// Split a user-supplied comment string into stored lines, one per line. Every
/// YAML line break separates lines (`\r\n`, a lone `\r`, and `\n`), so none can
/// survive inside a line and turn the rest of it into document content. The
/// YAML 1.1-only breaks are rejected rather than guessed at.
pub(crate) fn split_comment_lines(text: Option<String>) -> PyResult<Vec<String>> {
    let Some(text) = text else {
        return Ok(Vec::new());
    };

    if text.contains(YAML_11_LINE_BREAKS) {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "a comment cannot contain NEL, LS, or PS line breaks; use \\n to \
             separate comment lines",
        ));
    }
    Ok(text
        .replace("\r\n", "\n")
        .split(['\n', '\r'])
        .map(str::to_owned)
        .collect())
}

/// Whether the emitter renders a node's foot comment in place: only after a
/// non-empty block mapping or sequence (an empty or flow collection emits inline
/// with no foot position). The document root is handled separately by its caller,
/// since its foot renders for any node kind.
pub(crate) fn renders_foot(node: &YamlNode) -> bool {
    if node.style != NodeStyle::Block {
        return false;
    }
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => !pairs.is_empty(),
        YamlNodeKind::Sequence(items) => !items.is_empty(),
        _ => false,
    }
}

// -- Path navigation --

/// Resolve the node that owns the *head* (before) comment for `path`.
///
/// The emitter renders a head comment above a node, but where it is *stored*
/// depends on position: for a mapping value the comment above its key normally
/// lives on the key node, except the very first key of a mapping, whose leading
/// comment the composer attaches to the enclosing mapping (which is rendered
/// just above that first key). This returns whichever node actually holds it, so
/// `comment_before` reads and writes the same place the emitter renders.
/// Which part of a node's head comments a `comment_before` cursor addresses.
///
/// A sequence item's head block can straddle its `-`: comments above the dash
/// precede the whole entry, while comments below a dash comment (`- # note`) sit
/// inside it, directly above its first key. The two are stored together, so the
/// cursor decides which of them it means.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeadScope {
    /// The whole block: a mapping's leading comments, a key node's own, or the
    /// document root's. Nothing divides these.
    All,
    /// The comments above a sequence item's `-`.
    AboveDash,
    /// The comments below that dash's own comment, which are the ones directly
    /// above the first key inside the item.
    BelowDash,
}

/// Resolve the node holding this cursor's "before" comments, and which part of
/// them the cursor addresses.
///
/// Returning both together is deliberate: deciding the scope separately means a
/// second copy of this walk, and the two then disagree about which node a path
/// reached.
fn resolve_head<'a>(roots: &'a [YamlNode], path: &[PathSeg]) -> Option<(&'a YamlNode, HeadScope)> {
    let split = split_document(roots, path)?;
    let root = split.document.first()?;
    match split.inner.split_last() {
        None => Some((root, HeadScope::All)),
        Some((PathSeg::Key(step), parent)) => {
            let parent_node = descend(root, parent)?;
            let YamlNodeKind::Mapping(pairs) = &parent_node.kind else {
                return None;
            };
            // The entry the step lands on (see [`child_ref`]). The first
            // pair's head comment lives on the mapping node (nothing sits
            // above the first key); any later pair carries its own.
            let idx = step.position(pairs)?;
            if idx == 0 {
                Some((parent_node, head_scope_of_parent(parent, parent_node)))
            } else {
                Some((&pairs[idx].0, HeadScope::All))
            }
        }
        // A sequence element holds its own head comment, and owns the block
        // above its dash; a key node holds its own with nothing to divide.
        Some((PathSeg::Index(_), _)) => {
            descend(root, split.inner).map(|node| (node, head_scope_of_item(node)))
        }
        Some((PathSeg::KeyNode(_), _)) => {
            descend(root, split.inner).map(|node| (node, HeadScope::All))
        }
        // A document is only ever selected by the first step, never below it.
        Some((PathSeg::Document { .. }, _)) => None,
    }
}

/// The scope for a first-key cursor, whose head comments live on the mapping
/// itself. When that mapping is a sequence item whose dash carries a comment,
/// they are the lines below that comment; with no dash comment there is nothing
/// dividing the block, and the whole of it sits above the key.
fn head_scope_of_parent(parent: &[PathSeg], parent_node: &YamlNode) -> HeadScope {
    head_scope_of_first_key(
        parent_node,
        matches!(parent.last(), Some(PathSeg::Index(_))),
    )
}

/// The scope for a mapping's first key, given whether that mapping is itself a
/// sequence item. Shared by the path-based cursor and the tree snapshot, which
/// knows the parent while it walks.
pub(crate) fn head_scope_of_first_key(mapping: &YamlNode, is_sequence_item: bool) -> HeadScope {
    if is_sequence_item && mapping.comments.inline_before_value {
        HeadScope::BelowDash
    } else {
        HeadScope::All
    }
}

/// The scope for a cursor addressing a sequence item itself. Without a comment
/// on its dash there is no dividing line, so the item owns its whole block.
pub(crate) fn head_scope_of_item(item: &YamlNode) -> HeadScope {
    if item.comments.inline_before_value {
        HeadScope::AboveDash
    } else {
        HeadScope::All
    }
}

/// Mutable counterpart to [`resolve_head`], reporting the same scope.
fn resolve_head_mut<'a>(
    roots: &'a mut [YamlNode],
    path: &[PathSeg],
) -> Option<(&'a mut YamlNode, HeadScope)> {
    let (root, inner) = split_document_mut(roots, path)?;
    match inner.split_last() {
        None => Some((root, HeadScope::All)),
        Some((PathSeg::Key(step), parent)) => {
            let parent_node = descend_mut(root, parent)?;
            // Mirror [`resolve_head`]: the entry the step lands on, and the
            // first pair's head comment lives on the mapping node.
            let idx = match &parent_node.kind {
                YamlNodeKind::Mapping(pairs) => step.position(pairs),
                _ => return None,
            }?;
            if idx == 0 {
                let scope = head_scope_of_parent(parent, parent_node);
                Some((parent_node, scope))
            } else if let YamlNodeKind::Mapping(pairs) = &mut parent_node.kind {
                Some((&mut pairs[idx].0, HeadScope::All))
            } else {
                None
            }
        }
        Some((PathSeg::Index(_), _)) => descend_mut(root, inner).map(|node| {
            let scope = head_scope_of_item(node);
            (node, scope)
        }),
        Some((PathSeg::KeyNode(_), _)) => {
            descend_mut(root, inner).map(|node| (node, HeadScope::All))
        }
        Some((PathSeg::Document { .. }, _)) => None,
    }
}

/// Which of `documents` roots a path addresses, and how many of its leading
/// steps select that root.
///
/// This is the one place that decides how a path starts. A single-document
/// object is that document, so its paths start inside it. An object holding
/// several documents is a list of them, so its paths start with the
/// [`PathSeg::Document`] that picks one, taken while the object held exactly
/// that many. A path of any other shape was taken before a document was
/// deleted; it addresses nothing, because the steps after it would now be
/// read inside a different document.
fn document_index(documents: usize, path: &[PathSeg]) -> Option<(usize, usize)> {
    match path.first() {
        Some(&PathSeg::Document {
            index,
            documents: taken_from,
        }) => (documents > 1 && taken_from == documents && index < documents).then_some((index, 1)),
        _ => (documents == 1).then_some((0, 0)),
    }
}

/// The leading steps of a path into the document at `index` of an object
/// holding `documents` roots: nothing for a single document, otherwise the
/// [`PathSeg::Document`] step that selects it. The inverse of [`document_index`].
fn document_prefix(documents: usize, index: usize) -> Vec<PathSeg> {
    if documents > 1 {
        vec![PathSeg::Document { index, documents }]
    } else {
        Vec::new()
    }
}

/// A path split at the document it addresses.
struct DocumentPath<'a, 'p> {
    /// The addressed document's root, as the one-root slice that the anchor
    /// helpers take: anchors and aliases never cross a document boundary.
    document: &'a [YamlNode],
    /// The steps that select the document (empty for a single document).
    prefix: &'p [PathSeg],
    /// The steps below the document's root.
    inner: &'p [PathSeg],
}

impl<'a> DocumentPath<'a, '_> {
    /// The full path to a node at `inner` steps below this document's root.
    fn path_to(&self, inner: Vec<PathSeg>) -> Vec<PathSeg> {
        let mut path = self.prefix.to_vec();
        path.extend(inner);
        path
    }

    /// The node this path addresses, if it still exists.
    fn node(&self) -> Option<&'a YamlNode> {
        descend(self.document.first()?, self.inner)
    }
}

/// A 1.1 schema one of the files an include directive read reads under on
/// its own, if any does: under its own `%YAML` directive, or under
/// `options_schema` without one. A file the content may come from counts,
/// every one along a chain of includes and every document of a directory.
fn included_yaml_11_schema(source: &IncludeSource, options_schema: Schema) -> Option<Schema> {
    let own = |directives: &[String]| {
        Some(options_schema.for_document(declared_version(directives)))
            .filter(|schema| schema.is_yaml_11())
    };

    match source.included.as_deref() {
        Some(Included::File(stream)) => own(&stream.directives).or_else(|| {
            stream
                .root_directive
                .as_ref()
                .and_then(|inner| included_yaml_11_schema(inner, options_schema))
        }),
        Some(Included::Directory(directory)) => directory
            .members
            .iter()
            .flat_map(|member| &member.documents)
            .find_map(|document| {
                own(&document.stream.directives).or_else(|| match &document.layout {
                    DocumentLayout::Merged { shell, .. } => shell
                        .source
                        .as_ref()
                        .and_then(|inner| included_yaml_11_schema(inner, options_schema)),
                    _ => None,
                })
            }),
        // A plain include keeps nothing of its file's stream: no directive.
        None if source.target_file_id.is_some() => own(&[]),
        None => None,
    }
}

/// Split `path` at the document of `roots` it addresses (see [`document_index`]).
fn split_document<'a, 'p>(
    roots: &'a [YamlNode],
    path: &'p [PathSeg],
) -> Option<DocumentPath<'a, 'p>> {
    let (index, selecting) = document_index(roots.len(), path)?;
    let (prefix, inner) = path.split_at(selecting);
    Some(DocumentPath {
        document: std::slice::from_ref(roots.get(index)?),
        prefix,
        inner,
    })
}

/// Mutable counterpart to [`split_document`]: the addressed document's root and
/// the steps below it.
fn split_document_mut<'a, 'p>(
    roots: &'a mut [YamlNode],
    path: &'p [PathSeg],
) -> Option<(&'a mut YamlNode, &'p [PathSeg])> {
    let (index, selecting) = document_index(roots.len(), path)?;
    Some((roots.get_mut(index)?, &path[selecting..]))
}

/// The node a path addresses, together with the one-root slice of the document
/// it sits in (for the anchor map that resolves its aliases).
fn resolve_in_document<'a>(
    roots: &'a [YamlNode],
    path: &[PathSeg],
) -> Option<(&'a [YamlNode], &'a YamlNode)> {
    let split = split_document(roots, path)?;
    Some((split.document, split.node()?))
}

pub(crate) fn resolve_path<'a>(roots: &'a [YamlNode], path: &[PathSeg]) -> Option<&'a YamlNode> {
    resolve_in_document(roots, path).map(|(_, node)| node)
}

fn resolve_path_mut<'a>(roots: &'a mut [YamlNode], path: &[PathSeg]) -> Option<&'a mut YamlNode> {
    let (root, inner) = split_document_mut(roots, path)?;
    descend_mut(root, inner)
}

/// Follow `steps` down from `node`.
fn descend<'a>(node: &'a YamlNode, steps: &[PathSeg]) -> Option<&'a YamlNode> {
    steps.iter().try_fold(node, child_ref)
}

/// Whether the node at `steps` below `document_root`, or one of the nodes
/// holding it, carries the anchor `name` in the file the node is written in:
/// an alias there of `name` would be inside what it refers to.
fn anchored_ancestor(document_root: &YamlNode, steps: &[PathSeg], name: &str) -> bool {
    let Some(node) = descend(document_root, steps) else {
        return false;
    };
    let file_id = node.span.file_id;

    (0..=steps.len()).any(|depth| {
        descend(document_root, &steps[..depth]).is_some_and(|ancestor| {
            // The anchor on an include directive is written where the
            // directive is, not in the file its content comes from.
            ancestor.source.is_none()
                && ancestor.span.file_id == file_id
                && ancestor.anchor.as_deref() == Some(name)
        })
    })
}

/// Where the node at some steps below a document root sits, pinned down
/// before an edit that changes the node itself. A mapping key is found by the
/// value it reads as, which turning it into an alias takes away, so a key is
/// pinned by its position in the mapping instead. Everything above the node
/// stays as it is.
struct PinnedSlot<'s> {
    /// The steps to the collection holding the node.
    parent: &'s [PathSeg],
    /// How the node is found in that collection.
    last: PinnedStep<'s>,
}

/// The last step of a [`PinnedSlot`].
enum PinnedStep<'s> {
    /// The node is the document root itself.
    Root,
    /// A step that does not depend on the node's own content.
    Step(&'s PathSeg),
    /// The key of the mapping pair at this position.
    Key(usize),
}

impl<'s> PinnedSlot<'s> {
    /// Pin down the node at `steps` below `root`, or `None` when the path
    /// does not lead anywhere.
    fn of(root: &YamlNode, steps: &'s [PathSeg]) -> Option<Self> {
        let Some((last, parent)) = steps.split_last() else {
            return Some(Self {
                parent: steps,
                last: PinnedStep::Root,
            });
        };

        let last = match last {
            PathSeg::KeyNode(step) => {
                let YamlNodeKind::Mapping(pairs) = &descend(root, parent)?.kind else {
                    return None;
                };
                PinnedStep::Key(step.position(pairs)?)
            }
            step => PinnedStep::Step(step),
        };
        Some(Self { parent, last })
    }

    /// The pinned node in `root`.
    fn get<'a>(&self, root: &'a YamlNode) -> Option<&'a YamlNode> {
        let parent = descend(root, self.parent)?;
        match self.last {
            PinnedStep::Root => Some(parent),
            PinnedStep::Step(step) => child_ref(parent, step),
            PinnedStep::Key(position) => match &parent.kind {
                YamlNodeKind::Mapping(pairs) => pairs.get(position).map(|(key, _)| key),
                _ => None,
            },
        }
    }

    /// Mutable counterpart to [`PinnedSlot::get`].
    fn get_mut<'a>(&self, root: &'a mut YamlNode) -> Option<&'a mut YamlNode> {
        let parent = descend_mut(root, self.parent)?;
        match self.last {
            PinnedStep::Root => Some(parent),
            PinnedStep::Step(step) => child_ref_mut(parent, step),
            PinnedStep::Key(position) => match &mut parent.kind {
                YamlNodeKind::Mapping(pairs) => pairs.get_mut(position).map(|(key, _)| key),
                _ => None,
            },
        }
    }
}

/// Mutable counterpart to [`descend`].
fn descend_mut<'a>(node: &'a mut YamlNode, steps: &[PathSeg]) -> Option<&'a mut YamlNode> {
    steps.iter().try_fold(node, child_ref_mut)
}

/// Resolve a single path segment to the child node it addresses: a mapping value
/// by key, a mapping key node by key (for anchor/comment access), or a sequence
/// element by index. Returns `None` when the segment does not apply to `node`
/// (an absent key, an out-of-range index, or a scalar that has no children).
pub(crate) fn child_ref<'a>(node: &'a YamlNode, seg: &PathSeg) -> Option<&'a YamlNode> {
    match (&node.kind, seg) {
        // A step made by a lookup lands on the *last* occurrence of its key.
        // The decoder collapses a duplicate key to its last value (last-wins),
        // so the round-trip cursor points at that same entry, keeping reads,
        // `locate`, and edits aligned with what `loads()` produced. Only the
        // anchor traversal makes a step to an earlier, shadowed occurrence.
        (YamlNodeKind::Mapping(pairs), PathSeg::Key(step)) => {
            step.position(pairs).map(|position| &pairs[position].1)
        }
        (YamlNodeKind::Mapping(pairs), PathSeg::KeyNode(step)) => {
            step.position(pairs).map(|position| &pairs[position].0)
        }
        (YamlNodeKind::Sequence(items), PathSeg::Index(i)) => items.get(*i),
        _ => None,
    }
}

fn child_ref_mut<'a>(node: &'a mut YamlNode, seg: &PathSeg) -> Option<&'a mut YamlNode> {
    match (&mut node.kind, seg) {
        // The same entry as [`child_ref`] finds.
        (YamlNodeKind::Mapping(pairs), PathSeg::Key(step)) => {
            let position = step.position(pairs)?;
            Some(&mut pairs[position].1)
        }
        (YamlNodeKind::Mapping(pairs), PathSeg::KeyNode(step)) => {
            let position = step.position(pairs)?;
            Some(&mut pairs[position].0)
        }
        (YamlNodeKind::Sequence(items), PathSeg::Index(i)) => items.get_mut(*i),
        _ => None,
    }
}

// -- Child access shared by YAMLRocksDocument and YAMLRocksDocumentView --
//
// Reading, writing, or deleting `container[key]` can run Python code: the key's
// `__eq__` while it is compared with the mapping's keys, its `__index__` to
// become a sequence position, and, for a write, whatever converting the value
// runs. That code is free to read or even change this same document, so none of
// it runs while the document is borrowed. An operation reads what it needs under
// a short shared borrow, runs the Python code with no borrow held, and finishes
// under one more borrow. A write checks the document's revision there and
// refuses to touch a tree that was written to in between, because the position
// it found may now hold something else.
//
// A mapping key is matched by its identity: the value it reads as under the
// schema, the key `to_dict()` gives it (see [`super::key`]). So `doc[True]`
// reaches a `yes:` entry under YAML 1.1 (and `doc['yes']` does not), `doc["1"]`
// and `doc[1]` are two different entries, and `doc[None]` is the `~:` one, as
// in the `dict` that `to_dict()` returns. Scalar and null keys are matched this
// way; a collection key is not. On a duplicate key the last occurrence wins,
// the entry `loads()` keeps. Every way in (`[]`, `get()`, `in`, a write, a
// delete, the node cursor) matches through [`KeyLookup`], and the path step it
// takes to the entry is that entry's own [`KeyStep`], so following the path
// later lands on the very entry the lookup found.

/// How a key is matched against the keys of one mapping.
enum KeyLookup<'k> {
    /// A key whose identity is known without running any Python code, matched
    /// in Rust.
    Known(KnownKey<'k>),
    /// Any other key, compared with Python `==` against each scalar or null
    /// key as it reads. Holds each such key's position and value, taken under
    /// the borrow so the comparisons can run after it is released. Building
    /// this costs one Python object per key on every call, which only keys
    /// that are not an exact `str`, `int`, `bool`, `float` or `None` pay.
    Object(Vec<(usize, Py<PyAny>)>),
}

/// A key matched in Rust.
enum KnownKey<'k> {
    /// An exact `str`, by far the most common, borrowed from the Python key.
    Text(&'k str),
    /// An exact `int`, `bool`, `float` or `None`.
    Id(KeyId),
}

impl KnownKey<'_> {
    /// Whether the mapping key `key_node` is this key in a document read
    /// under `reading`.
    fn matches(&self, key_node: &YamlNode, reading: Reading) -> bool {
        match self {
            Self::Text(text) => reads_as_str(key_node, text, reading),
            Self::Id(id) => id.matches(key_node, reading),
        }
    }

    /// The position of the pair of `pairs` this key addresses: the last one
    /// with this key, the one `to_dict()` keeps (see [`lookup_str`] for `"<<"`).
    fn last_in(&self, pairs: &[(YamlNode, YamlNode)], reading: Reading) -> Option<usize> {
        match self {
            Self::Text(text) => lookup_str(pairs, text, reading),
            Self::Id(id) => lookup(pairs, id, reading),
        }
    }

    /// This key as it addresses the pairs of `pairs`: itself, except `"<<"`
    /// in a mapping with no literal `<<` key, which addresses its merge
    /// directives, as [`last_in`](Self::last_in) does.
    fn in_mapping(self, pairs: &[(YamlNode, YamlNode)], reading: Reading) -> Self {
        match self {
            Self::Text(text) if str_addresses_merge(pairs, text, reading) => Self::Id(KeyId::Merge),
            known => known,
        }
    }
}

impl<'k> KeyLookup<'k> {
    /// Prepare to match `key` against `pairs` of a document read under
    /// `reading`. Fails where `to_dict()` would: on a key Python refuses to
    /// build (a decimal integer past `sys.get_int_max_str_digits()`).
    fn new(
        py: Python<'_>,
        key: &'k Bound<'_, PyAny>,
        pairs: &[(YamlNode, YamlNode)],
        reading: Reading,
    ) -> PyResult<Self> {
        if let Some(text) = exact_text(key) {
            return Ok(Self::Known(KnownKey::Text(text)));
        }
        if let Some(id) = exact_key_id(key) {
            return Ok(Self::Known(KnownKey::Id(id)));
        }

        // A merge directive converts to the string `<<` too. Next to a literal
        // `<<` key it is not that key, as an exact `str` finds it (see
        // `lookup_str`), so it is no candidate; without one it is.
        let merges_are_candidates = !has_literal_merge_string(pairs, reading);

        // A scalar key never resolves an alias, so no anchor map is needed.
        let no_anchors = AnchorMap::empty();
        let keys = pairs
            .iter()
            .enumerate()
            // A null key (`~: x`, or the key `doc[None] = x` adds) is matched
            // too, so assigning or deleting it again finds the pair it made.
            .filter(|(_, (key_node, _))| {
                matches!(key_node.kind, YamlNodeKind::Scalar(..) | YamlNodeKind::Null)
                    && (merges_are_candidates || !KeyId::Merge.matches(key_node, reading))
            })
            .map(|(position, (key_node, _))| {
                let value = node_to_python_with(
                    py,
                    key_node,
                    reading.schema,
                    reading.resolve_timestamps,
                    &no_anchors,
                )?;
                Ok((position, value))
            })
            .collect::<PyResult<_>>()?;
        Ok(Self::Object(keys))
    }
}

/// The text of `key` when it is an exact `str`, the one key type matched
/// without calling into Python. A subclass may define its own `__eq__`, and a
/// string with lone surrogates is not valid UTF-8, so both take the general
/// path instead.
fn exact_text<'k>(key: &'k Bound<'_, PyAny>) -> Option<&'k str> {
    key.cast_exact::<PyString>().ok()?.to_str().ok()
}

/// The identity of `key` as a mapping key when it is an exact `int`, `bool`,
/// `float` or `None`, which compare with `==` exactly as their identities do.
/// A NaN equals nothing in Python, not even a NaN key, so it takes the
/// general path, which finds nothing, as a `dict` would.
fn exact_key_id(key: &Bound<'_, PyAny>) -> Option<KeyId> {
    if key.is_none() {
        return Some(KeyId::Null);
    }
    if let Ok(flag) = key.cast_exact::<PyBool>() {
        return Some(KeyId::Int(i64::from(flag.is_true())));
    }
    if let Ok(number) = key.cast_exact::<PyInt>() {
        if let Ok(number) = number.extract::<i64>() {
            return Some(KeyId::Int(number));
        }

        // A big integer key is identified by its hex digits, which Python
        // writes in linear time and at any size. One with more bits than a
        // hex identity covers may equal a long decimal key, which keeps its
        // own digits as identity; the general path compares it with `==`.
        let bits: u64 = number.call_method0("bit_length").ok()?.extract().ok()?;
        if bits > bigint::HEX_IDENTITY_MAX_BITS {
            return None;
        }
        let hex: String = number
            .call_method1("__format__", ("x",))
            .ok()?
            .extract()
            .ok()?;
        return Some(KeyId::BigInt(Identity::Big(hex)));
    }
    if let Ok(number) = key.cast_exact::<PyFloat>() {
        let number = number.value();
        return (!number.is_nan()).then(|| KeyId::of_float(number));
    }
    None
}

/// Whether turning `key` into a sequence position ([`index_from_key`]) runs
/// no Python code of its own, as for an exact `str` or `int`.
fn converts_without_python(key: &Bound<'_, PyAny>) -> bool {
    key.is_exact_instance_of::<PyString>() || key.is_exact_instance_of::<PyInt>()
}

/// The error for a key that cannot be a mapping key, worded as `dict` words it.
fn unhashable_key(key: &Bound<'_, PyAny>) -> PyErr {
    let name = key
        .get_type()
        .name()
        .map_or_else(|_| "object".to_owned(), |name| name.to_string());
    pyo3::exceptions::PyTypeError::new_err(format!("unhashable type: '{name}'"))
}

/// The position of the last key in `keys` that `== key`, running each
/// comparison once, last key first, until one matches. A comparison that
/// raises is raised: treating it as "no match" would let a write add a second
/// copy of a key that is already there.
fn last_equal(
    py: Python<'_>,
    keys: &[(usize, Py<PyAny>)],
    key: &Bound<'_, PyAny>,
) -> PyResult<Option<usize>> {
    for (position, candidate) in keys.iter().rev() {
        if candidate.bind(py).eq(key)? {
            return Ok(Some(*position));
        }
    }
    Ok(None)
}

/// The positions of every key in `keys` that `== key`, in order. A comparison
/// that raises is raised, before anything is removed.
fn all_equal(
    py: Python<'_>,
    keys: &[(usize, Py<PyAny>)],
    key: &Bound<'_, PyAny>,
) -> PyResult<Vec<usize>> {
    let mut positions = Vec::new();
    for (position, candidate) in keys {
        if candidate.bind(py).eq(key)? {
            positions.push(*position);
        }
    }
    Ok(positions)
}

/// The step from a mapping to the value of its pair at `position`, for a
/// position Python `==` picked.
fn key_step(pairs: &[(YamlNode, YamlNode)], position: usize, reading: Reading) -> Option<PathSeg> {
    KeyStep::of(&pairs.get(position)?.0, reading).map(PathSeg::Key)
}

/// The step from a mapping to the value of the last pair `known` matches, the
/// one `to_dict()` keeps.
fn last_key_step(
    known: &KnownKey<'_>,
    pairs: &[(YamlNode, YamlNode)],
    reading: Reading,
) -> Option<PathSeg> {
    let position = known.last_in(pairs, reading)?;
    KeyStep::of(&pairs[position].0, reading).map(PathSeg::Key)
}

/// Why a lookup returned nothing.
enum LookupFailure {
    /// The key is not there, or cannot be a key at all. `get()` returns its
    /// default for this, as `dict.get` does.
    Missing(PyErr),
    /// The lookup itself failed: comparing the key raised, or the document was
    /// in use or changed meanwhile. `get()` raises this too, since a default
    /// would pass off "could not look" as "not there".
    Failed(PyErr),
}

impl From<PyErr> for LookupFailure {
    fn from(err: PyErr) -> Self {
        Self::Failed(err)
    }
}

impl From<LookupFailure> for PyErr {
    fn from(failure: LookupFailure) -> Self {
        match failure {
            LookupFailure::Missing(err) | LookupFailure::Failed(err) => err,
        }
    }
}

impl LookupFailure {
    /// What `get()` returns for this failure: `default` for a missing key, the
    /// error itself for a lookup that failed.
    fn or_default(self, py: Python<'_>, default: Option<Py<PyAny>>) -> PyResult<Py<PyAny>> {
        match self {
            Self::Missing(_) => Ok(default.unwrap_or_else(|| py.None())),
            Self::Failed(err) => Err(err),
        }
    }
}

/// Find the step from the container at `path` of `root` to its child `key`:
/// the matching entry of a mapping, the item at an index of a sequence.
/// Returns the step (`None` when there is no such child) with the document
/// borrowed again, unchanged since the step was found, to follow it in.
fn find_step<'py>(
    py: Python<'_>,
    root: &Bound<'py, YAMLRocksDocument>,
    path: &[PathSeg],
    key: &Bound<'_, PyAny>,
    stale: fn() -> PyErr,
) -> Result<(PyRef<'py, YAMLRocksDocument>, Option<PathSeg>), LookupFailure> {
    // A stale handle is a failed lookup, not a miss: the container itself can
    // no longer be read, so `get()` raises the same error `[]` does.
    let doc = read_document(root)?;
    let node = resolve_path(&doc.nodes, path).ok_or_else(stale)?;
    let reading = doc.reading_at(path);

    match &node.kind {
        YamlNodeKind::Mapping(pairs) => match KeyLookup::new(py, key, pairs, reading)? {
            KeyLookup::Known(known) => {
                let step = last_key_step(&known, pairs, reading);
                Ok((doc, step))
            }
            KeyLookup::Object(keys) => {
                let revision = doc.revision;
                drop(doc);
                let position = last_equal(py, &keys, key)?;

                // The position is only meaningful in the tree it was found in.
                let doc = read_unchanged(root, revision)?;
                let step =
                    position.and_then(|position| match &resolve_path(&doc.nodes, path)?.kind {
                        YamlNodeKind::Mapping(pairs) => key_step(pairs, position, reading),
                        _ => None,
                    });
                Ok((doc, step))
            }
        },
        _ if converts_without_python(key) => {
            let step = index_from_key(key)?.map(PathSeg::Index);
            Ok((doc, step))
        }
        _ => {
            // The key's `__index__` runs with no borrow held. The position it
            // gives is only meaningful in the tree it was taken for, so a
            // write in between fails the read rather than hitting a shifted
            // item.
            let revision = doc.revision;
            drop(doc);
            let step = index_from_key(key)?.map(PathSeg::Index);
            Ok((read_unchanged(root, revision)?, step))
        }
    }
}

/// Read `container[key]` for the container at `path` of `root`: a scalar
/// resolves to plain Python, a mapping or sequence to a [`YAMLRocksDocumentView`]
/// one step further down.
fn get_child(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    key: &Bound<'_, PyAny>,
    stale: fn() -> PyErr,
) -> Result<Py<PyAny>, LookupFailure> {
    let (doc, step) = find_step(py, root, path, key, stale)?;

    let (document, node) = resolve_in_document(&doc.nodes, path).ok_or_else(stale)?;
    let found = step.and_then(|step| Some((child_ref(node, &step)?, step)));
    let Some((child, step)) = found else {
        let in_sequence = matches!(node.kind, YamlNodeKind::Sequence(_));
        drop(doc);
        return Err(LookupFailure::Missing(missing_child(in_sequence, key)));
    };

    let anchors = build_anchor_map(document);
    let mut child_path = path.to_vec();
    child_path.push(step);
    Ok(wrap_node(
        py,
        root,
        child_path,
        child,
        &anchors,
        doc.schema_at(path),
        doc.resolve_timestamps,
    )?)
}

/// `key in container` for the container at `path` of `root`: whether a
/// mapping has an entry with that key, with the same match `[]` makes. A
/// sequence holds values, not keys, so nothing is "in" it by position.
fn contains_child(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    key: &Bound<'_, PyAny>,
    stale: fn() -> PyErr,
) -> PyResult<bool> {
    let doc = read_document(root)?;
    let node = resolve_path(&doc.nodes, path).ok_or_else(stale)?;
    let YamlNodeKind::Mapping(pairs) = &node.kind else {
        return Ok(false);
    };

    let reading = doc.reading_at(path);
    match KeyLookup::new(py, key, pairs, reading)? {
        KeyLookup::Known(known) => Ok(known.last_in(pairs, reading).is_some()),
        KeyLookup::Object(keys) => {
            let revision = doc.revision;
            drop(doc);
            let found = last_equal(py, &keys, key)?.is_some();

            // A key's `__eq__` can edit the document; an answer about a tree
            // that no longer exists is an error, as it is for `[]`.
            read_unchanged(root, revision)?;
            Ok(found)
        }
    }
}

/// Wrap a node for return to Python: scalars as plain values, containers as
/// live [`YAMLRocksDocumentView`] proxies.
fn wrap_node(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: Vec<PathSeg>,
    node: &YamlNode,
    anchors: &AnchorMap<'_>,
    schema: Schema,
    resolve_timestamps: bool,
) -> PyResult<Py<PyAny>> {
    match &node.kind {
        YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_) => {
            let view = YAMLRocksDocumentView {
                root: root.clone().unbind(),
                path,
            };
            Ok(Py::new(py, view)?.into_any())
        }
        // An alias cannot resolve to a live view: it has no path of its own, so
        // we follow it to its anchor and return a plain snapshot instead.
        YamlNodeKind::Alias(_) => match anchors.resolve(node) {
            Some((_, target)) => {
                wrap_node(py, root, path, target, anchors, schema, resolve_timestamps)
            }
            None => Ok(py.None()),
        },
        _ => node_to_python_with(py, node, schema, resolve_timestamps, anchors),
    }
}

/// What a write or delete of `container[key]` found under its first, shared
/// borrow: the document's settings and revision, and what the container is.
struct Inspection<'k> {
    revision: u64,
    target: ScalarTarget,
    reading: Reading,
    container: Container<'k>,
}

/// The container a write or delete addresses.
enum Container<'k> {
    Mapping(KeyLookup<'k>),
    Sequence {
        len: usize,
    },
    /// A scalar, null, or alias: nothing to write into or delete from.
    Leaf,
}

/// Take the first, shared look at the container at `path` of `root`. Runs no
/// Python code of the caller's.
fn inspect<'k>(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    key: &'k Bound<'_, PyAny>,
    stale: fn() -> PyErr,
) -> PyResult<Inspection<'k>> {
    let doc = read_document(root)?;
    let node = resolve_path(&doc.nodes, path).ok_or_else(stale)?;
    let reading = doc.reading_at(path);
    let container = match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            Container::Mapping(KeyLookup::new(py, key, pairs, reading)?)
        }
        YamlNodeKind::Sequence(items) => Container::Sequence { len: items.len() },
        _ => Container::Leaf,
    };
    Ok(Inspection {
        revision: doc.revision,
        target: doc.scalar_target_at(path),
        reading,
        container,
    })
}

/// The key node for a new pair keyed by `key`. A key that converts into a
/// collection (a `list`, a `dict`) is refused, as a `dict` refuses it: no
/// lookup matches a collection key, so the pair could be written but never
/// read, replaced or deleted again. Decided by what the key converts to, so
/// the key's own `__hash__` is never called, as on every other path.
fn new_key_node(
    py: Python<'_>,
    key: &Bound<'_, PyAny>,
    target: ScalarTarget,
) -> PyResult<YamlNode> {
    // A list or dict is refused before its contents are converted, so a
    // self-containing one raises the same `TypeError` and not the
    // converter's nesting limit.
    if key.is_instance_of::<PyList>() || key.is_instance_of::<PyDict>() {
        return Err(unhashable_key(key));
    }

    let node = python_to_node(py, key, target)?;
    if matches!(
        node.kind,
        YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_)
    ) {
        return Err(unhashable_key(key));
    }
    Ok(node)
}

/// Where a write into a mapping lands.
enum MappingSlot<'k> {
    /// A key matched in Rust, still to be matched under the write borrow, and
    /// the key node a new pair gets when it is not there.
    Known(KnownKey<'k>, Box<YamlNode>),
    /// The value of the existing pair at this position.
    Replace(usize),
    /// A new pair with this key node.
    Add(Box<YamlNode>),
}

/// Replace the value of the pair at `position` of the mapping `steps` below
/// `document_root` addresses, which the caller found in this same tree.
fn replace_entry(
    document_root: &mut YamlNode,
    files: &[PathBuf],
    steps: &[PathSeg],
    position: usize,
    new_val: YamlNode,
    stale: fn() -> PyErr,
) -> PyResult<()> {
    replace_in_document(
        document_root,
        files,
        new_val,
        stale,
        |root| match &mut descend_mut(root, steps)?.kind {
            YamlNodeKind::Mapping(pairs) => pairs.get_mut(position).map(|(_, value)| value),
            _ => None,
        },
    )
}

/// Replace the node `locate` finds below `document_root` with `new_val`,
/// keeping its position's metadata (see [`replace_keeping_metadata`]).
///
/// The old value takes the anchors written inside it along. When an alias
/// still refers to one of them, the document would emit a `*name` with no
/// `&name` and no longer load, or the alias would fall back to an earlier
/// `&name` and read another value. So the replacement is undone and refused,
/// as a delete is. The old value's own anchor stays on the position and is
/// not at risk.
///
/// Only an old value with an anchor below its own position pays for the
/// document-wide check; replacing a scalar costs one look at its kind.
/// `locate` runs once more on that rare path, and again to undo.
fn replace_in_document(
    document_root: &mut YamlNode,
    files: &[PathBuf],
    new_val: YamlNode,
    stale: fn() -> PyErr,
    locate: impl for<'a> Fn(&'a mut YamlNode) -> Option<&'a mut YamlNode>,
) -> PyResult<()> {
    let target = locate(document_root).ok_or_else(stale)?;
    if !holds_nested_anchor(target) {
        replace_keeping_metadata(target, new_val);
        return Ok(());
    }

    // The old value's aliases and anchors go with it, and the new value's
    // are new, so each walk leaves out what is in the value at the position
    // (see [`first_rebound_alias`]): only the aliases around it are compared.
    // The position's own anchor stays, so it is not part of the edit.
    let replaced = edited_below(target);
    let before = alias_bindings(document_root, &replaced);
    let target = locate(document_root).ok_or_else(stale)?;
    let old = target.clone();
    replace_keeping_metadata(target, new_val);

    let target = locate(document_root).ok_or_else(stale)?;
    let replacing = edited_below(target);
    let Some(rebound) = first_rebound_alias(document_root, &replacing, &before) else {
        return Ok(());
    };
    let root_file = document_root.span.file_id;
    *locate(document_root).ok_or_else(stale)? = old;
    Err(rebound_alias_error(
        "replacing this node",
        &rebound,
        root_file,
        files,
    ))
}

/// Whether an anchor is written anywhere below `node` itself.
fn holds_nested_anchor(node: &YamlNode) -> bool {
    // Grow the native stack on demand: the old value is as deep as the input
    // nests. See [`crate::stack`].
    crate::stack::guard(|| match &node.kind {
        YamlNodeKind::Mapping(pairs) => pairs.iter().any(|(key, value)| {
            key.anchor.is_some()
                || value.anchor.is_some()
                || holds_nested_anchor(key)
                || holds_nested_anchor(value)
        }),
        YamlNodeKind::Sequence(items) => items
            .iter()
            .any(|item| item.anchor.is_some() || holds_nested_anchor(item)),
        _ => false,
    })
}

/// Write `container[key] = value` for the container at `path` of `root`.
///
/// The key and value are converted, each exactly once, with no borrow held.
/// The write then happens under one write borrow that first checks the
/// document's revision, so the slot found earlier is still the same slot.
fn set_child(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    key: &Bound<'_, PyAny>,
    value: &Bound<'_, PyAny>,
    stale: fn() -> PyErr,
) -> PyResult<()> {
    let Inspection {
        revision,
        target,
        reading,
        container,
    } = inspect(py, root, path, key, stale)?;

    match container {
        Container::Mapping(lookup) => {
            let mut new_val = python_to_node(py, value, target)?;
            let slot = match lookup {
                KeyLookup::Known(known) => {
                    let new_key = match &known {
                        // A string that needs quoting under the schema is
                        // quoted, so the key reads back as the string it is.
                        KnownKey::Text(text) => {
                            assigned_scalar(ResolvedValue::String((*text).to_owned()), target)
                        }
                        KnownKey::Id(_) => python_to_node(py, key, target)?,
                    };
                    MappingSlot::Known(known, Box::new(new_key))
                }
                KeyLookup::Object(keys) => match last_equal(py, &keys, key)? {
                    Some(position) => MappingSlot::Replace(position),
                    // No key matched: add one, building the key node from the
                    // Python key so a non-string key (`doc[True] = ...`) emits
                    // correctly.
                    None => MappingSlot::Add(Box::new(new_key_node(py, key, target)?)),
                },
            };

            let mut guard = write_unchanged(root, revision)?;
            let doc = &mut *guard;
            let (document_root, steps) =
                split_document_mut(&mut doc.nodes, path).ok_or_else(stale)?;
            let container = descend_mut(document_root, steps).ok_or_else(stale)?;
            let YamlNodeKind::Mapping(pairs) = &mut container.kind else {
                return Err(stale());
            };
            match slot {
                MappingSlot::Replace(position) => {
                    place_in_file(&mut new_val, entry_file(container, position));
                    replace_entry(
                        document_root,
                        &doc.file_map,
                        steps,
                        position,
                        new_val,
                        stale,
                    )
                }
                MappingSlot::Add(new_key) => {
                    pairs.push((marked_modified(*new_key), marked_modified(new_val)));
                    note_entry_added(container);
                    place_added_entry_in_file(container);
                    Ok(())
                }
                MappingSlot::Known(known, new_key) => match known.last_in(pairs, reading) {
                    Some(position) => {
                        place_in_file(&mut new_val, entry_file(container, position));
                        replace_entry(
                            document_root,
                            &doc.file_map,
                            steps,
                            position,
                            new_val,
                            stale,
                        )
                    }
                    None => {
                        pairs.push((marked_modified(*new_key), marked_modified(new_val)));
                        note_entry_added(container);
                        place_added_entry_in_file(container);
                        Ok(())
                    }
                },
            }
        }
        Container::Sequence { len } => {
            let index: usize = key.extract()?;
            if index >= len {
                return Err(index_out_of_range());
            }
            let mut new_val = python_to_node(py, value, target)?;

            let mut guard = write_unchanged(root, revision)?;
            let doc = &mut *guard;
            let (document_root, steps) =
                split_document_mut(&mut doc.nodes, path).ok_or_else(stale)?;
            let container = descend_mut(document_root, steps).ok_or_else(stale)?;
            place_in_file(&mut new_val, entry_file(container, index));
            replace_in_document(document_root, &doc.file_map, new_val, stale, |root| {
                match &mut descend_mut(root, steps)?.kind {
                    YamlNodeKind::Sequence(items) => items.get_mut(index),
                    _ => None,
                }
            })
        }
        Container::Leaf => Err(not_a_container()),
    }
}

/// The node that opens a container's first entry, where the emitter reads the
/// blank lines above that entry: a mapping's first key, or a sequence's first
/// item.
fn first_entry(kind: &mut YamlNodeKind) -> Option<&mut YamlNode> {
    match kind {
        YamlNodeKind::Mapping(pairs) => pairs.first_mut().map(|(key, _)| key),
        YamlNodeKind::Sequence(items) => items.first_mut(),
        _ => None,
    }
}

/// The comments that hold `node`'s place in the file being edited: its blank
/// lines and the comments around it. For a value an include directive
/// resolved to, those are the directive's; its own belong to the included
/// file. The directive's are created empty when it had none.
fn place_comments_mut(node: &mut YamlNode) -> &mut Comments {
    match &mut node.source {
        Some(source) => source.comments.get_or_insert_with(Box::default),
        None => &mut node.comments,
    }
}

/// `node`, marked as modified so the document re-emits it.
fn marked_modified(mut node: YamlNode) -> YamlNode {
    node.mark_modified();
    node
}

/// Record that `value`, built from Python for an edit, is written in the file
/// `file_id`: every node of it, since an alias can later be made of any of
/// them. A value built from Python starts out in the root file, and an anchor
/// or alias is scoped to the file it is written in. Left there, a value
/// assigned in an included file would take over the root file's anchor
/// instead of its own file's.
fn place_in_file(value: &mut YamlNode, file_id: u32) {
    // Grow the native stack on demand: a value is as deep as the Python object
    // it was built from. See [`crate::stack`].
    crate::stack::guard(|| {
        value.span.file_id = file_id;
        match &mut value.kind {
            YamlNodeKind::Mapping(pairs) => {
                for (key, entry) in pairs {
                    place_in_file(key, file_id);
                    place_in_file(entry, file_id);
                }
            }
            YamlNodeKind::Sequence(items) => {
                for item in items {
                    place_in_file(item, file_id);
                }
            }
            _ => {}
        }
    });
}

/// Record the file the entry just added to `container`, its last, is written
/// in. See [`place_in_file`].
fn place_added_entry_in_file(container: &mut YamlNode) {
    let YamlNodeKind::Mapping(pairs) = &container.kind else {
        return;
    };
    let file_id = entry_file(container, pairs.len().saturating_sub(1));

    if let YamlNodeKind::Mapping(pairs) = &mut container.kind {
        if let Some((key, value)) = pairs.last_mut() {
            place_in_file(key, file_id);
            place_in_file(value, file_id);
        }
    }
}

/// The `file_id` of the file the node at `steps` below `document_root` is
/// written in: the file of the entry holding it in its parent. `None` for the
/// document root itself, or a path that does not lead anywhere.
fn file_at(document_root: &YamlNode, steps: &[PathSeg]) -> Option<u32> {
    let (last, parent_steps) = steps.split_last()?;
    let parent = parent_steps.iter().try_fold(document_root, child_ref)?;
    let position = match (&parent.kind, last) {
        (YamlNodeKind::Mapping(pairs), PathSeg::Key(step) | PathSeg::KeyNode(step)) => {
            step.position(pairs)?
        }
        (YamlNodeKind::Sequence(_), PathSeg::Index(index)) => *index,
        _ => return None,
    };
    Some(entry_file(parent, position))
}

/// Replace `target` with `new_val`, keeping the metadata attached to the
/// position rather than to the value: its blank lines and comments, anchor,
/// and tag. An edit then does not silently drop nearby spacing, comments or
/// markup. [`Comments::adopt_position_from`] says which trivia moves over.
fn replace_keeping_metadata(target: &mut YamlNode, mut new_val: YamlNode) {
    // A value an include directive resolved to carries the comments of the
    // file it was read from. The position's own are the directive's: those
    // around `!include x.yaml` here, which the new value takes over.
    let position_comments = match &target.source {
        Some(source) => source.comments.as_deref().cloned().unwrap_or_default(),
        None => std::mem::take(&mut target.comments),
    };
    new_val.comments.adopt_position_from(position_comments);

    // Its anchor is the directive's, so it is the position's too: an alias in
    // this file keeps naming the value there. Its tag is the content's, from
    // the file it was read from, and does not carry over to a value written
    // here.
    new_val.anchor = target.anchor.take();
    if target.source.is_none() {
        new_val.tag = target.tag.take();
    }
    // A null under the tag it keeps has one spelling that reads back as
    // itself: the tag alone (`key: !t`). With a token after it (`!t null`,
    // `!t ~`) it reads as that text under the tag. So it is no longer a null
    // for the document's null style to spell, but exactly what loading
    // `key: !t` gives, and the emitter writes it that way in every position:
    // after a comment, inside a flow collection, in any null style.
    if new_val.tag.is_some() && matches!(new_val.kind, YamlNodeKind::Null) {
        new_val.synthetic = false;
    }
    keep_document_header(target, &mut new_val);
    keep_directory_include(target, &mut new_val);
    new_val.mark_modified();
    *target = new_val;
}

/// Move the parts of a document root that belong to its place in the stream
/// from `target` to `replacement`: the empty documents around it, its
/// `%YAML`/`%TAG` directives and its `---`. A nested node has none of them.
///
/// The directives must stay with the document: its `%YAML` picks the schema
/// the replacement was converted under, so dropping it would have the new
/// value read back under another one (`1:20`, written as a 1.2 string, would
/// come back as the 1.1 integer 80).
fn keep_document_header(target: &mut YamlNode, replacement: &mut YamlNode) {
    replacement.empty_documents = target.empty_documents.take();
    replacement.directives = std::mem::take(&mut target.directives);
    replacement.explicit_start = target.explicit_start;
}

/// Keep a directory include on the position when `target`, its content, is
/// replaced by `replacement`. The new value cannot be split over the files the
/// directory read, and dropping the directive would quietly cut them loose
/// from the document, so it stays, marked replaced: write-back refuses it and
/// the root keeps its directive.
///
/// Only a directory directive written at the position itself stays. A value
/// behind `!include mid.yaml` is replaced as any included value is: the new
/// value goes into the file that holds that line.
fn keep_directory_include(target: &mut YamlNode, replacement: &mut YamlNode) {
    let Some(directory) = target
        .source
        .as_mut()
        .and_then(IncludeSource::directory_mut)
    else {
        return;
    };

    directory.note_replaced();
    replacement.source = target.source.take();
}

/// Note on the directory include that read `container`, if one did, that an
/// entry was added to its content.
fn note_entry_added(container: &mut YamlNode) {
    if let Some(directory) = container
        .source
        .as_mut()
        .and_then(IncludeSource::content_directory_mut)
    {
        directory.note_added();
    }
}

/// The error for writing into, or deleting from, a scalar.
fn not_a_container() -> PyErr {
    pyo3::exceptions::PyTypeError::new_err("node is not a mapping or sequence")
}

/// The error for a sequence position past its end.
fn index_out_of_range() -> PyErr {
    pyo3::exceptions::PyIndexError::new_err("index out of range")
}

/// Collect every `*alias` name referenced anywhere in a node subtree.
fn collect_alias_names(node: &YamlNode, out: &mut std::collections::HashSet<String>) {
    match &node.kind {
        YamlNodeKind::Alias(name) => {
            out.insert(name.clone());
        }
        // Grow the native stack on demand: a collection recurses once per
        // nesting level over attacker-controlled depth. See [`crate::stack`].
        YamlNodeKind::Mapping(pairs) => crate::stack::guard(|| {
            for (k, v) in pairs {
                collect_alias_names(k, out);
                collect_alias_names(v, out);
            }
        }),
        YamlNodeKind::Sequence(items) => crate::stack::guard(|| {
            for item in items {
                collect_alias_names(item, out);
            }
        }),
        _ => {}
    }
}

/// Whether the document references any alias at all. A document with no aliases
/// can never be left with a dangling one, so the delete guard skips the (cloning)
/// safety check entirely, keeping the common no-anchor case cheap.
fn document_has_aliases(nodes: &[YamlNode]) -> bool {
    let mut aliases = std::collections::HashSet::new();
    for node in nodes {
        collect_alias_names(node, &mut aliases);
    }
    !aliases.is_empty()
}

/// Every alias in `node`, and every node in it carrying an anchor, itself
/// included: what an edit that removes or replaces `node` touches (see
/// [`first_rebound_alias`]).
fn edited_nodes(node: &YamlNode) -> std::collections::HashSet<*const YamlNode> {
    let mut nodes = std::collections::HashSet::new();
    collect_edited_nodes(node, &mut nodes);
    nodes
}

/// What replacing the value of `node` touches: [`edited_nodes`], except the
/// anchor on `node` itself, which stays on the position.
fn edited_below(node: &YamlNode) -> std::collections::HashSet<*const YamlNode> {
    let mut nodes = edited_nodes(node);
    if node.anchor.is_some() {
        nodes.remove(&std::ptr::from_ref(node));
    }
    nodes
}

/// The error refusing an edit (`action`, as in "deleting this node") that
/// would make the alias `rebound` refer to another definition than it does
/// now. `root_file` is the `file_id` of the file the document is in, and
/// `files` the paths of the files an include read, by `file_id`: an alias in
/// an included file is said to be there.
fn rebound_alias_error(
    action: &str,
    rebound: &ReboundAlias,
    root_file: u32,
    files: &[PathBuf],
) -> PyErr {
    let name = &rebound.name;
    let line = rebound.span.line + 1;
    let column = rebound.span.column + 1;
    let file_id = rebound.span.file_id;
    let place = if file_id == root_file {
        format!("at line {line}, column {column}")
    } else {
        match files.get(file_id as usize) {
            Some(path) => format!("at line {line}, column {column} of {}", path.display()),
            None => format!("at line {line}, column {column} of an included file"),
        }
    };

    let message = match (rebound.before, rebound.after) {
        (Binding::Edited, Binding::Dangling) => format!(
            "{action} would remove anchor '&{name}', still referenced by an alias \
             '*{name}' {place}; the result would not re-parse. Remove or rewrite the \
             alias first."
        ),
        (Binding::Edited, _) => format!(
            "{action} would remove anchor '&{name}', still referenced by an alias \
             '*{name}' {place}; that alias would then read an earlier '&{name}' instead. \
             Remove or rewrite the alias first."
        ),
        _ => format!(
            "{action} would make the alias '*{name}' {place} read this node instead of \
             the earlier '&{name}' it reads now. Pick another anchor name."
        ),
    };
    pyo3::exceptions::PyValueError::new_err(message)
}

/// What a delete removes, decided before the write borrow.
enum Removal<'k> {
    /// Every pair with this key, matched under the write borrow.
    Known(KnownKey<'k>),
    /// The pairs at these positions.
    Pairs(Vec<usize>),
    /// The sequence item at this index.
    Item(usize),
}

/// Delete `container[key]` for the container at `path` of `root`, with the
/// same two steps as [`set_child`]: the key is matched or converted with no
/// borrow held, then the removal happens under one write borrow that checks the
/// document's revision first.
fn del_child(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    key: &Bound<'_, PyAny>,
    stale: fn() -> PyErr,
) -> PyResult<()> {
    let Inspection {
        revision,
        reading,
        container,
        ..
    } = inspect(py, root, path, key, stale)?;
    // Removing a key removes it from the logical mapping, so every duplicate
    // occurrence goes (otherwise a shadowed one would re-surface as the new
    // effective value).
    let removal = match container {
        Container::Mapping(KeyLookup::Known(known)) => Removal::Known(known),
        Container::Mapping(KeyLookup::Object(keys)) => Removal::Pairs(all_equal(py, &keys, key)?),
        Container::Sequence { .. } => Removal::Item(key.extract()?),
        Container::Leaf => return Err(not_a_container()),
    };

    let mut doc = write_unchanged(root, revision)?;
    let (document_root, inner) = split_document_mut(&mut doc.nodes, path).ok_or_else(stale)?;
    // Guard against orphaning an alias, or handing it to an earlier anchor of
    // its name: if the document has aliases, snapshot the tree, delete, then
    // roll back if any surviving alias now refers to another definition.
    // Aliases never reach across documents, so this document is the whole of
    // what to check.
    let snapshot =
        document_has_aliases(std::slice::from_ref(document_root)).then(|| document_root.clone());
    let node = descend_mut(document_root, inner).ok_or_else(stale)?;
    let leading_blank_lines =
        first_entry(&mut node.kind).map(|entry| place_comments_mut(entry).blank_before);
    let removal = match (&node.kind, removal) {
        (YamlNodeKind::Mapping(pairs), Removal::Known(known)) => {
            Removal::Known(known.in_mapping(pairs, reading))
        }
        (_, removal) => removal,
    };
    let removes_first = match (&node.kind, &removal) {
        (YamlNodeKind::Mapping(pairs), Removal::Known(known)) => pairs
            .first()
            .is_some_and(|(key_node, _)| known.matches(key_node, reading)),
        (_, Removal::Pairs(positions)) => positions.first() == Some(&0),
        (_, Removal::Item(index)) => *index == 0,
        _ => false,
    };

    let removed = match (&mut node.kind, removal) {
        (YamlNodeKind::Mapping(pairs), Removal::Known(known)) => {
            let positions: Vec<usize> = pairs
                .iter()
                .enumerate()
                .filter(|(_, (key_node, _))| known.matches(key_node, reading))
                .map(|(position, _)| position)
                .collect();
            if positions.is_empty() {
                return Err(pyo3::exceptions::PyKeyError::new_err(key.clone().unbind()));
            }
            remove_pairs(pairs, &positions);
            positions
        }
        (YamlNodeKind::Mapping(pairs), Removal::Pairs(positions)) => {
            if positions.is_empty() {
                return Err(pyo3::exceptions::PyKeyError::new_err(key.clone().unbind()));
            }
            remove_pairs(pairs, &positions);
            positions
        }
        (YamlNodeKind::Sequence(items), Removal::Item(index)) => {
            if index >= items.len() {
                return Err(index_out_of_range());
            }
            items.remove(index);
            vec![index]
        }
        _ => return Err(stale()),
    };

    // A directory include's content keeps track of which file each entry
    // came from, so an edit is written back to the right one.
    if let Some(directory) = node
        .source
        .as_mut()
        .and_then(IncludeSource::content_directory_mut)
    {
        directory.note_removed(&removed);
    }

    // The entry that moves up to first place takes over the spacing the old
    // first entry had. Its own blank lines separated it from the entry that is
    // gone; kept, they would open the container (or the document) with a blank
    // line the author never wrote there.
    if removes_first {
        if let (Some(blank_lines), Some(entry)) = (leading_blank_lines, first_entry(&mut node.kind))
        {
            place_comments_mut(entry).blank_before = blank_lines;
        }
    }

    // Mark the container modified so the document re-emits from the AST instead of
    // replaying its original source bytes verbatim (those still contain the removed
    // entry, see `to_yaml`/`nodes_modified`). Re-emission walks the pairs/items and
    // emits each surviving node's own comments, so the rest stays comment-preserving.
    node.mark_modified();

    if let Some(snapshot) = snapshot {
        // What the aliases referred to, read on the snapshot without the
        // removed entries' own aliases (they go) and with the anchors in them
        // marked as the ones the delete removes.
        let mut removed_nodes = std::collections::HashSet::new();
        if let Some(container) = inner.iter().try_fold(&snapshot, child_ref) {
            for entry in removed_entries(container, &removed) {
                collect_edited_nodes(entry, &mut removed_nodes);
            }
        }
        let before = alias_bindings(&snapshot, &removed_nodes);
        let rebound =
            first_rebound_alias(document_root, &std::collections::HashSet::new(), &before);
        if let Some(rebound) = rebound {
            let root_file = document_root.span.file_id;
            *document_root = snapshot;
            return Err(rebound_alias_error(
                "deleting this node",
                &rebound,
                root_file,
                &doc.file_map,
            ));
        }
    }
    Ok(())
}

/// The nodes of the entries at `positions` of the collection `container`: the
/// key and value of a mapping's pairs, a sequence's items.
fn removed_entries<'a>(container: &'a YamlNode, positions: &[usize]) -> Vec<&'a YamlNode> {
    match &container.kind {
        YamlNodeKind::Mapping(pairs) => positions
            .iter()
            .filter_map(|&position| pairs.get(position))
            .flat_map(|(key, value)| [key, value])
            .collect(),
        YamlNodeKind::Sequence(items) => positions
            .iter()
            .filter_map(|&position| items.get(position))
            .collect(),
        _ => Vec::new(),
    }
}

/// Remove the pairs at `positions`, in ascending order, in one pass however
/// many duplicates go. The removed pairs carry their own comments away; the
/// surrounding pairs keep theirs.
fn remove_pairs(pairs: &mut Vec<(YamlNode, YamlNode)>, positions: &[usize]) {
    let mut doomed = positions.iter().peekable();
    let mut position = 0;
    pairs.retain(|_| {
        let removed = doomed.next_if_eq(&&position).is_some();
        position += 1;
        !removed
    });
}

fn node_keys(
    py: Python<'_>,
    node: &YamlNode,
    anchors: &AnchorMap<'_>,
    schema: Schema,
    resolve_timestamps: bool,
) -> PyResult<Py<PyAny>> {
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            Ok(
                distinct_keys(py, pairs, schema, anchors, resolve_timestamps)?
                    .into_any()
                    .unbind(),
            )
        }
        _ => Err(pyo3::exceptions::PyTypeError::new_err(
            "node is not a mapping",
        )),
    }
}

/// The distinct keys of a mapping's `pairs`, in first-appearance order, collapsed
/// by their *resolved* value exactly as `to_dict` and `loads` collapse a
/// duplicate key (last-wins). Deduping on the resolved value, not the raw lexeme,
/// keeps `keys()`/`len()` consistent with `to_dict()` even when two keys are
/// spelled differently but resolve equal (`yes`/`true` under 1.1, `1`/`0x1`). The
/// kept key is returned in its ordinary (annotated) Python form.
fn distinct_keys<'py>(
    py: Python<'py>,
    pairs: &[(YamlNode, YamlNode)],
    schema: Schema,
    anchors: &AnchorMap<'_>,
    resolve_timestamps: bool,
) -> PyResult<Bound<'py, PyList>> {
    let list = PyList::empty(py);
    // The hashable resolved keys already emitted (`node_to_python_key` is the same
    // conversion `to_dict` keys its dict by, so a collection key is a tuple here).
    let seen = PyDict::new(py);
    let mut cache: ObjectCache = HashMap::new();
    for (k, _) in pairs {
        let resolved = node_to_python_key(py, k, schema, resolve_timestamps, anchors, &mut cache)?;
        let resolved = resolved.bind(py);
        if !seen.contains(resolved)? {
            seen.set_item(resolved, py.None())?;
            list.append(node_to_python_with(
                py,
                k,
                schema,
                resolve_timestamps,
                anchors,
            )?)?;
        }
    }
    Ok(list)
}

fn container_len(
    py: Python<'_>,
    node: &YamlNode,
    schema: Schema,
    anchors: &AnchorMap<'_>,
    resolve_timestamps: bool,
) -> PyResult<usize> {
    Ok(match &node.kind {
        // Count distinct keys, matching the last-wins logical mapping (so
        // `len(doc) == len(doc.keys())` even with a duplicate key), by the same
        // resolved-key rule as `distinct_keys`/`to_dict`.
        YamlNodeKind::Mapping(pairs) => {
            distinct_keys(py, pairs, schema, anchors, resolve_timestamps)?.len()
        }
        YamlNodeKind::Sequence(items) => items.len(),
        _ => 1,
    })
}

fn node_kind_name(node: &YamlNode) -> &'static str {
    match &node.kind {
        YamlNodeKind::Mapping(_) => "mapping",
        YamlNodeKind::Sequence(_) => "sequence",
        YamlNodeKind::Scalar(_, _) => "scalar",
        YamlNodeKind::Alias(_) => "alias",
        YamlNodeKind::Null => "null",
    }
}

/// The error for a child that is not there: an `IndexError` in a sequence, a
/// `KeyError` naming the key anywhere else. Formatting the key runs its
/// `__str__`, so callers build this after releasing the document.
fn missing_child(in_sequence: bool, key: &Bound<'_, PyAny>) -> PyErr {
    if in_sequence {
        index_out_of_range()
    } else {
        pyo3::exceptions::PyKeyError::new_err(format!("{key}"))
    }
}

/// `doc[key]` on a whole round-trip object: a child of its only document, or
/// one of the documents of a stream.
fn lookup_item(
    slf: &Bound<'_, YAMLRocksDocument>,
    key: &Bound<'_, PyAny>,
) -> Result<Py<PyAny>, LookupFailure> {
    let py = slf.py();
    let revision = {
        let this = read_document(slf)?;
        if this.nodes.len() == 1 {
            drop(this);
            return get_child(py, slf, &[], key, stale_view);
        }
        this.revision
    };

    // The index is converted with no borrow held: an `__index__` method is
    // free to read this document. One that changes it fails the read, since
    // the index may now name a different document.
    let not_an_index = || {
        LookupFailure::Missing(pyo3::exceptions::PyKeyError::new_err(
            "multi-document access requires an integer index",
        ))
    };
    let idx: usize = index_of(key)?
        .and_then(|index| index.extract().ok())
        .ok_or_else(not_an_index)?;
    let this = read_unchanged(slf, revision)?;
    let node = this
        .nodes
        .get(idx)
        .ok_or_else(|| LookupFailure::Missing(index_out_of_range()))?;
    // Anchors do not cross document boundaries, so a document's
    // aliases resolve against its own anchors only.
    let anchors = build_anchor_map(std::slice::from_ref(node));
    Ok(wrap_node(
        py,
        slf,
        document_prefix(this.nodes.len(), idx),
        node,
        &anchors,
        this.root_schema(node),
        this.resolve_timestamps,
    )?)
}

/// Write `bytes` to `path`, surfacing IO errors as Python `OSError`.
///
/// Uses an atomic, symlink-safe write so a source file swapped for a symlink
/// between load and `save` cannot redirect the write outside the config tree.
fn write_file(path: &std::path::Path, bytes: &[u8]) -> PyResult<()> {
    crate::safe_io::atomic_write(path, bytes).map_err(|e| {
        pyo3::exceptions::PyOSError::new_err(format!("cannot write {}: {e}", path.display()))
    })
}

/// The 1-based `(start_line, start_column, end_line, end_column)` source range
/// of a node, as a Python tuple.
///
/// The end position is the node's exact source end (`end_line`/`end_column`,
/// derived by the composer from the true end byte offset), so it is correct for
/// quoted and escaped scalars, not just plain ones, and is the furthest child end
/// for a collection.
fn node_range(py: Python<'_>, node: &YamlNode) -> Py<PyAny> {
    let range = (
        node.span.line + 1,
        node.span.column + 1,
        node.end_line + 1,
        node.end_column + 1,
    );
    range
        .into_pyobject(py)
        .map(|t| t.into_any().unbind())
        .unwrap_or_else(|_| py.None())
}

/// Whether any node in the document has been modified since loading.
fn nodes_modified(nodes: &[YamlNode]) -> bool {
    nodes.iter().any(node_modified)
}

fn node_modified(node: &YamlNode) -> bool {
    // Grow the native stack on demand: this walks the whole tree (once per
    // `to_yaml` on an unmodified document) and would otherwise overflow a small
    // thread stack on a deeply nested document. See [`crate::stack`].
    crate::stack::guard(|| {
        if node.comments.modified {
            return true;
        }
        match &node.kind {
            YamlNodeKind::Mapping(pairs) => pairs
                .iter()
                .any(|(key, val)| node_modified(key) || node_modified(val)),
            YamlNodeKind::Sequence(items) => items.iter().any(node_modified),
            _ => false,
        }
    })
}

// -- Traversal --

/// Recursively collect `(path, value)` for every scalar leaf under `node`.
fn collect_leaves(
    py: Python<'_>,
    node: &YamlNode,
    path: &mut Vec<Py<PyAny>>,
    out: &mut Vec<(Vec<Py<PyAny>>, Py<PyAny>)>,
    anchors: &AnchorMap<'_>,
    schema: Schema,
    resolve_timestamps: bool,
) -> PyResult<()> {
    // Grow the native stack on demand so walking a deeply nested document cannot
    // overflow a small thread stack. See [`crate::stack`].
    crate::stack::guard(|| {
        collect_leaves_inner(py, node, path, out, anchors, schema, resolve_timestamps)
    })
}

fn collect_leaves_inner(
    py: Python<'_>,
    node: &YamlNode,
    path: &mut Vec<Py<PyAny>>,
    out: &mut Vec<(Vec<Py<PyAny>>, Py<PyAny>)>,
    anchors: &AnchorMap<'_>,
    schema: Schema,
    resolve_timestamps: bool,
) -> PyResult<()> {
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            for (key, val) in pairs {
                if let YamlNodeKind::Scalar(_, _) = &key.kind {
                    // Resolve the path key under the schema so `walk()` paths match
                    // `keys()` and indexed access (a `yes:` key is `True` under 1.1).
                    path.push(node_to_python_with(
                        py,
                        key,
                        schema,
                        resolve_timestamps,
                        anchors,
                    )?);
                    collect_leaves(py, val, path, out, anchors, schema, resolve_timestamps)?;
                    path.pop();
                }
            }
        }
        YamlNodeKind::Sequence(items) => {
            for (i, item) in items.iter().enumerate() {
                path.push(i.into_pyobject(py)?.into_any().unbind());
                collect_leaves(py, item, path, out, anchors, schema, resolve_timestamps)?;
                path.pop();
            }
        }
        _ => out.push((
            path.clone(),
            node_to_python_with(py, node, schema, resolve_timestamps, anchors)?,
        )),
    }
    Ok(())
}

/// Convert collected leaves into a list of `(path_tuple, value)` tuples.
fn leaves_to_list(py: Python<'_>, leaves: Vec<(Vec<Py<PyAny>>, Py<PyAny>)>) -> PyResult<Py<PyAny>> {
    let list = PyList::empty(py);
    for (path, value) in leaves {
        let tuple = PyTuple::new(py, path)?;
        list.append((tuple, value))?;
    }
    Ok(list.into_any().unbind())
}

#[cfg(test)]
mod tests {
    use super::{
        document_index, document_prefix, keep_empty_documents, resolve_head, resolve_head_mut,
        resolve_path, resolve_path_mut, stamp_yaml_1_2, HeadScope, PathSeg, YAMLRocksDocument,
    };
    use crate::encode::NullStyle;
    use crate::key_text::Reading;
    use crate::parser::ParseOptions;
    use crate::roundtrip::ast::{YamlNode, YamlNodeKind};
    use crate::roundtrip::composer::{compose, compose_stream_with};
    use crate::roundtrip::emit::emit_roundtrip_all_with;
    use crate::roundtrip::key::{KeyId, KeyStep};

    /// Remove root `idx` the way `del doc[idx]` does and re-emit the stream.
    fn delete_root(input: &str, idx: usize) -> String {
        let mut nodes = compose(input).unwrap();
        let removed = nodes.remove(idx);
        if let Some(empty_documents) = removed.empty_documents {
            keep_empty_documents(&mut nodes, idx, *empty_documents);
        }
        String::from_utf8(emit_roundtrip_all_with(&nodes, NullStyle::Null)).unwrap()
    }

    #[test]
    fn deleting_a_root_keeps_the_empty_documents_before_it() {
        assert_eq!(
            delete_root("a: 1\n---\n# x\n---\nb: 2\n---\nc: 3\n", 1),
            "a: 1\n---\n# x\n---\nc: 3\n"
        );
    }

    #[test]
    fn deleting_the_last_root_keeps_the_empty_documents_around_it() {
        assert_eq!(
            delete_root("a: 1\n---\n# x\n---\nb: 2\n--- # y\n", 1),
            "a: 1\n---\n# x\n--- # y\n"
        );
    }

    #[test]
    fn deleting_a_root_closes_its_empty_documents_before_a_directive() {
        // The empty document now sits right before a root with a `%YAML`
        // directive, which is only valid after a `...`.
        assert_eq!(
            delete_root("---\n---\nb: 1\n...\n%YAML 1.2\n---\nc: 2\n", 0),
            "---\n...\n%YAML 1.2\n---\nc: 2\n"
        );
    }

    fn stamp(input: &[u8]) -> Vec<u8> {
        let mut buf = input.to_vec();
        stamp_yaml_1_2(&mut buf);
        buf
    }

    #[test]
    fn prepends_version_to_a_bare_document() {
        assert_eq!(stamp(b"a: 1\n"), b"%YAML 1.2\n---\na: 1\n");
    }

    #[test]
    fn reuses_an_existing_document_marker() {
        assert_eq!(stamp(b"---\na: 1\n"), b"%YAML 1.2\n---\na: 1\n");
    }

    #[test]
    fn replaces_a_declared_version() {
        assert_eq!(stamp(b"%YAML 1.1\n---\na: 1\n"), b"%YAML 1.2\n---\na: 1\n");
    }

    #[test]
    fn keeps_a_tag_directive_after_the_version() {
        // The `%YAML 1.2` must sit *before* the `%TAG`, never displace it past
        // the `---` (which would leave the handle undefined).
        assert_eq!(
            stamp(b"%TAG !e! tag:x:\n---\nv: !e!foo 1\n"),
            b"%YAML 1.2\n%TAG !e! tag:x:\n---\nv: !e!foo 1\n",
        );
    }

    #[test]
    fn replaces_version_but_keeps_tag_directive() {
        assert_eq!(
            stamp(b"%YAML 1.1\n%TAG !e! tag:x:\n---\nv: !e!foo 1\n"),
            b"%YAML 1.2\n%TAG !e! tag:x:\n---\nv: !e!foo 1\n",
        );
    }

    #[test]
    fn finds_the_marker_past_leading_comments() {
        assert_eq!(
            stamp(b"# head\n\n---\n---\na: 1\n"),
            b"%YAML 1.2\n# head\n\n---\n---\na: 1\n"
        );
        assert_eq!(stamp(b"# head\na: 1\n"), b"%YAML 1.2\n---\n# head\na: 1\n");
    }

    #[test]
    fn finds_directives_past_leading_comments() {
        assert_eq!(
            stamp(b"# head\n%TAG !e! tag:x:\n---\na: 1\n"),
            b"%YAML 1.2\n# head\n%TAG !e! tag:x:\n---\na: 1\n"
        );
        assert_eq!(
            stamp(b"%TAG !e! tag:x:\n# head\n---\na: 1\n"),
            b"%YAML 1.2\n%TAG !e! tag:x:\n# head\n---\na: 1\n"
        );
        assert_eq!(
            stamp(b"# head\n%YAML 1.1\n---\na: 1\n"),
            b"%YAML 1.2\n# head\n---\na: 1\n"
        );
        assert_eq!(
            stamp(b"# head\r\n%YAML 1.2\r\n---\r\na: 1\r\n"),
            b"%YAML 1.2\n# head\r\n---\r\na: 1\r\n"
        );
    }

    #[test]
    fn does_not_skip_past_a_lone_carriage_return() {
        // A lone `\r` ends the comment line; the `---` after it is the marker.
        assert_eq!(
            stamp(b"# head\r---\ra: 1\r"),
            b"%YAML 1.2\n# head\r---\ra: 1\r"
        );
    }

    #[test]
    fn preserves_a_leading_byte_order_mark() {
        let bom = [0xEF, 0xBB, 0xBF];
        let mut input = bom.to_vec();
        input.extend_from_slice(b"a: 1\n");
        let mut expected = bom.to_vec();
        expected.extend_from_slice(b"%YAML 1.2\n---\na: 1\n");
        assert_eq!(stamp(&input), expected);
    }

    /// Load `input` the way `loads` with `OPT_ROUND_TRIP` does, adding
    /// `OPT_UPGRADE_1_1` when `upgraded`.
    fn load_round_trip(input: &str, upgraded: bool) -> YAMLRocksDocument {
        let stream = compose_stream_with(input, ParseOptions::default()).unwrap();

        YAMLRocksDocument::new(stream.roots)
            .with_source(input.to_owned())
            .with_rootless_stream(stream.empty_documents, stream.leading_bom)
            .with_upgraded(upgraded)
    }

    #[test]
    fn leaves_a_stream_without_documents_unstamped() {
        for input in ["", "\u{FEFF}", "# note\n", "\n  \n\n", "\u{FEFF}# note\n"] {
            let upgraded = load_round_trip(input, true);
            let plain = load_round_trip(input, false);

            assert_eq!(upgraded.root_bytes(), input.as_bytes(), "{input:?}");
            assert_eq!(
                upgraded.root_bytes_from_tree(),
                plain.root_bytes_from_tree(),
                "{input:?}"
            );
        }
    }

    #[test]
    fn stamps_a_stream_of_only_empty_documents() {
        let upgraded = load_round_trip("# head\n---\n", true);

        assert_eq!(upgraded.root_bytes(), b"%YAML 1.2\n# head\n---\n");
        assert_eq!(upgraded.root_bytes_from_tree(), b"%YAML 1.2\n# head\n---\n");
    }

    fn key(name: &str) -> PathSeg {
        PathSeg::Key(KeyStep {
            id: KeyId::Str(name.to_owned()),
            reading: Reading::default(),
            origin: None,
        })
    }

    /// The text of the scalar a path resolves to, if it resolves to one.
    fn scalar_at(roots: &[YamlNode], path: &[PathSeg]) -> Option<String> {
        match &resolve_path(roots, path)?.kind {
            YamlNodeKind::Scalar(text, _) => Some(text.clone()),
            _ => None,
        }
    }

    #[test]
    fn a_single_document_path_starts_inside_the_document() {
        assert_eq!(document_index(1, &[]), Some((0, 0)));
        assert_eq!(document_index(1, &[key("a")]), Some((0, 0)));
        assert_eq!(document_index(1, &[PathSeg::Index(3)]), Some((0, 0)));
    }

    #[test]
    fn a_stream_path_starts_with_the_document_it_selects() {
        let second = PathSeg::Document {
            index: 1,
            documents: 2,
        };
        assert_eq!(document_index(2, &[second.clone(), key("b")]), Some((1, 1)));
        assert_eq!(document_prefix(2, 1), vec![second]);
        assert_eq!(document_prefix(1, 0), Vec::<PathSeg>::new());
    }

    #[test]
    fn a_stream_path_without_a_document_step_addresses_nothing() {
        assert_eq!(document_index(2, &[]), None);
        assert_eq!(document_index(2, &[PathSeg::Index(1)]), None);
        assert_eq!(document_index(0, &[]), None);
    }

    #[test]
    fn a_path_taken_before_a_document_was_deleted_addresses_nothing() {
        let taken_from_three = PathSeg::Document {
            index: 0,
            documents: 3,
        };
        // Two documents left: index 0 now holds what was the second one.
        assert_eq!(
            document_index(2, std::slice::from_ref(&taken_from_three)),
            None
        );
        // One document left: the steps would otherwise be read inside it.
        assert_eq!(document_index(1, &[taken_from_three]), None);
        let out_of_range = PathSeg::Document {
            index: 2,
            documents: 2,
        };
        assert_eq!(document_index(2, &[out_of_range]), None);
    }

    #[test]
    fn resolves_a_path_inside_the_selected_document() {
        let roots = compose("a: 1\n---\nb: [x, y]\n").unwrap();
        let second = document_prefix(roots.len(), 1);
        let mut path = second.clone();
        path.extend([key("b"), PathSeg::Index(1)]);
        assert_eq!(scalar_at(&roots, &path).as_deref(), Some("y"));
        let mut first = document_prefix(roots.len(), 0);
        first.push(key("a"));
        assert_eq!(scalar_at(&roots, &first).as_deref(), Some("1"));
        // `b` exists only in the second document.
        let mut wrong_document = document_prefix(roots.len(), 0);
        wrong_document.push(key("b"));
        assert!(resolve_path(&roots, &wrong_document).is_none());
        assert!(std::ptr::eq(
            resolve_path(&roots, &second).unwrap(),
            &roots[1]
        ));
    }

    #[test]
    fn a_stream_path_goes_stale_once_a_document_is_deleted() {
        let mut roots = compose("- a\n- b\n---\n- p\n- q\n").unwrap();
        let mut path = document_prefix(roots.len(), 1);
        path.push(PathSeg::Index(1));
        assert_eq!(scalar_at(&roots, &path).as_deref(), Some("q"));
        roots.remove(0);
        // Without the count, `[1]` would now read `b` inside the survivor.
        assert!(resolve_path(&roots, &path).is_none());
        assert!(resolve_path_mut(&mut roots, &path).is_none());
    }

    #[test]
    fn resolves_the_head_comment_of_a_stream_document() {
        let mut roots = compose("a: 1\n---\n# above b\nb: 2\nc: 3\n").unwrap();
        let second = document_prefix(roots.len(), 1);
        let (root, scope) = resolve_head(&roots, &second).unwrap();
        assert!(std::ptr::eq(root, &roots[1]));
        assert!(scope == HeadScope::All);
        let mut first_key = second.clone();
        first_key.push(key("b"));
        let (holder, _) = resolve_head(&roots, &first_key).unwrap();
        assert!(std::ptr::eq(holder, &roots[1]));
        let mut later_key = second;
        later_key.push(key("c"));
        assert!(resolve_head_mut(&mut roots, &later_key).is_some());
    }
}
