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

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDateTime, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};
use smallvec::SmallVec;

mod block;
mod copy;

use copy::Slot;
pub(crate) use copy::{copied_node, Landing};

use super::anchors::{
    alias_bindings, alias_bindings_and_use_of, alias_paths_of, alias_resolves, alias_target_path,
    build_anchor_map, collect_anchor_paths, collect_edited_nodes, detached_clone, entry_file,
    find_anchor_path, first_rebound_alias, node_path, path_precedes, path_within, AnchorIndex,
    AnchorMap, Binding, DetachRefusal, DetachedPlace, EntrySteps, ReboundAlias,
};
use super::ast::{
    blank_above_foot, BlankRun, Comments, CommentsView, DirectoryForm, DocumentLayout,
    EmptyDocument, EmptyDocuments, FootComment, FootPlace, HeadComment, IncludeSource, Included,
    IncludedDirectory, ItemId, MemberDocument, NodeStyle, NodeTag, RemovedEntry, SecretOrigin,
    SourcePlace, YamlNode, YamlNodeKind,
};
use super::emit;
use super::emit::{
    emit_changed_documents_in_place, emit_rootless_stream, emit_roundtrip_all_with,
    emit_roundtrip_with, ending_of, line_break_of, with_ending, with_line_break,
};
use super::indexed::{DocumentTree, Indexed, MergedEntry, OwnKeys};
use super::key::{is_collection, reads_as_str, KeyId, KeyIdentity, KeyStep, StepKey};
use super::read::{
    key_is_collection, node_to_python_cached, node_to_python_entry_key, node_to_python_key,
    node_to_python_with, Entry, NodeReader, ObjectCache, Plain,
};
use super::read_files::{LoadCost, ReadFiles};
use super::restyle;
use super::source_text::SourceText;
use super::splice::replace_in_source;
use super::tree::SnapshotFile;
use super::value::{
    alias_bomb_error, assigned_scalar, holds_parsed_node, is_ast_merge_key, mapping_has_merge_key,
    own_style, python_to_key_node, python_to_node, OwnStyle, ScalarTarget, ValueTarget,
};
use crate::display::{shown, shown_path};
use crate::encode::NullStyle;
use crate::fallible::{self, OutOfMemory};
use crate::ffi::output_bytes;
use crate::include::{
    finds_same_secret, IncludeError, IncludeErrorKind, ResolveTags, SecretEdits, WriteBackError,
    ROOT_FILE_ID,
};
use crate::key_text::Reading;
use crate::merge_plan::{
    ranked_entries, Kept, MergeSource, RankedEntries, RankedEntry, WalkSource, WalkTree,
};
use crate::parser::TagHandles;
use crate::resolver::bigint::{self, Identity};
use crate::resolver::{ResolvedValue, Schema};
use crate::scalar_key::{KeyEquality, ScalarKey};
use crate::scanner::{ScalarStyle, Span};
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
    /// The item of a sequence this step finds.
    Index(ItemStep),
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

/// How a path step finds one item of a sequence: the position it was taken
/// at, and the [`ItemId`] of the item there.
///
/// A position alone would quietly move on to whichever item lands there
/// once an earlier one is deleted. The identity keeps the step on its own
/// item: it is checked at the position first, which is one comparison while
/// nothing moved, and only on a mismatch looked for among the other items.
/// An item replaced through an edit hands its identity to its replacement
/// (see [`YamlNode::take_over_item_id`]), so a step stays on its position
/// then, as a step to a mapping value stays on its key. A deleted item is
/// gone from every position, and a step to it is stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ItemStep {
    /// Where the item was when the step was taken.
    pub(crate) index: usize,
    /// Which item it was, or `None` for a step made without one (only tests
    /// do), which lands on whatever item is at `index`.
    pub(crate) item: Option<ItemId>,
}

impl ItemStep {
    /// The step to `item`, the item at `index` of its sequence.
    pub(crate) fn of(index: usize, item: &YamlNode) -> Self {
        Self {
            index,
            item: Some(item.item_id()),
        }
    }

    /// A step to whatever item is at `index`.
    #[cfg(test)]
    pub(crate) fn bare(index: usize) -> Self {
        Self { index, item: None }
    }

    /// Where the item this step was made from is in `items` now, or `None`
    /// once it was deleted.
    pub(crate) fn position(&self, items: &[YamlNode]) -> Option<usize> {
        let Some(id) = self.item else {
            return (self.index < items.len()).then_some(self.index);
        };

        // Every path is followed again on each access, so the item at the
        // position the step was taken at is checked first. Only once another
        // item sits there are the rest searched.
        if items
            .get(self.index)
            .is_some_and(|item| item.item_id() == id)
        {
            return Some(self.index);
        }
        items.iter().position(|item| item.item_id() == id)
    }

    /// This step, taken again at `index`, where the item now is.
    fn moved_to(self, index: usize) -> Self {
        Self { index, ..self }
    }
}

/// `key` as an index into a sequence: `Some` index, negative ones counting
/// from the end (see [`position_of`]), or `None` for a string, which is a key
/// but names no position. A key that is neither is no key at all (missing,
/// for `get()`), and one whose own `__index__` raised is a failed lookup.
fn index_from_key(key: &Bound<'_, PyAny>) -> Result<Option<i64>, LookupFailure> {
    if let Some(index) = index_of(key)? {
        // An index too large for an `i64` is past either end of any
        // sequence, as out of range as one that fits.
        let index = index.extract::<i64>().unwrap_or(i64::MAX);
        return Ok(Some(index));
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
    pub nodes: DocumentTree,
    /// The text the nodes count their offsets from. For a document of
    /// `loads_all` that is the whole stream.
    loaded_text: Option<Arc<SourceText>>,
    /// The part of [`loaded_text`](Self::loaded_text) this document is, to be
    /// written back as it was. `None` once that holds a deleted document.
    own_text: Option<Range<usize>>,
    /// The line break the source ends its lines with, which the document is
    /// written in, also where it is rebuilt. Kept apart from the source,
    /// which deleting a document drops. `None` for a source that mixes them,
    /// and for a document without a source, whose lines end in `\n`.
    line_break: Option<&'static str>,
    /// What the source ends in below its last line that holds something: the
    /// line break of that line and the blank lines below it, or nothing. The
    /// document is written with the same end. Kept apart from the source for
    /// the same reason. `None` for a source that ends in one line break, as a
    /// document without a source does, and for one that holds no such line.
    source_ending: Option<String>,
    /// Source files indexed by `file_id`; empty when includes are not used.
    pub file_map: Vec<PathBuf>,
    /// Whether the root was read from a file. The path `file_map` has for one
    /// that was not is a placeholder.
    root_is_a_file: bool,
    /// Original source text of each included file, indexed by `file_id`
    /// (parallel to `file_map`). Lets an unmodified included file re-emit
    /// byte-for-byte on write-back; empty when includes are not used.
    pub file_sources: Vec<Option<Arc<SourceText>>>,
    /// The canonical include base of the load, the boundary its included files
    /// were read inside of and are written back inside of. `None` when the load
    /// had no include base.
    include_base: Option<PathBuf>,
    /// The path this document was loaded from, enabling `save()` with no
    /// argument to write back to the same file. Kept as the system spells it:
    /// a file name need not be UTF-8, and another spelling is another file.
    origin_path: Option<PathBuf>,
    /// Whether `origin_path` was inside the include base when the document was
    /// loaded. Such a root is held to the base on write-back like an included
    /// file; one the caller keeps outside the base is not.
    origin_inside_base: bool,
    /// The files a `save()` wrote. Each is written by every later save too:
    /// an edit set back reads as unedited again, while the file holds what
    /// the earlier save wrote.
    saved_files: HashSet<PathBuf>,
    /// The edited secrets a `save()` wrote. An edit whose `!secret` has left
    /// the document since is still in the file, so a later save of that file
    /// has to write it again.
    pub saved_secrets: SecretEdits,
    /// The content of each `secrets.yaml` a write-back wrote, which is what
    /// the next one expects to find there. See [`Self::refuse_stale_secrets`].
    written_secrets: HashMap<PathBuf, Vec<u8>>,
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
    /// The tags the load options resolve (`OPT_INCLUDES`, `OPT_SECRETS`,
    /// `OPT_ENV_VAR`). Such a tag decides what a node is, so a tag edit
    /// neither sets nor removes one.
    resolve_tags: ResolveTags,
    /// Whether the directory includes of the load read the directories below
    /// theirs too (`OPT_INCLUDE_DIR_RECURSIVE`).
    include_dir_recursive: bool,
    /// Whether the load reads a `!secret` that is not defined as null, where it
    /// is an error without `OPT_SECRET_NOT_FOUND_WARN` or a callback.
    keeps_missing_secrets: bool,
    /// The same for an `!env_var` that is not set.
    keeps_missing_env_vars: bool,
    /// Advances with every write borrow of the tree (see [`write_document`]).
    /// An operation that must run Python code between finding its target and
    /// writing it records this first and checks it again under the write
    /// borrow, so it never writes into a tree that changed in between.
    revision: u64,
    /// Whether an include directive itself was edited, like an anchor or a
    /// comment set on the value it resolved to. Such an edit sits outside the
    /// content the modified flags track, so [`root_bytes`](Self::root_bytes)
    /// asks this instead of looking at every directive on each call. An upgrade that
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
    /// The source of a stream without a single document, behind its byte order
    /// mark: comment lines and blank lines, which no node is there to carry.
    text_without_documents: String,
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
            container_len(py, self, &[], stale_view)
        } else {
            Ok(self.nodes.len())
        }
    }

    /// Iterate a mapping document's keys, a sequence document's items, or
    /// the documents of a stream.
    fn __iter__(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let this = read_document(slf)?;
        if this.nodes.len() == 1 {
            drop(this);
            return iterate(py, slf, &[], stale_view);
        }

        let documents = this.nodes.len();
        let items = this
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                // Anchors do not cross document boundaries.
                let anchors =
                    build_anchor_map(std::slice::from_ref(node)).with_files(&this.file_map);
                wrap_node(
                    py,
                    slf,
                    document_prefix(documents, index),
                    node,
                    &anchors,
                    this.root_schema(node),
                    this.resolve_timestamps,
                )
            })
            .collect::<PyResult<Vec<_>>>()?;
        Ok(PyList::new(py, items)?.try_iter()?.into_any().unbind())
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
        let idx = sequence_position(key, documents)?;
        // The value is written the way the document it replaces reads.
        let path = document_prefix(documents, idx);
        let target = read_unchanged(slf, revision)?.scalar_target_in_place_of(&path);
        let target = Self::landing_target(slf, &path, Slot::Itself, revision, value, target);
        let mut new_root = python_to_node(py, value, &target)?;
        if is_own_place(&target) {
            return Ok(());
        }
        let own = own_style(value, &target);

        let mut this = write_unchanged(slf, revision)?;
        if keep_restated(py, &this, &path, None, &target, &mut new_root)? {
            return Ok(());
        }
        refuse_too_deep_at(&this, &path, &new_root)?;
        let node = this.nodes.get_mut(idx).ok_or_else(index_out_of_range)?;
        if let (Some(own), YamlNodeKind::Scalar(old_text, old_style)) = (own, &node.kind) {
            let context = restyle::StyleContext {
                schemas: &own.schemas,
                resolve_timestamps: own.resolve_timestamps,
                in_flow: false,
            };
            restyle::keep_style(old_text, *old_style, &mut new_root, context);
        }
        keep_document_header(node, &mut new_root);
        *node = new_root;
        mark_placed(node);
        finish_landing(&mut this, &target);
        Ok(())
    }

    fn __delitem__(slf: &Bound<'_, Self>, key: &Bound<'_, PyAny>) -> PyResult<()> {
        let (revision, documents) = {
            let this = read_document(slf)?;
            if this.nodes.len() == 1 {
                drop(this);
                return del_child(slf.py(), slf, &[], key, stale_view);
            }
            (this.revision, this.nodes.len())
        };

        // Delete a whole document, its index converted with no borrow held.
        let idx = sequence_position(key, documents)?;
        let mut this = write_unchanged(slf, revision)?;
        let mut removed = this.nodes.remove(idx);
        if let Some(empty_documents) = removed.take_empty_documents() {
            keep_empty_documents(&mut this.nodes, idx, *empty_documents);
        }
        // The cached source still contains the removed document; drop it so
        // the stream re-emits from the AST instead of replaying verbatim.
        this.own_text = None;
        Ok(())
    }

    fn __contains__(slf: &Bound<'_, Self>, key: &Bound<'_, PyAny>) -> PyResult<bool> {
        if read_document(slf)?.nodes.len() != 1 {
            return Ok(false);
        }
        contains_child(slf.py(), slf, &[], key, stale_view)
    }

    /// Add `value` behind the last item of a sequence document, as
    /// `list.append` does.
    fn append(slf: &Bound<'_, Self>, value: &Bound<'_, PyAny>) -> PyResult<()> {
        read_document(slf)?.single_sequence("append")?;
        let values = std::slice::from_ref(value);
        insert_items(slf.py(), slf, &[], "append", None, values, stale_view)
    }

    /// Add `value` to a sequence document in front of the item at `index`,
    /// as `list.insert` does. On a mapping document, add the pair
    /// `index: value` next to the key `before=` or `after=` names (see
    /// [`YAMLRocksDocumentView::insert`]).
    #[pyo3(
        signature = (index, value, /, **neighbour),
        text_signature = "($self, index_or_key, value, /, *, before=..., after=...)"
    )]
    fn insert(
        slf: &Bound<'_, Self>,
        index: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
        neighbour: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<()> {
        let Some(neighbour) = Neighbour::of(neighbour)? else {
            read_document(slf)?.single_sequence("insert")?;
            let values = std::slice::from_ref(value);
            return insert_items(
                slf.py(),
                slf,
                &[],
                "insert",
                Some(index),
                values,
                stale_view,
            );
        };
        read_document(slf)?.single_document("insert")?;
        insert_pair(slf.py(), slf, &[], index, value, &neighbour, stale_view)
    }

    /// Add every value of `values` behind the last item of a sequence
    /// document, as `list.extend` does.
    fn extend(slf: &Bound<'_, Self>, values: &Bound<'_, PyAny>) -> PyResult<()> {
        read_document(slf)?.single_sequence("extend")?;
        let values = values_to_add(values)?;
        insert_items(slf.py(), slf, &[], "extend", None, &values, stale_view)
    }

    /// Remove the item at `index` (the last by default) from a sequence
    /// document and return it as plain data, as `list.pop` does.
    ///
    /// The index is positional, as for a list, so an explicit `None` is no
    /// way to leave it out: it raises `TypeError`.
    #[pyo3(signature = (*args), text_signature = "($self, index=-1, /)")]
    fn pop(slf: &Bound<'_, Self>, args: &Bound<'_, PyTuple>) -> PyResult<Py<PyAny>> {
        let index = pop_index(args)?;
        read_document(slf)?.single_sequence("pop")?;
        pop_item(slf.py(), slf, &[], index.as_ref(), stale_view)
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

    /// The keys of a mapping document, in `to_dict()` order: the keys its
    /// merge keys (`<<`) bring in included.
    fn keys(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.single_document("keys")?;
        Ok(container_keys(py, self, &[], stale_view)?
            .into_any()
            .unbind())
    }

    /// The values of a mapping document, in `keys()` order, each as `[]`
    /// reads it.
    fn values(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        read_document(slf)?.single_document("values")?;
        container_values(slf.py(), slf, &[], stale_view)
    }

    /// The `(key, value)` pairs of a mapping document, in `keys()` order,
    /// each value as `[]` reads it.
    fn items(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        read_document(slf)?.single_document("items")?;
        container_pairs(slf.py(), slf, &[], stale_view)
    }

    /// Serialize the document back to YAML bytes, preserving structure.
    ///
    /// If the document has not been modified since loading, the original source
    /// is returned **byte-for-byte**. After an edit, the edit is written into
    /// the source and the rest stays as it was typed; where it does not fit,
    /// the document it is in is re-emitted from the AST (preserving comments,
    /// styles, and include directives). When loaded with includes, directives
    /// are restored.
    pub fn to_yaml(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let bytes = output_bytes(py, &self.root_bytes()?)?;
        Ok(bytes.into_any().unbind())
    }

    /// Record the path this document was loaded from (used by `save`).
    fn set_origin(&mut self, path: OsString) {
        let path = PathBuf::from(path);
        // Only a root that is definitely outside the base is left unchecked
        // on a save. One whose place cannot be told is held to the base.
        let outside = matches!(
            self.confine_write_back([&path]),
            Err(WriteBackError::Outside(_))
        );
        self.origin_inside_base = self.include_base.is_some() && !outside;
        self.origin_path = Some(path);
    }

    /// The path this document was loaded from, if any.
    #[getter]
    fn origin(&self) -> Option<&OsStr> {
        self.origin_path.as_deref().map(Path::as_os_str)
    }

    /// Write the document back to disk, saving **only the changed files**.
    ///
    /// * Included files whose content was modified are rewritten in place;
    ///   untouched includes are left exactly as they were. So is a
    ///   `secrets.yaml` when an edit went into the value of a `!secret`.
    /// * The root file is rewritten only if root-level content changed, or when
    ///   an explicit `path` is given (a save-as).
    /// * A file an earlier save wrote is written by every later save too, so
    ///   an edit set back after a save reaches the file as well. Each of its
    ///   occurrences then counts, edited or not: two that differ are refused.
    ///
    /// A file that would now land outside the include base, because a directory
    /// above it became a symlink, is refused before any write. That goes for an
    /// included file, and for the root when it was loaded from inside the base
    /// and is saved back to its own path.
    ///
    /// So is a `secrets.yaml` that another program changed since the load.
    ///
    /// With no `path`, the document must have been loaded from disk (so it knows
    /// its origin). Returns the list of paths that were written.
    #[pyo3(signature = (path=None))]
    fn save(&mut self, py: Python<'_>, path: Option<OsString>) -> PyResult<Py<PyAny>> {
        let mut written: Vec<OsString> = Vec::new();

        // The root file is written when an explicit path is given, or when
        // root-level content (outside any include) changed. A directive edit,
        // like an upgrade's `%YAML 1.2` on a later document, is root-level
        // too, and no node's modified flag records it. Its destination is
        // settled first, so a save that cannot write the root writes nothing.
        let explicit = path.is_some();
        let saved_root = self
            .origin_path
            .as_ref()
            .is_some_and(|origin| self.saved_files.contains(origin));
        let root_changed = explicit
            || saved_root
            || self.directive_edited
            || self.nodes.iter().any(emit::place_modified);
        let root_target = if root_changed {
            let target = path
                .map(PathBuf::from)
                .or_else(|| self.origin_path.clone())
                .ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(
                        "save() needs a path: this document was not loaded from a file",
                    )
                })?;
            Some(target)
        } else {
            None
        };

        // 1. Included files whose own content changed.
        //    Conflicting edits to one file are refused before any write.
        let secrets =
            crate::include::secret_edits(&self.nodes, &self.file_map, &self.saved_secrets)
                .map_err(|error| crate::ffi::errors::include_error(py, &error))?;
        let changed = crate::include::compute_changed_include_changes(
            &self.nodes,
            &self.file_map,
            &self.file_sources,
            &secrets,
        )
        .map_err(|error| crate::ffi::errors::include_error(py, &error))?;
        //    An earlier save wrote some of them, so what is unedited there
        //    no longer reads as what the file holds: every occurrence of such
        //    a file counts, and two that differ are refused as well. That also
        //    writes an edit set back after the save. Only those files: another
        //    one, included twice with one occurrence edited, is no conflict.
        let saved: Vec<&PathBuf> = self
            .saved_files
            .iter()
            .filter(|file| self.file_map.contains(file))
            .collect();
        let mut targets: Vec<(PathBuf, Vec<u8>)> = changed
            .into_iter()
            .filter(|(target, _)| !saved.contains(&target))
            .collect();
        if !saved.is_empty() {
            let contents = crate::include::compute_include_contents(
                &self.nodes,
                &self.file_map,
                &self.file_sources,
                &secrets,
                &saved,
            )
            .map_err(|error| crate::ffi::errors::include_error(py, &error))?;
            targets.extend(contents);
        }
        //    A `secrets.yaml` that an earlier save wrote and no edit changed
        //    since is left alone: other documents read it as well.
        targets.retain(|(target, bytes)| !self.is_written_secrets(target, bytes));

        //    Checked together before the first write, so a file that would land
        //    outside the include base leaves the others unwritten too. The root
        //    is checked with them when it goes back to where it was loaded from
        //    and that was inside the base. A path the caller names for this save
        //    is theirs to choose.
        let confined_root = root_target
            .as_ref()
            .filter(|_| !explicit && self.origin_inside_base);
        self.confine_write_back(
            targets
                .iter()
                .map(|(target, _)| target)
                .chain(confined_root),
        )
        .map_err(|error| match error {
            WriteBackError::Outside(error) => crate::ffi::errors::include_error(py, &error),
            WriteBackError::Unresolvable { path, error } => cannot_write(&path, &error),
        })?;

        //    The root is rendered before the first write as well: without the
        //    memory for it, no included file is written either.
        let root = match root_target {
            Some(target) => Some((target, self.root_bytes()?)),
            None => None,
        };
        self.refuse_stale_secrets(&secrets, targets.iter().map(|(target, _)| target))
            .map_err(|error| crate::ffi::errors::include_error(py, &error))?;

        for (target, bytes) in targets {
            write_file(&target, &bytes)?;
            written.push(target.clone().into_os_string());
            self.note_written_secrets(&secrets, &target, bytes);
            self.saved_files.insert(target);
        }
        self.saved_secrets = secrets;

        // 2. The root file.
        if let Some((target, bytes)) = root {
            write_file(&target, &bytes)?;
            written.push(target.clone().into_os_string());
            self.saved_files.insert(target);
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
        Py::new(py, YAMLRocksNode::at(slf.clone().unbind(), path))
    }

    /// A mapping of every anchor name (`&name`) to the list of [`YAMLRocksNode`]s that
    /// define it, in source order, for discovering and navigating the document's
    /// anchors. A name can be defined more than once: a document may define it
    /// again, and every included file has anchors of its own. The list holds every
    /// definition the node cursor can reach, so it does not say which one an alias
    /// reads: a definition's `YAMLRocksNode.aliases` (or an alias's `target`) does.
    /// A definition inside a collection used as a mapping key is not listed.
    #[getter]
    fn anchors(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let this = read_document(slf)?;
        let mut found: Vec<(String, Vec<PathSeg>)> = Vec::new();
        if let Some(root) = this.nodes.first() {
            let reading = this.reading_at(&this.first_document_path(Vec::new()));
            collect_anchor_paths(
                root,
                &EntrySteps::new(root, reading),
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
                YAMLRocksNode::at(slf.clone().unbind(), this.first_document_path(path)),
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
        let Some(root) = self.nodes.first() else {
            return Ok(None);
        };

        // Without includes there is no file map, but there is the root.
        let files = (0..self.file_map.len().max(1))
            .map(|file_id| {
                let file_id = file_id as u32;
                let name = self.file_name(file_id);
                Arc::new(SnapshotFile {
                    name: name.map(|name| PyString::new(py, &name).unbind()),
                    text: self.text_of_file(file_id).cloned(),
                })
            })
            .collect();
        let schema = self.root_schema(root);
        super::tree::snapshot(py, root, schema, self.resolve_timestamps, files).map(Some)
    }

    /// Return the document as plain Python objects (a resolved snapshot).
    fn to_dict(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        if self.nodes.len() == 1 {
            let anchors = build_anchor_map(&self.nodes).with_files(&self.file_map);
            node_to_python_with(
                py,
                &self.nodes[0],
                self.root_schema(&self.nodes[0]),
                self.resolve_timestamps,
                &anchors,
            )
        } else {
            let list = PyList::empty(py);
            let mut earlier: Option<AnchorMap<'_>> = None;
            for node in self.nodes.iter() {
                // Each document resolves its aliases against its own anchors,
                // and all of them draw one alias budget, as `loads_all()` has
                // it.
                let anchors =
                    build_anchor_map(std::slice::from_ref(node)).with_files(&self.file_map);
                if let Some(earlier) = &earlier {
                    anchors.continue_budget_of(earlier);
                }
                list.append(node_to_python_with(
                    py,
                    node,
                    self.root_schema(node),
                    self.resolve_timestamps,
                    &anchors,
                )?)?;
                earlier = Some(anchors);
            }
            Ok(list.into_any().unbind())
        }
    }

    /// Walk every leaf, yielding ``(path, value)`` pairs where ``path`` is a
    /// tuple of mapping keys and sequence indices, with the keys and values
    /// `to_dict()` has. An alias is one leaf, its resolved value, and so is each
    /// value a merge key (`<<`) brings in. The leaves of every alias of one
    /// anchor are the same object, as `to_dict()` shares them. Combine with item
    /// access to perform bulk edits:
    ///
    /// ```python
    /// for path, value in doc.walk():
    ///     if value == "TODO":
    ///         node = doc
    ///         for key in path[:-1]:
    ///             node = node[key]
    ///         # An earlier edit can have changed it through a merge key.
    ///         if node[path[-1]] == "TODO":
    ///             node[path[-1]] = "done"
    /// ```
    fn walk(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let leaves = PyList::empty(py);
        if let Some(root) = self.nodes.first() {
            let anchors = build_anchor_map(std::slice::from_ref(root)).with_files(&self.file_map);
            let schema = self.root_schema(root);
            let mut cache = ObjectCache::new();
            let mut reader =
                NodeReader::data(py, schema, self.resolve_timestamps, &anchors, &mut cache);
            collect_leaves(py, root, &mut Vec::new(), &leaves, &mut reader)?;
        }
        Ok(leaves.into_any().unbind())
    }

    /// Resolve a data path to the [`YAMLRocksNode`] at that location, scalar leaves
    /// included, or ``None`` when the path does not resolve.
    ///
    /// ``path`` is a sequence of mapping keys (``str``) and sequence indices
    /// (``int``), the shape a validator emits when it reports where in the data a
    /// failure occurred (``["servers", 1, "port"]``). Unlike item access, which
    /// unwraps a scalar to its plain value, this always returns a positioned node,
    /// so ``.line`` / ``.column`` / ``.file`` / ``.range()`` are available right
    /// down to a leaf. The position is the value's own; `.key` has that of its key.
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
        let py = slf.py();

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
        let root_path = this.first_document_path(Vec::new());
        let Ok(mut contents) = Contents::of(py, &this, &root_path, stale_node) else {
            return Ok(None);
        };

        // Each step reads through an alias and into the keys a merge brings
        // in, as `[]` does, so a path taken from `to_dict()` data (a
        // validator's) finds where its value is written.
        let mut found: Option<Child<'_>> = None;
        for want in &wanted {
            if let Some(child) = found.take() {
                contents = contents.descend(child).followed();
            }

            let child = match &contents.node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    // Two of its identities can each match a key, a hex and
                    // a long decimal spelling of one value: the later key
                    // wins, as it does for `[]`. A merged key is only looked
                    // for when the mapping has none of them itself.
                    let known: Vec<KnownKey<'_>> = want.keys.iter().map(KnownKey::of).collect();
                    if let [key] = known.as_slice() {
                        contents.known_child(key, pairs)
                    } else {
                        let own = known
                            .iter()
                            .filter_map(|key| contents.own_position(key, pairs))
                            .max();
                        own.map(Match::Own)
                            .or_else(|| {
                                let (reading, anchors) = (contents.reading, &contents.anchors);
                                merged_entry(pairs, reading, anchors, |key_node| {
                                    known
                                        .iter()
                                        .any(|key| key.matches_entry(key_node, reading, anchors))
                                })
                                .map(|entry| Match::Merged(entry.rank))
                            })
                            .and_then(|matched| contents.child(&matched))
                    }
                }
                YamlNodeKind::Sequence(items) => want
                    .index
                    .and_then(|index| position_of(index, items.len()))
                    .and_then(|index| contents.child(&Match::Own(index))),
                _ => None,
            };
            let Some(child) = child else {
                return Ok(None);
            };
            // A `<<` value no single node holds has no location.
            if child.kept.is_some() {
                return Ok(None);
            }
            found = Some(child);
        }

        // A node no cursor path reaches (one inside a collection used as a
        // key) cannot be located, as a missing one cannot.
        let place = match found.take() {
            Some(child) => match contents.place_of(child) {
                Ok(place) => place,
                Err(_) => return Ok(None),
            },
            None => Place {
                path: root_path,
                merged: false,
            },
        };
        // Empty by now, but its type borrows the document and frees a `<<`
        // value on drop, so it has to go before the borrow does.
        drop(found);
        drop(contents);
        drop(this);

        let node = Py::new(
            py,
            YAMLRocksNode {
                root: slf.clone().unbind(),
                path: place.path,
                merged: place.merged,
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
    /// The position it names, a negative one counting from the end.
    index: Option<i64>,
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
                keys: vec![KeyId::text(text.to_str()?)],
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
        keys.push(KeyId::Scalar(ScalarKey::BigInt(Identity::Big(hex))));
    }

    let bits: u64 = number
        .call_method0("bit_length")
        .and_then(|bits| bits.extract())
        .unwrap_or(0);
    if bits > bigint::HEX_IDENTITY_MAX_BITS {
        if let Ok(decimal) = number.str().and_then(|text| text.extract::<String>()) {
            keys.push(KeyId::Scalar(ScalarKey::BigInt(Identity::Decimal(decimal))));
        }
    }

    keys
}

impl YAMLRocksDocument {
    pub fn new(nodes: Vec<YamlNode>) -> Self {
        Self {
            nodes: nodes.into(),
            loaded_text: None,
            own_text: None,
            line_break: None,
            source_ending: None,
            file_map: Vec::new(),
            root_is_a_file: false,
            file_sources: Vec::new(),
            include_base: None,
            origin_path: None,
            origin_inside_base: false,
            saved_files: HashSet::new(),
            saved_secrets: SecretEdits::default(),
            written_secrets: HashMap::new(),
            null_style: NullStyle::Empty,
            double_quotes: true,
            upgraded: false,
            schema: Schema::Yaml12,
            resolve_timestamps: false,
            resolve_tags: ResolveTags::default(),
            include_dir_recursive: false,
            keeps_missing_secrets: false,
            keeps_missing_env_vars: false,
            revision: 0,
            directive_edited: false,
            options_schema: None,
            rootless_empty_documents: Vec::new(),
            rootless_leading_bom: false,
            text_without_documents: String::new(),
        }
    }

    /// Construct a document that tracks the source files of resolved includes,
    /// along with each file's original text for byte-exact write-back.
    pub fn with_file_map(
        nodes: Vec<YamlNode>,
        file_map: Vec<PathBuf>,
        file_sources: Vec<Option<Arc<SourceText>>>,
    ) -> Self {
        Self {
            nodes: nodes.into(),
            loaded_text: None,
            own_text: None,
            line_break: None,
            source_ending: None,
            file_map,
            root_is_a_file: false,
            file_sources,
            include_base: None,
            origin_path: None,
            origin_inside_base: false,
            saved_files: HashSet::new(),
            saved_secrets: SecretEdits::default(),
            written_secrets: HashMap::new(),
            null_style: NullStyle::Empty,
            double_quotes: true,
            upgraded: false,
            schema: Schema::Yaml12,
            resolve_timestamps: false,
            resolve_tags: ResolveTags::default(),
            include_dir_recursive: false,
            keeps_missing_secrets: false,
            keeps_missing_env_vars: false,
            revision: 0,
            directive_edited: false,
            options_schema: None,
            rootless_empty_documents: Vec::new(),
            rootless_leading_bom: false,
            text_without_documents: String::new(),
        }
    }

    /// Keep the text the document was read from: the part `own` of `text`, which
    /// its nodes count their offsets from.
    ///
    /// What the source ends in is copied, and that can be most of a text that
    /// is mainly blank lines: the error is for a copy that does not fit.
    pub fn with_source(
        mut self,
        text: Arc<SourceText>,
        own: Range<usize>,
    ) -> Result<Self, OutOfMemory> {
        let source = &text[own.clone()];
        self.line_break = line_break_of(source);
        self.source_ending = ending_of(source, &self.nodes)
            .map(fallible::copy_text)
            .transpose()?;
        self.loaded_text = Some(text);
        self.own_text = Some(own);
        Ok(self)
    }

    /// The text the document was read from, or `None` when it no longer stands
    /// for the document.
    fn source(&self) -> Option<&str> {
        self.loaded_text.as_ref()?.get(self.own_text.clone()?)
    }

    /// The text the nodes of the file `file_id` count their offsets from.
    fn text_of_file(&self, file_id: u32) -> Option<&Arc<SourceText>> {
        match file_id {
            ROOT_FILE_ID => self.loaded_text.as_ref(),
            file_id => self.file_sources.get(file_id as usize)?.as_ref(),
        }
    }

    /// The character offset of the byte at `offset` in the file `file_id`.
    fn char_offset(&self, file_id: u32, offset: usize) -> Result<usize, OutOfMemory> {
        match self.text_of_file(file_id) {
            Some(text) => text.char_offset(offset),
            None => Ok(0),
        }
    }

    /// The name of the file `file_id` stands for, or `None` when that is no file:
    /// the document was read from a string, or without includes.
    fn file_name(&self, file_id: u32) -> Option<Cow<'_, str>> {
        if file_id == ROOT_FILE_ID && !self.root_is_a_file {
            return None;
        }

        let path = self.file_map.get(file_id as usize)?;
        Some(path.to_string_lossy())
    }

    /// The scalar `node` as its file has it, or `None` for one an edit wrote.
    ///
    /// An edit can leave a node with the place of a text that is no longer its
    /// own, so check that this is the text of `node`.
    fn source_of<'a>(&'a self, node: &'a YamlNode) -> Option<&'a str> {
        if let Some(raw) = node.comments().raw {
            return Some(raw);
        }

        let (start, end) = (node.span.offset, node.end_offset);
        if start == end {
            return None;
        }
        self.text_of_file(node.span.file_id)?.get(start..end)
    }

    /// Keep the empty documents of a stream that has no root, and whether it
    /// started with a byte order mark, so the stream re-emits from the tree
    /// with every document its source had. And the text of a stream without
    /// any document, so its comments are written back too.
    pub fn with_rootless_stream(
        mut self,
        empty_documents: Vec<EmptyDocument>,
        text_without_documents: String,
        leading_bom: bool,
    ) -> Self {
        self.rootless_empty_documents = empty_documents;
        self.text_without_documents = text_without_documents;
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
    /// A later one carries it in the tree, and then the stream is written
    /// document by document rather than as the cached source, which has no
    /// such directive.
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

    /// Set whether directory includes read the directories below theirs too
    /// (`OPT_INCLUDE_DIR_RECURSIVE`).
    pub fn with_include_dir_recursive(mut self, recursive: bool) -> Self {
        self.include_dir_recursive = recursive;
        self
    }

    /// Set whether the load reads a missing `!secret`, and a missing
    /// `!env_var`, as null instead of raising.
    pub fn with_missing_kept(mut self, secrets: bool, env_vars: bool) -> Self {
        self.keeps_missing_secrets = secrets;
        self.keeps_missing_env_vars = env_vars;
        self
    }

    /// Set whether reads resolve plain timestamp scalars to `date`/`datetime`
    /// (`OPT_TIMESTAMPS` or `OPT_PYYAML_COMPAT`).
    pub fn with_resolve_timestamps(mut self, resolve_timestamps: bool) -> Self {
        self.resolve_timestamps = resolve_timestamps;
        self
    }

    /// Set whether the root was read from a file, whose path is then the first
    /// of the file map.
    pub fn with_root_is_a_file(mut self, root_is_a_file: bool) -> Self {
        self.root_is_a_file = root_is_a_file;
        self
    }

    /// The directory the lookup of a `!secret` written in the file `file_id`
    /// starts in, the way the load finds it. `None` when the file is gone.
    fn secret_lookup_directory(&self, file_id: u32) -> Option<PathBuf> {
        if file_id == ROOT_FILE_ID && !self.root_is_a_file {
            return self.include_base.clone();
        }
        let file = dunce::canonicalize(self.file_map.get(file_id as usize)?).ok()?;
        file.parent().map(Path::to_path_buf)
    }

    /// Whether the `!secret` that read `origin` from the file `from` surely
    /// reads the same secret from the file `to`. See [`finds_same_secret`].
    /// Without an origin the secret was missing, and the question is whether
    /// it surely still is.
    fn reads_same_secret(&self, origin: Option<&SecretOrigin>, from: u32, to: u32) -> bool {
        if from == to {
            return true;
        }
        let Some((from, to)) = self
            .secret_lookup_directory(from)
            .zip(self.secret_lookup_directory(to))
        else {
            return false;
        };

        match origin {
            Some(origin) => self
                .file_map
                .get(origin.file.file_id as usize)
                .is_some_and(|secrets| finds_same_secret(secrets, &from, &to)),
            // The lookup that found nothing went through every directory a
            // lookup from one it climbed past goes through.
            None => from.starts_with(&to),
        }
    }

    /// The error for an alias `*name` at `span` that cannot be detached.
    fn detach_refusal(
        &self,
        py: Python<'_>,
        name: &str,
        span: Span,
        refusal: &DetachRefusal,
    ) -> PyErr {
        let path_of = |file_id: u32| self.file_map.get(file_id as usize);
        let file_of = |file_id: u32| path_of(file_id).map_or_else(String::new, shown_path);

        let message = match refusal {
            DetachRefusal::TooManyNodes => return alias_bomb_error(py, span, &self.file_map),
            DetachRefusal::Secret {
                name: secret,
                file_id,
                merged,
            } => {
                let reason = if *merged {
                    "a directory include merged its entries with others, so the copy cannot \
                     be written with the directive"
                } else {
                    "written in the file of the alias, the directive could read another secret"
                };
                format!(
                    "cannot detach *{}: it holds the '!secret {}' of '{}', and {reason}",
                    shown(name),
                    shown(secret),
                    file_of(*file_id),
                )
            }
            DetachRefusal::Tag { tag, file_id } => format!(
                "cannot detach *{}: it holds a '{}' of '{}', and the %TAG directives of the \
                 alias's document leave no way to write that tag",
                shown(name),
                shown(tag),
                file_of(*file_id),
            ),
        };
        let in_memory = span.file_id == ROOT_FILE_ID && !self.root_is_a_file;
        let error = IncludeError {
            kind: IncludeErrorKind::Invalid,
            message,
            path: path_of(span.file_id).filter(|_| !in_memory).cloned(),
            include_stack: Vec::new(),
            span: Some(span),
        };
        crate::ffi::errors::include_error(py, &error)
    }

    /// Keep the canonical include base of the load, the boundary for write-back.
    pub fn with_include_base(mut self, include_base: Option<PathBuf>) -> Self {
        self.include_base = include_base;
        self
    }

    /// Check that the files `targets` still are inside the include base, before
    /// any of them is written.
    ///
    /// For included files, and for a root file that was inside the base when it
    /// was loaded. A root the caller keeps outside the base is theirs to place.
    pub fn confine_write_back<'a>(
        &self,
        targets: impl IntoIterator<Item = &'a PathBuf>,
    ) -> Result<(), WriteBackError> {
        crate::include::confine_write_back(self.include_base.as_deref(), targets)
    }

    /// Whether `bytes` is what a write-back last wrote to the `secrets.yaml`
    /// at `path`, so there is nothing new to write.
    pub fn is_written_secrets(&self, path: &Path, bytes: &Vec<u8>) -> bool {
        self.written_secrets.get(path) == Some(bytes)
    }

    /// Refuse a write-back when another program changed a `secrets.yaml`
    /// among `targets`. Called before the first write, so none is made then.
    pub fn refuse_stale_secrets<'a>(
        &self,
        secrets: &SecretEdits,
        targets: impl IntoIterator<Item = &'a PathBuf>,
    ) -> Result<(), IncludeError> {
        secrets.refuse_stale(
            &self.file_map,
            self.include_base.as_deref(),
            &self.written_secrets,
            targets,
        )
    }

    /// Keep `bytes`, just written to `path`, when that is a `secrets.yaml`.
    /// Its edits are saved from then on, whatever happens to a later write.
    pub fn note_written_secrets(&mut self, secrets: &SecretEdits, path: &Path, bytes: Vec<u8>) {
        if secrets.has_file(path, &self.file_map) {
            self.written_secrets.insert(path.to_path_buf(), bytes);
            self.saved_secrets
                .keep_written(secrets, path, &self.file_map);
        }
    }

    /// Set the tags the load options resolve, so a tag edit leaves them alone.
    pub fn with_resolve_tags(mut self, resolve_tags: ResolveTags) -> Self {
        self.resolve_tags = resolve_tags;
        self
    }

    /// Refuse a mapping-only call such as `keys()` on a stream of documents,
    /// which is a sequence of them.
    fn single_document(&self, method: &str) -> PyResult<()> {
        if self.nodes.len() == 1 {
            return Ok(());
        }
        Err(pyo3::exceptions::PyTypeError::new_err(format!(
            "{method}() is only available on a single mapping document"
        )))
    }

    /// Refuse a list method (`method`) on a stream of documents: its items
    /// are documents, which these do not add or take.
    fn single_sequence(&self, method: &str) -> PyResult<()> {
        if self.nodes.len() == 1 {
            return Ok(());
        }
        Err(pyo3::exceptions::PyTypeError::new_err(format!(
            "{method}() is only available on a single sequence document"
        )))
    }

    /// The serialized bytes of the root document (verbatim when unmodified),
    /// stamped with a `%YAML 1.2` directive when the document was upgraded.
    ///
    /// After an edit, the source is kept around it. Where an edit cannot be
    /// written into the source, each document of the stream is written as its
    /// own source text, with its edits in it where that holds them and rebuilt
    /// from the tree where it does not.
    /// Deleting a document drops the cached source, and with it that: the
    /// texts were split from the stream as it was loaded.
    fn root_bytes(&self) -> Result<Vec<u8>, OutOfMemory> {
        let bytes = match self.source() {
            Some(source) if !self.directive_edited && !nodes_modified(&self.nodes) => {
                fallible::copy_bytes(source.as_bytes())?
            }
            Some(source) if !self.nodes.is_empty() => {
                let written = match self.source_with_replacements(source)? {
                    Some(written) => written,
                    None => emit_changed_documents_in_place(&self.nodes, self.null_style)?,
                };
                self.laid_out_like_source(written)?
            }
            _ => self.laid_out_like_source(self.emit_nodes()?)?,
        };
        self.stamped(bytes)
    }

    /// `source` with the edits written into it, or `None` when that cannot
    /// hold every change. See [`splice`](super::splice).
    fn source_with_replacements(&self, source: &str) -> Result<Option<Vec<u8>>, OutOfMemory> {
        // The edit of a directive does not show in the text of the values.
        if self.directive_edited {
            return Ok(None);
        }
        let start = self.own_text.as_ref().map_or(0, |own| own.start);
        replace_in_source(&self.nodes, source, start, self.null_style)
    }

    /// The serialized bytes of the root document, always rendered from the
    /// tree, even when it is unmodified and its cached source would do.
    ///
    /// The test suite uses this to run the round-trip emitter over documents
    /// that `to_yaml` would answer from the cache, so a fidelity regression in
    /// the composer or the emitter cannot hide behind it.
    pub fn root_bytes_from_tree(&self) -> Result<Vec<u8>, OutOfMemory> {
        self.stamped(self.laid_out_like_source(self.emit_nodes()?)?)
    }

    /// `bytes`, the document as written after an edit or from the tree, in the
    /// line break of the source, and ending the way the source does. See
    /// [`Self::line_break`] and [`Self::source_ending`].
    fn laid_out_like_source(&self, bytes: Vec<u8>) -> Result<Vec<u8>, OutOfMemory> {
        let bytes = match self.line_break {
            Some(line_break) => with_line_break(bytes, line_break)?,
            None => bytes,
        };

        match &self.source_ending {
            Some(ending) => with_ending(bytes, &self.nodes, ending),
            None => Ok(bytes),
        }
    }

    /// `bytes`, stamped with a `%YAML 1.2` directive when the document was
    /// upgraded.
    ///
    /// A stream without a single document (empty, or only a byte order mark,
    /// comments and blank lines) is left alone: a directive needs a document
    /// to belong to, so stamping one would add a document the source never had.
    fn stamped(&self, mut bytes: Vec<u8>) -> Result<Vec<u8>, OutOfMemory> {
        if self.upgraded && self.has_documents() {
            bytes.try_reserve(MAX_STAMP)?;
            stamp_yaml_1_2(&mut bytes);
        }
        Ok(bytes)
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

    /// How a value freshly assigned into the collection at `path` must be
    /// written, so that it reads back as what was assigned. See
    /// [`Self::write_schema_at`].
    fn scalar_target_at(&self, path: &[PathSeg]) -> ValueTarget {
        self.scalar_target(path, true)
    }

    /// How a value freshly assigned in place of the node at `path` must be
    /// written, see [`Self::scalar_target_at`].
    fn scalar_target_in_place_of(&self, path: &[PathSeg]) -> ValueTarget {
        self.scalar_target(path, false)
    }

    /// How a value assigned at `path` is written, into the node there
    /// (`inside`) or in its place.
    fn scalar_target(&self, path: &[PathSeg], inside: bool) -> ValueTarget {
        self.scalar_target_with(path, inside, None)
    }

    /// How a value assigned as the entry at `entry` of the collection at
    /// `path` is written. Only the content of a directory include tells its
    /// entries apart: each is written in the file it came from.
    fn scalar_target_for_entry(&self, path: &[PathSeg], entry: Option<usize>) -> ValueTarget {
        self.scalar_target_with(path, true, entry)
    }

    /// How a value assigned at `path` is written, see [`Self::scalar_target`]
    /// and [`Self::scalar_target_for_entry`].
    fn scalar_target_with(
        &self,
        path: &[PathSeg],
        inside: bool,
        entry: Option<usize>,
    ) -> ValueTarget {
        let context = written_context(&self.nodes, path, inside, entry);
        let scalars = ScalarTarget {
            double_quotes: self.double_quotes,
            schema: self.write_schema_at(path),
            reading_schemas: self.reading_schemas(path, &context),
            resolve_timestamps: self.resolve_timestamps,
            tag_handles: context.tag_handles(),
            resolve_tags: self.resolve_tags,
            in_flow: context.in_flow,
        };
        ValueTarget {
            scalars,
            landing: None,
        }
    }

    /// `target`, how `value` is written at `slot` of `path` of `root`, with
    /// where that is when `value` holds parsed nodes to copy. The document
    /// stands at `revision`.
    fn landing_target(
        root: &Bound<'_, Self>,
        path: &[PathSeg],
        slot: Slot,
        revision: u64,
        value: &Bound<'_, PyAny>,
        mut target: ValueTarget,
    ) -> ValueTarget {
        if holds_parsed_node(root.py(), value) {
            target.landing = Some(Rc::new(Landing::new(root, path, slot, revision)));
        }
        target
    }

    /// The schemas a value written where `context` says is read under: the
    /// document's, and that of the file it is written in, read on its own
    /// under its own `%YAML` directive, or the load's options without one.
    /// An edit is checked under both, so the file still reads as the
    /// document says on its own: a 1.1 document reads `yes` as a bool, the
    /// 1.2 file it includes reads it as a string.
    ///
    /// How a fresh string is quoted is another matter, see
    /// [`Self::write_schema_at`].
    fn reading_schemas(&self, path: &[PathSeg], context: &WrittenContext<'_>) -> [Schema; 2] {
        let document_schema = self.schema_at(path);
        if !context.included {
            return [document_schema; 2];
        }

        let options_schema = self.options_schema.unwrap_or(self.schema);
        let file_schema = options_schema.for_document(declared_version(context.directives));
        [document_schema, file_schema]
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
                (YamlNodeKind::Sequence(items), PathSeg::Index(step)) => {
                    step.position(items).map(|at| &items[at])
                }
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
            .filter_map(|node| node.source())
            .find_map(|source| included_yaml_11_schema(source, options_schema))
            .unwrap_or(document_schema)
    }

    /// Re-emit the document from the AST: a document without a source, and the
    /// tests through [`Self::root_bytes_from_tree`].
    /// Always as a stream, even for one root: the empty documents around it
    /// are part of the stream, not of the root.
    fn emit_nodes(&self) -> Result<Vec<u8>, OutOfMemory> {
        if self.nodes.is_empty() {
            return emit_rootless_stream(
                &self.rootless_empty_documents,
                &self.text_without_documents,
                self.rootless_leading_bom,
            );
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
        let carried = next.empty_documents_or_default();
        carried.before.splice(0..0, removed.before);
    } else if let Some(last) = nodes.last_mut() {
        let carried = last.empty_documents_or_default();
        carried.after.extend(removed.before);
        carried.after.extend(removed.after);
    }
}

/// The most bytes [`stamp_yaml_1_2`] adds: the directive and a `---`, each
/// with a `\r\n`.
const MAX_STAMP: usize = "%YAML 1.2\r\n---\r\n".len();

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
    // The stamp ends its lines as the text does, which keeps a `\r\n` file
    // in `\r\n` throughout. Read before the `%YAML` line it replaces goes,
    // which can hold the only line break.
    let line_break = first_line_break(buf);

    // Walk the leading lines up to the first document's marker or content. A
    // `%YAML` line is dropped (the canonical 1.2 declaration below replaces it;
    // this also keeps re-stamping idempotent); any other directive (a `%TAG`
    // handle) is kept and skipped over so the marker is found past it, not
    // before it. Inserting `%YAML 1.2\n---\n` ahead of a `%TAG` would strand the
    // handle after a document start and fail to reload. Comment and blank lines
    // are skipped too: a `---` after them is still the first document's marker,
    // and adding another one ahead of them would add a document.
    //
    // A stray `...` among those lines ends no document, but a directive only
    // opens one after it, so the stamp goes past the last such marker.
    let mut cursor = at;
    let mut stamp_at = at;
    loop {
        let rest = &buf[cursor..];
        let line_len = line_length(rest);
        if is_document_end_line(&rest[..line_len]) {
            cursor += line_len;
            stamp_at = cursor;
        } else if rest.starts_with(b"%YAML") {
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
    let mut stamp: Vec<u8> = b"%YAML 1.2".to_vec();
    stamp.extend_from_slice(line_break);
    if !has_marker {
        // No directives precede us here (a directive always carries its own
        // `---`), so the marker can sit right after the version line.
        stamp.extend_from_slice(b"---");
        stamp.extend_from_slice(line_break);
    }
    buf.splice(stamp_at..stamp_at, stamp);
}

/// The first line break in `text`: `\n`, `\r\n`, or a lone `\r`. `\n` when
/// it has none.
fn first_line_break(text: &[u8]) -> &'static [u8] {
    let Some(at) = text.iter().position(|&b| b == b'\n' || b == b'\r') else {
        return b"\n";
    };
    match &text[at..] {
        [b'\r', b'\n', ..] => b"\r\n",
        [b'\r', ..] => b"\r",
        _ => b"\n",
    }
}

/// Whether `line` is a `...` document end marker, alone or before a comment.
fn is_document_end_line(line: &[u8]) -> bool {
    line.strip_prefix(b"...")
        .is_some_and(|rest| is_comment_or_blank_line(rest) && rest.first() != Some(&b'#'))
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
///
/// A view reads through aliases and merge keys the way `to_dict()` does. Its
/// path is the one item access took, not where the node is written: each
/// read follows it again (see [`Contents`]), through whatever alias or merge
/// it passes now. A view whose path passes one addresses a node written
/// elsewhere, shared with every other place that refers to it, so it refuses
/// writes ([`Shared`]).
#[pyclass(name = "YAMLRocksDocumentView", frozen)]
pub struct YAMLRocksDocumentView {
    root: Py<YAMLRocksDocument>,
    path: Vec<PathSeg>,
}

/// How a path reached a node that is written in another part of the document.
#[derive(Debug, Clone)]
enum Shared {
    /// Through the alias `*name`, into the definition `&name`.
    Alias(String),
    /// Through a merge key (`<<`), into the mapping merged in.
    Merge,
}

impl Shared {
    /// The error for a write through a view into a node reached this way.
    fn refusal(&self) -> PyErr {
        let message = match self {
            Self::Alias(name) => {
                let name = shown(name);
                format!(
                    "cannot write through the alias *{name}: the change would land in the \
                     anchored definition &{name} and show up at every alias of it. Edit \
                     &{name} itself, or detach() the alias first to give it its own copy"
                )
            }
            Self::Merge => "cannot write into a value a merge key (<<) brings in: it is \
                 written in the mapping the merge reads from, so the change would land \
                 there. Edit the merged mapping itself, or assign the whole key on \
                 this mapping to override it here (not possible for a key that is a \
                 collection)"
                .to_owned(),
        };
        pyo3::exceptions::PyValueError::new_err(message)
    }
}

/// The error for deleting `key` from a mapping that has it only through a
/// merge key (`<<`): there is no entry of its own to delete.
fn merged_key_refusal(key: &Bound<'_, PyAny>) -> PyErr {
    let key = key
        .repr()
        .map_or_else(|_| "this key".to_owned(), |repr| repr.to_string());
    pyo3::exceptions::PyValueError::new_err(format!(
        "cannot delete {key}: this mapping has it only through a merge key (<<), so \
         there is no entry here to delete. Delete it from the mapping it is merged \
         from, or replace the merge"
    ))
}

/// The error for a change through a cursor on a node a merge key (`<<`)
/// brings in: the node is written in the mapping merged in, and so is the
/// change, for every mapping that merges it.
fn merged_node_refusal() -> PyErr {
    pyo3::exceptions::PyValueError::new_err(
        "cannot change this node: a merge key (<<) brings it in, so it is written in \
         the mapping the merge reads from, and the change would land there. To \
         override it in this mapping only, assign it through item access, like \
         doc[...][key] = value (not possible for a key that is a collection)",
    )
}

#[pymethods]
impl YAMLRocksDocumentView {
    fn __len__(&self, py: Python<'_>) -> PyResult<usize> {
        let doc = read_document(self.root.bind(py))?;
        container_len(py, &doc, &self.path, stale_view)
    }

    /// Iterate a mapping's keys, as `keys()` lists them, or a sequence's
    /// items, as `[]` reads them.
    fn __iter__(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        iterate(py, self.root.bind(py), &self.path, stale_view)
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

    /// Add `value` behind the last item of a sequence, as `list.append`
    /// does. It is written into the source, below the last item.
    fn append(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
        let values = std::slice::from_ref(value);
        insert_items(
            py,
            self.root.bind(py),
            &self.path,
            "append",
            None,
            values,
            stale_view,
        )
    }

    /// Add `value` to a sequence in front of the item at `index`, as
    /// `list.insert` does: a negative index counts from the end, and one
    /// past either end adds it there.
    ///
    /// On a mapping, add the pair `index: value` next to the key the
    /// keyword `before=` or `after=` names, a key of the mapping's own. It
    /// is written into the source on lines of its own: below the pair it
    /// follows, or for a new first pair, right above the old first key.
    #[pyo3(
        signature = (index, value, /, **neighbour),
        text_signature = "($self, index_or_key, value, /, *, before=..., after=...)"
    )]
    fn insert(
        &self,
        py: Python<'_>,
        index: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
        neighbour: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<()> {
        let root = self.root.bind(py);
        let Some(neighbour) = Neighbour::of(neighbour)? else {
            let values = std::slice::from_ref(value);
            return insert_items(
                py,
                root,
                &self.path,
                "insert",
                Some(index),
                values,
                stale_view,
            );
        };
        insert_pair(py, root, &self.path, index, value, &neighbour, stale_view)
    }

    /// Add every value of `values` behind the last item of a sequence, as
    /// `list.extend` does. All of them are converted first, so one that
    /// cannot be leaves the sequence as it was.
    fn extend(&self, py: Python<'_>, values: &Bound<'_, PyAny>) -> PyResult<()> {
        let values = values_to_add(values)?;
        insert_items(
            py,
            self.root.bind(py),
            &self.path,
            "extend",
            None,
            &values,
            stale_view,
        )
    }

    /// Remove the item at `index` (the last by default) from a sequence and
    /// return it as plain data, as `list.pop` does.
    ///
    /// The index is positional, as for a list, so an explicit `None` is no
    /// way to leave it out: it raises `TypeError`.
    #[pyo3(signature = (*args), text_signature = "($self, index=-1, /)")]
    fn pop(&self, py: Python<'_>, args: &Bound<'_, PyTuple>) -> PyResult<Py<PyAny>> {
        let index = pop_index(args)?;
        pop_item(
            py,
            self.root.bind(py),
            &self.path,
            index.as_ref(),
            stale_view,
        )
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

    /// The keys of a mapping, in `to_dict()` order: the keys its merge keys
    /// (`<<`) bring in included.
    fn keys(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let doc = read_document(self.root.bind(py))?;
        Ok(container_keys(py, &doc, &self.path, stale_view)?
            .into_any()
            .unbind())
    }

    /// The values of a mapping, in `keys()` order, each as `[]` reads it.
    fn values(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        container_values(py, self.root.bind(py), &self.path, stale_view)
    }

    /// The `(key, value)` pairs of a mapping, in `keys()` order, each value
    /// as `[]` reads it.
    fn items(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        container_pairs(py, self.root.bind(py), &self.path, stale_view)
    }

    /// The [`YAMLRocksNode`] cursor for this view's node: a metadata-bearing handle
    /// exposing comments, source location, style, anchor, and tag.
    ///
    /// A cursor addresses a node where it is written, so a view reached
    /// through an alias or a merge key gets the cursor of the node in the
    /// definition or the mapping merged in.
    #[getter]
    fn node(&self, py: Python<'_>) -> PyResult<Py<YAMLRocksNode>> {
        let doc = read_document(self.root.bind(py))?;
        let place = Contents::walk(py, &doc, &self.path, stale_view)?.place()?;
        drop(doc);

        Py::new(
            py,
            YAMLRocksNode {
                root: self.root.clone_ref(py),
                path: place.path,
                merged: place.merged,
            },
        )
    }

    /// The resolved plain-Python value of this node (dict/list/scalar).
    fn unwrap(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let doc = read_document(self.root.bind(py))?;
        // The node as written, not resolved: a view at an alias reads the
        // alias, so the read charges what it expands to like any other.
        let contents = Contents::walk(py, &doc, &self.path, stale_view)?;
        node_to_python_with(
            py,
            contents.node,
            contents.reading.schema,
            doc.resolve_timestamps,
            &contents.anchors,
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
        let contents = Contents::walk(py, &doc, &self.path, stale_view)?;
        Ok(node_range(py, contents.node))
    }

    /// Walk every leaf below this view, yielding ``(path, value)`` pairs
    /// relative to this node. A view at an alias is one leaf, its resolved
    /// value, as `doc.walk()` lists it, and aliases of one anchor share one
    /// object there too.
    fn walk(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let doc = read_document(self.root.bind(py))?;
        let contents = Contents::walk(py, &doc, &self.path, stale_view)?;
        let leaves = PyList::empty(py);
        let mut cache = ObjectCache::new();
        let mut reader = NodeReader::data(
            py,
            contents.reading.schema,
            doc.resolve_timestamps,
            &contents.anchors,
            &mut cache,
        );
        collect_leaves(py, contents.node, &mut Vec::new(), &leaves, &mut reader)?;
        Ok(leaves.into_any().unbind())
    }

    /// Serialize just this nested node back to YAML bytes.
    fn to_yaml(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let doc = read_document(self.root.bind(py))?;
        let contents = Contents::walk(py, &doc, &self.path, stale_view)?;
        let bytes = output_bytes(py, &emit_roundtrip_with(contents.node, doc.null_style)?)?;
        Ok(bytes.into_any().unbind())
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
    let py = root.py();
    let Ok(doc) = read_document(root) else {
        return "<in use>";
    };
    Contents::walk(py, &doc, path, stale_view)
        .map_or("<stale>", |contents| node_kind_name(contents.node))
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
///
/// A cursor's path leads to where its node is written. Indexing follows an
/// alias into its definition, and a write there changes the definition, as
/// the cursor says it does. A key a merge key (`<<`) brings in is written in
/// the mapping merged in, while the cursor was asked for it in the mapping
/// that merges it. A write would land somewhere the caller did not point at,
/// so such a cursor, and every cursor below it, reads but refuses to write.
#[pyclass(name = "YAMLRocksNode", frozen)]
pub struct YAMLRocksNode {
    root: Py<YAMLRocksDocument>,
    path: Vec<PathSeg>,
    /// Whether the cursor was reached through a merge key.
    merged: bool,
}

impl YAMLRocksNode {
    /// Fail on a key that is the name of a file: `!include_dir_named` makes its
    /// keys from the files it reads, so there is nowhere to write a change.
    fn refuse_file_name_key(&self, py: Python<'_>) -> PyResult<()> {
        let Some((PathSeg::KeyNode(_), mapping)) = self.path.split_last() else {
            return Ok(());
        };
        let doc = read_document(self.root.bind(py))?;
        let is_file_name = resolve_path(&doc.nodes, mapping)
            .and_then(YamlNode::source)
            .and_then(|source| source.content_source().directory())
            .is_some_and(|directory| directory.form == DirectoryForm::Named);
        match is_file_name {
            true => Err(pyo3::exceptions::PyValueError::new_err(
                "cannot change this key: it is the name of a file that \
                 '!include_dir_named' read. Rename the file instead",
            )),
            false => Ok(()),
        }
    }

    /// A cursor at `path` of `root`, reached without a merge key.
    fn at(root: Py<YAMLRocksDocument>, path: Vec<PathSeg>) -> Self {
        Self {
            root,
            path,
            merged: false,
        }
    }

    /// Fail when a write through this cursor would land in a mapping a merge
    /// key brings in (see [`YAMLRocksNode`]).
    fn writable(&self) -> PyResult<()> {
        if self.merged {
            return Err(merged_node_refusal());
        }
        Ok(())
    }
}

#[pymethods]
impl YAMLRocksNode {
    /// The resolved plain-Python value of this node (scalar, dict, or list).
    #[getter]
    fn value(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let doc = read_document(self.root.bind(py))?;
        let split = split_document(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        let node = split.node().ok_or_else(stale_node)?;
        let anchors = split.anchors().with_files(&doc.file_map);
        node_to_python_with(
            py,
            node,
            doc.schema_at(&self.path),
            doc.resolve_timestamps,
            &anchors,
        )
    }

    /// Replace this node's value, preserving its comments, anchor, and tag.
    /// A value object that carries a tag of its own (`YAMLRocksTag`,
    /// `YAMLRocksScalar(tag=...)`) brings that tag instead.
    ///
    /// On a key this renames it, which leaves handles taken through the old key
    /// stale. A key the mapping has already is refused with a `ValueError`.
    #[setter]
    fn set_value(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<()> {
        self.writable()?;
        self.refuse_file_name_key(py)?;

        let root = self.root.bind(py);
        let (revision, target) = {
            let doc = read_document(root)?;
            resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
            (doc.revision, doc.scalar_target_in_place_of(&self.path))
        };
        // A key is plain data, so no parsed node lands there.
        let is_key = matches!(self.path.last(), Some(PathSeg::KeyNode(_)));
        let target = match is_key {
            true => target,
            false => YAMLRocksDocument::landing_target(
                root,
                &self.path,
                Slot::Itself,
                revision,
                value,
                target,
            ),
        };
        // Converting the value runs its own Python code, which may read this
        // document (or copy it, when the value is a view of it), so it happens
        // with no borrow held.
        // A key stays on one line, so a string written there is no block
        // scalar, and keeps none.
        let own = own_style(value, &target);
        let mut new_val = if is_key && own.is_some() {
            python_to_key_node(py, value, &target)?
        } else {
            python_to_node(py, value, &target)?
        };
        if is_own_place(&target) {
            return Ok(());
        }

        let mut guard = write_unchanged(root, revision)?;
        if keep_restated(py, &guard, &self.path, None, &target, &mut new_val)? {
            return Ok(());
        }
        let own = if is_key {
            refuse_taken_key(&guard, &self.path, value, &new_val, &target)?;
            // A key takes over quotes, but no block style.
            own.filter(|_| {
                resolve_path(&guard.nodes, &self.path).is_some_and(|key| !is_block_scalar(key))
            })
        } else {
            own
        };
        if target.landing.is_some() {
            refuse_too_deep_at(&guard, &self.path, &new_val)?;
        }
        // `refuse_taken_key` has compared a scalar key with its mapping already,
        // without reading all of it.
        let compare_own = is_key && is_collection(&new_val);
        let conflict = replace_read_by_keys(py, &mut guard, &self.path, compare_own, |doc| {
            replace_node_at(doc, &self.path, new_val, own, &target)
        })?;
        match conflict {
            None => {}
            Some(KeyConflict::OwnKey) => return Err(taken_key_refusal(value)),
            Some(conflict) => return Err(conflict.refusal()),
        }
        finish_landing(&mut guard, &target);
        Ok(())
    }

    /// The cursor on the key of this node's entry, or `None` for a node that has
    /// no key: the root, a sequence item, and a key itself.
    ///
    /// It has a position, a style, an anchor and a tag of its own, and is an
    /// alias where the key is written as one (`*name : value`). Of a key the
    /// mapping has twice it is the last one, the entry indexing reads.
    ///
    /// Setting its `value` renames the key in place (see
    /// [`value`](Self::set_value)).
    #[getter]
    fn key(&self, py: Python<'_>) -> PyResult<Option<Py<YAMLRocksNode>>> {
        let doc = read_document(self.root.bind(py))?;
        resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        let Some((PathSeg::Key(step), mapping)) = self.path.split_last() else {
            return Ok(None);
        };

        let mut path = mapping.to_vec();
        path.push(PathSeg::KeyNode(step.clone()));
        let key = YAMLRocksNode {
            root: self.root.clone_ref(py),
            path,
            merged: self.merged,
        };
        Py::new(py, key).map(Some)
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
    /// end (past the closing bracket of a flow collection, at the end of the
    /// last entry of a block collection).
    fn range(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node_range(py, node))
    }

    /// The 0-based byte offset of the node's first source character.
    ///
    /// Together with [`end_offset`](Self::end_offset) this gives the node's exact
    /// source extent, so the original bytes can be sliced directly
    /// (`source[node.offset : node.end_offset]`). It counts the bytes of the
    /// source as UTF-8, so it does not index a Python `str` with other
    /// characters than ASCII.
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
    /// flow collection ends past its closing bracket. A block collection ends
    /// with its last entry.
    #[getter]
    fn end_offset(&self, py: Python<'_>) -> PyResult<usize> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node.end_offset)
    }

    /// The 0-based character offset of the node's first source character.
    ///
    /// With [`end_char_offset`](Self::end_char_offset) this slices the source as
    /// a Python `str`, where [`offset`](Self::offset) slices its bytes.
    #[getter]
    fn char_offset(&self, py: Python<'_>) -> PyResult<usize> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(doc.char_offset(node.span.file_id, node.span.offset)?)
    }

    /// The 0-based character offset just past the node's last source character.
    #[getter]
    fn end_char_offset(&self, py: Python<'_>) -> PyResult<usize> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(doc.char_offset(node.span.file_id, node.end_offset)?)
    }

    /// The path of the source file this node came from. `None` when the
    /// document was not loaded with includes (so there is a single source), and
    /// for a node written in a string, which is no file.
    #[getter]
    fn file(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(doc.file_name(node.span.file_id).map(Cow::into_owned))
    }

    /// The comment trailing this node, or `None`. The returned text has no
    /// leading `#` or surrounding whitespace.
    ///
    /// For a value written on the key's own line this is the comment after it
    /// (`port: 8080  # the http port`). For a block mapping or sequence, whose
    /// value starts on the line below, YAML puts that comment after the key
    /// instead (`servers: # the whole pool`), and it is read there. A sequence
    /// item written under its own dash (`- # note`) works the same way, and a
    /// list written on the line of its dash (`- - 1`) moves below the dash to
    /// make room for one.
    ///
    /// A block mapping or sequence at the root of a document has no such
    /// line: setting a comment on it raises `ValueError`.
    ///
    /// On a value a directive resolved to (`!include*`, `!secret`,
    /// `!env_var`) it is the comment on the directive's line, in the file that
    /// holds the directive.
    #[getter]
    fn comment(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(emit::written_comments(node).inline.map(str::to_owned))
    }

    /// Set or clear the trailing comment. Pass the bare text (no `#`) or `None`.
    /// It is written where YAML puts it for this node: after the value, or after
    /// the `key:`/`-` when the value is a block written on the lines below.
    #[setter]
    fn set_comment(&self, py: Python<'_>, text: Option<String>) -> PyResult<()> {
        self.writable()?;
        self.refuse_file_name_key(py)?;

        let text = inline_comment_text(text)?;
        let mut doc = write_document(self.root.bind(py))?;
        let in_root = written_in_root(&doc.nodes, &self.path);
        let (root, inner) =
            split_document_mut(&mut doc.nodes, &self.path).ok_or_else(stale_node)?;
        // The root of a document, also of one a directory include read: in
        // its own file that value is the root.
        let document_root = inner.is_empty()
            || entry_at(root, inner)
                .is_some_and(|(container, position)| is_member_document(container, position));
        let node = descend_mut(root, inner).ok_or_else(stale_node)?;
        // Setting the comment the node already has is no edit: marking it
        // would re-emit its whole file for nothing.
        if emit::written_comments(node).inline == text.as_deref() {
            return Ok(());
        }

        // A block list or mapping at the root starts on its first entry's
        // line: there is no line of its own to put a comment behind. One a
        // directive resolved to is written as that directive, on a line.
        let has_no_line =
            document_root && node.source().is_none() && node.is_filled_block_collection();
        if has_no_line && text.is_some() {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "cannot set a comment behind a block list or mapping at the root \
                 of a document: it has no line of its own. Set 'comment_before' \
                 for a comment above it",
            ));
        }

        let loaded = node.to_comments();
        change_place_comments(node, |comments| {
            comments.inline = text;
            // A freshly set comment uses default spacing (one space), not
            // whatever alignment padding the previous comment on this node
            // happened to have.
            comments.inline_spaces = 0;
            comments.inline_unspaced = false;
            comments.blanks_behind_inline = Box::default();
            comments.blanks_before_inline = Box::default();
        });
        if mark_comment_modified(node, loaded) && in_root {
            doc.directive_edited = true;
        }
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
        let lines = Trail::new(&doc.nodes, &self.path)
            .and_then(|trail| trail.lines_above())
            .ok_or_else(stale_node)?;
        Ok(join_comment_lines(&lines))
    }

    /// Set or clear the standalone comment above this node. A multi-line string
    /// becomes one comment line per line; `None` removes it.
    #[setter]
    fn set_comment_before(&self, py: Python<'_>, text: Option<String>) -> PyResult<()> {
        self.writable()?;
        self.refuse_file_name_key(py)?;

        let mut doc = write_document(self.root.bind(py))?;
        let in_root = written_in_root(&doc.nodes, &self.path);

        let HeadPlan {
            holder,
            on_first_item,
            own_of_entries,
            blank_below_entries,
            own,
            lands_below_dash,
        } = HeadPlan::of(&doc.nodes, &self.path).ok_or_else(stale_node)?;

        let (node, scope) = match on_first_item {
            Some(item) => first_entry_head_mut(&mut doc.nodes, &self.path[..item]),
            None => resolve_head_mut(&mut doc.nodes, &self.path[..holder]),
        }
        .ok_or_else(stale_node)?;
        let current = if own {
            emit::written_comments(node)
        } else {
            node.comments()
        };

        // Setting the lines this cursor reads is no edit, whatever side of a
        // dash they are stored on. See `set_comment`.
        let lines = split_comment_lines(text, "comment_before")?;
        let read: Vec<&str> = match scope {
            HeadScope::All => current.head.iter().map(|comment| &*comment.text).collect(),
            HeadScope::AboveDash => comment_texts(current.head_above_introducer()).collect(),
            HeadScope::BelowDash => comment_texts(current.head_below_introducer()).collect(),
        };
        let read: Vec<&str> = read
            .into_iter()
            .chain(own_of_entries.iter().map(String::as_str))
            .collect();
        if read == lines {
            return Ok(());
        }

        // Replace only the part this cursor reads, and keep the other side of the
        // dash: the caller never saw it, so overwriting it would delete a comment
        // out from under them.
        let kept: Vec<HeadComment> = match scope {
            HeadScope::All => Vec::new(),
            HeadScope::AboveDash | HeadScope::BelowDash => current
                .head
                .iter()
                .filter(|comment| comment.below_introducer == (scope == HeadScope::AboveDash))
                .cloned()
                .collect(),
        };
        // Without a comment on the dash both sides of it read as one block.
        // When all of it stands below the dash, so does what replaces it.
        let all_below_dash = scope == HeadScope::All
            && !current.head.is_empty()
            && current.head.iter().all(|comment| comment.below_introducer);
        let below_introducer = scope == HeadScope::BelowDash || all_below_dash || lands_below_dash;
        // The new lines go where the old ones were, so the blank lines below
        // the last of those stay. The ones between them went with their lines.
        let blank_below = match scope {
            HeadScope::All => current.head.last(),
            HeadScope::AboveDash => current.head_above_introducer().last(),
            HeadScope::BelowDash => current.head_below_introducer().last(),
        }
        .map(HeadComment::blank_run_after)
        .unwrap_or_default();
        // The last line replaced may be one of a first entry further down.
        let blank_below = blank_below_entries.unwrap_or(blank_below);
        let mut written: Vec<HeadComment> = lines
            .into_iter()
            .map(|text| HeadComment {
                below_introducer,
                set_by_edit: true,
                ..HeadComment::above(text)
            })
            .collect();
        if let Some(last) = written.last_mut() {
            last.set_blank_after(blank_below);
        }
        // Source order: everything above the dash, then everything below it.
        let head: Vec<HeadComment> = if scope == HeadScope::BelowDash {
            kept.into_iter().chain(written).collect()
        } else {
            written.into_iter().chain(kept).collect()
        };

        let loaded = node.to_comments();
        if !own {
            node.set_head_comments(head);
            if node.source().is_some() {
                node.mark_modified();
            } else {
                mark_comment_modified(node, loaded);
            }
        } else {
            change_place_comments(node, |comments| comments.head = head);
            if mark_comment_modified(node, loaded) && in_root {
                doc.directive_edited = true;
            }
        }

        if own_of_entries.is_empty() {
            return Ok(());
        }

        // The new lines replaced these as well.
        let mut directive_edited = false;
        for length in holder..=self.path.len() {
            if let Some((entry, entry_scope)) =
                first_entry_head_mut(&mut doc.nodes, &self.path[..length])
            {
                directive_edited |= clear_own_head(entry, entry_scope);
            }
        }
        if let Some(node) = head_sharing_node_mut(&mut doc.nodes, &self.path) {
            directive_edited |= clear_own_heads_below(node);
        }
        if directive_edited && in_root {
            doc.directive_edited = true;
        }
        Ok(())
    }

    /// The trailing comment line(s) after this node, joined by newlines, or
    /// `None`. For a block collection this is the comment block at the end of the
    /// mapping or sequence, indented with its contents; for a flow collection it
    /// is the one above the closing bracket; for the document root it is the
    /// comment block at the end of the file.
    ///
    /// On a value a directive resolved to it is the directive's own, in the
    /// file that holds the directive.
    #[getter]
    fn comment_after(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(join_foot_comments(emit::written_comments(node).foot))
    }

    /// Set or clear the trailing comment after this node. A multi-line string
    /// becomes one comment line per line; `None` removes it. On a block mapping or
    /// sequence the block is emitted at the collection's own indent, after its
    /// last entry; on a flow collection above its closing bracket, which spreads
    /// it over several lines; on the document root it is a comment at the end of
    /// the file.
    ///
    /// A foot comment only has a well-defined rendered position at the end of a
    /// collection or of the document. Setting one on a scalar (anywhere but the
    /// root) has nowhere to emit, so it is rejected with `ValueError` rather
    /// than stored and silently dropped on re-emit.
    /// Clearing (`None`) is always allowed. A directive is a single line in
    /// the file that holds it, so it takes one only as the document root.
    #[setter]
    fn set_comment_after(&self, py: Python<'_>, text: Option<String>) -> PyResult<()> {
        self.writable()?;
        self.refuse_file_name_key(py)?;

        let setting = text.is_some();
        let foot = split_comment_lines(text, "comment_after")?;
        let mut doc = write_document(self.root.bind(py))?;
        let in_root = written_in_root(&doc.nodes, &self.path);
        let (root, inner) =
            split_document_mut(&mut doc.nodes, &self.path).ok_or_else(stale_node)?;
        // A document root renders a foot for any node kind, and so does the
        // root of a document a directory include read, in its own file.
        // Elsewhere only a collection does (see `renders_foot`), written in
        // this file: a directive there is a single line.
        let document_root = inner.is_empty()
            || entry_at(root, inner)
                .is_some_and(|(container, position)| is_member_document(container, position));
        let node = descend_mut(root, inner).ok_or_else(stale_node)?;
        let renders = document_root || (node.source().is_none() && renders_foot(node));
        if setting && !renders {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "comment_after is only supported on a mapping, a sequence, or the \
                 document root",
            ));
        }
        // Setting the comments already there is no edit. See `set_comment`.
        let written = emit::written_comments(node).foot;
        if written.iter().map(|comment| &*comment.text).eq(&foot) {
            return Ok(());
        }

        let in_brackets = !document_root && node.style == NodeStyle::Flow;
        // The new lines go where the old ones were, so the blank lines above
        // the first of those stay. The ones between them went with their lines.
        // Where the first stood below the `...` of the document, so do they.
        let blank_above = blank_above_foot(written);
        let below_end = written.first().is_some_and(FootComment::is_below_end);
        let mut foot = foot_comments(foot, in_brackets);
        if below_end {
            for comment in &mut foot {
                comment.place = FootPlace::BelowEnd;
            }
        }
        if let Some(first) = foot.first_mut().filter(|_| !in_brackets) {
            first.set_blank_before(blank_above);
        }

        let loaded = node.to_comments();
        change_place_comments(node, |comments| comments.foot = foot);
        if mark_comment_modified(node, loaded) && in_root {
            doc.directive_edited = true;
        }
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
        Ok(node.anchor().map(str::to_owned))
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
        self.writable()?;
        self.refuse_file_name_key(py)?;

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
                "cannot set anchor '&{}' on an alias ('*{}'): an alias stands for \
                 the node it refers to and cannot carry an anchor of its own. Set the anchor \
                 on that node (the alias's `target`), or detach() the alias first.",
                shown(name),
                shown(target)
            )));
        }
        if node.anchor() == name.as_deref() {
            return Ok(());
        }

        if let Some(ref name) = name {
            if let Some(bad) = crate::scanner::first_non_printable(name) {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "invalid anchor name {name:?}: cannot contain the non-printable \
                     character U+{:04X}",
                    bad as u32
                )));
            }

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

            // A YAML 1.1 parser ends the line at any of these, so the name would
            // split there for it and the rest would become document content.
            if let Some(bad) = name.chars().find(|c| YAML_11_LINE_BREAKS.contains(c)) {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "invalid anchor name {name:?}: cannot contain the line break U+{:04X}",
                    bad as u32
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
                        "anchor name '{}' is already used by another node",
                        shown(name)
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
        let old_anchor = node.take_anchor();
        node.set_anchor(name.clone());
        let rebound = can_move_an_alias
            .then(|| first_rebound_alias(document_root, &edited, &before))
            .flatten();
        if let Some(rebound) = rebound {
            let action = match (&old_anchor, &name) {
                (Some(_), Some(new_name)) => {
                    format!("renaming this node's anchor to '&{}'", shown(new_name))
                }
                (Some(_), None) => "clearing this node's anchor".to_owned(),
                (None, Some(new_name)) => {
                    format!("setting anchor '&{}' on this node", shown(new_name))
                }
                // Unreachable: setting no anchor on a node without one
                // returned early above.
                (None, None) => "changing this node's anchor".to_owned(),
            };
            let node = descend_mut(document_root, steps).ok_or_else(stale_node)?;
            node.set_anchor(old_anchor);
            return Err(rebound_alias_error(&action, &rebound, &doc.file_map));
        }

        // The anchor on a value an include directive resolved to is written
        // with the directive, so the change is the including file's.
        let in_root = file_at(document_root, steps).is_none_or(|file_id| file_id == 0);
        let node = descend_mut(document_root, steps).ok_or_else(stale_node)?;
        let comments = node.to_comments();
        let tag = node.tag().cloned();
        if mark_retouched(node, comments, old_anchor, tag, true) && in_root {
            doc.directive_edited = true;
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
        self.writable()?;
        self.refuse_file_name_key(py)?;

        let mut doc = write_document(self.root.bind(py))?;

        // A directive's value is written elsewhere: in the file an include
        // read, or as the argument of `!secret`/`!env_var`. Write-back puts an
        // alias there, where it either means another file's anchor or breaks
        // the tag, so the directive has to go before the node can be an alias.
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        if let Some(source) = node.source() {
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
                    "no anchor '&{}' is defined in this document",
                    shown(&name)
                ))
            })?;
        // `path_precedes` treats an ancestor as preceding its descendant, so an
        // anchored ancestor passes this check. Whether the alias would refer to
        // it, a cycle, is left to the scoped check below: the first definition
        // in the document need not be the one in the alias's file.
        if !path_within(split.document, split.inner, &anchor_path)
            && !path_precedes(split.document, &anchor_path, split.inner)
        {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "anchor '&{}' must be defined before the alias that references it",
                shown(&name)
            )));
        }

        let mappings_reading = mappings_reading(py, &doc, &self.path, true)?;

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
        let old_anchor = node.take_anchor();
        let old_tag = node.take_tag();

        let alias = slot.get(document_root).ok_or_else(stale_node)?;
        let new_alias = edited_nodes(alias);
        let rebound = first_rebound_alias(document_root, &new_alias, &before);
        let resolves = alias_resolves(document_root, alias);
        // Kept as a result until the undo below, which an error needs as well.
        let conflict = match resolves {
            true => find_key_conflict(py, document_root, &mappings_reading),
            false => Ok(None),
        };

        let node = slot.get_mut(document_root).ok_or_else(stale_node)?;
        if rebound.is_some() || !resolves || !matches!(conflict, Ok(None)) {
            node.kind = old_kind;
            node.set_anchor(old_anchor);
            node.set_tag(old_tag);
        }
        if let Some(rebound) = rebound {
            return Err(rebound_alias_error(
                "making this node an alias",
                &rebound,
                &doc.file_map,
            ));
        }
        if !resolves {
            // An anchor completes only after its content, so an alias inside
            // the anchored node can never mean it: expanding it would re-insert
            // that container forever.
            if anchored_ancestor(document_root, steps, &name) {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "anchor '&{}' contains the alias that would reference it, which is a \
                     cycle",
                    shown(&name)
                )));
            }
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "no anchor '&{}' is defined before this node in the document and file it \
                 is written in",
                shown(&name)
            )));
        }
        match conflict? {
            None => {}
            Some(KeyConflict::OwnKey) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "cannot make this key the alias '*{}': the mapping has the key it \
                     stands for already. Delete or rename the other entry first",
                    shown(&name)
                )));
            }
            Some(conflict) => return Err(conflict.refusal()),
        }

        node.mark_modified();
        Ok(())
    }

    /// The node's explicit tag (e.g. `!!str`, `!custom`), or `None`. On a
    /// value a directive resolved to, the directive's tag (`!include`), as
    /// written in the file that holds it.
    #[getter]
    fn tag(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let doc = read_document(self.root.bind(py))?;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        Ok(node.written_tag().map(str::to_owned))
    }

    /// Set this node's tag (`"!custom"`, `"!!str"`), or remove it with
    /// `None`. The tag is written into the source in front of the value,
    /// which stays as it is, and so does an anchor next to it.
    ///
    /// A tag is part of the data, and the node's value follows it: `!!str`
    /// on `5` makes it the string `"5"`, and taking it off again the integer.
    /// So the text has to read as what the tag says: `!!int` on `abc` is
    /// refused, as is a core tag for another kind of node (`!!map` on a
    /// scalar). Refused too, with a `ValueError`: a tag on an alias, a tag
    /// the load options resolve (`!include*` with `OPT_INCLUDES`, `!secret`
    /// with `OPT_SECRETS`, `!env_var` with `OPT_ENV_VAR`), set or taken
    /// away, the merge key tag `!!merge`, a node written as such a directive,
    /// a mapping key, and a tag that would not read back as itself. A named
    /// handle (`!e!x`) needs a `%TAG` directive for it in the document. In a
    /// file that reads under another YAML version than the document, the tag
    /// has to fit as both read it, and a tag only comes off a text both read
    /// alike untagged, or that the file wrote without one.
    #[setter]
    fn set_tag(&self, py: Python<'_>, tag: Option<String>) -> PyResult<()> {
        self.writable()?;
        refuse_in_key(&self.path, "tag")?;

        let mut guard = write_document(self.root.bind(py))?;
        let doc = &mut *guard;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;

        // YAML gives an alias no properties: `!t *x` does not load. Taking
        // away the tag an alias never has is harmless, so only setting fails.
        if let YamlNodeKind::Alias(name) = &node.kind {
            if tag.is_none() {
                return Ok(());
            }
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "cannot set a tag on an alias ('*{}'): an alias stands for the node it \
                 refers to. Set the tag on that node (the alias's `target`), or detach() the \
                 alias first.",
                shown(name)
            )));
        }
        if let Some(source) = node.source() {
            return Err(directive_property_refusal(source, "tag"));
        }

        let context = written_context(&doc.nodes, &self.path, false, None);
        let tag = tag
            .map(|tag| restyle::node_tag(tag, &context.tag_handles()))
            .transpose()
            .map_err(pyo3::exceptions::PyValueError::new_err)?;
        if node.written_tag() == tag.as_ref().map(NodeTag::written) {
            return Ok(());
        }
        let schemas = doc.reading_schemas(&self.path, &context);
        if let Some(reason) = restyle::tag_refusal(node, tag.as_ref(), &schemas, doc.resolve_tags) {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "cannot change the tag of this node: {reason}"
            )));
        }

        let in_root = written_in_root(&doc.nodes, &self.path);
        let node = resolve_path_mut(&mut doc.nodes, &self.path).ok_or_else(stale_node)?;
        let old_tag = node.take_tag();
        node.set_tag(tag);
        let comments = node.to_comments();
        let anchor = node.anchor().map(str::to_owned);
        if mark_retouched(node, comments, anchor, old_tag, true) && in_root {
            doc.directive_edited = true;
        }
        Ok(())
    }

    /// Write this node in another style. For a scalar: `"plain"`, `"single"`,
    /// `"double"`, `"literal"`, `"folded"`, or `"auto"` (the style the value
    /// gets as a new value, whatever style is there now: `"literal"` for a
    /// text over more lines where a block scalar can stand, else plain where
    /// `dumps` writes it plain, else quoted). `"null"` writes an empty
    /// text as no text at all, the way `key: !!str` is written: only where
    /// that reads as the same value, so not for an untagged `''`, which would
    /// read as `None`. Its value stays the same, so a style that would read
    /// as another value (`"5"` written plain), that cannot hold the text (a
    /// line break in single quotes), or that the emitter would trade for
    /// another one where the node is (a block scalar inside a flow
    /// collection) is refused with a `ValueError`. So is an unknown style
    /// name. A collection, or an alias, has no scalar style: setting one is
    /// a `TypeError`.
    ///
    /// A mapping or a sequence takes `"block"`, which writes it and every flow
    /// collection inside it over lines of their own. An empty collection, a
    /// flow collection used as a key, a template placeholder (`{{ name }}`)
    /// and the content of an include stay as they are. Refused with a
    /// `ValueError` are `"block"` inside another flow collection, and `"flow"`
    /// on a block collection.
    #[setter]
    fn set_style(&self, py: Python<'_>, style: String) -> PyResult<()> {
        self.writable()?;
        if matches!(style.as_str(), "block" | "flow") {
            let mut doc = write_document(self.root.bind(py))?;
            let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
            if is_collection(node) {
                return set_collection_style(&mut doc, &self.path, &style);
            }
        }

        // `"null"` is the style an empty value reads as, which only a node
        // can go back to: a value object always has a text.
        let empty = style == "null";
        let wanted = if empty {
            None
        } else {
            crate::ffi::parse_style(Some(&style)).map_err(|_| {
                pyo3::exceptions::PyValueError::new_err(format!(
                    "invalid scalar style {style:?}: expected one of 'auto', 'plain', 'single', \
                     'double', 'literal', 'folded', 'null'"
                ))
            })?
        };

        let mut guard = write_document(self.root.bind(py))?;
        let doc = &mut *guard;
        let node = resolve_path(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        let current = match &node.kind {
            YamlNodeKind::Scalar(_, current) => Some(*current),
            YamlNodeKind::Null => None,
            _ => {
                return Err(pyo3::exceptions::PyTypeError::new_err(format!(
                    "style can only be set on a scalar, not on {}",
                    match node.kind {
                        YamlNodeKind::Alias(_) => "an alias",
                        YamlNodeKind::Sequence(_) => "a sequence",
                        _ => "a mapping",
                    }
                )));
            }
        };
        refuse_in_key(&self.path, "style")?;
        if let Some(source) = node.source() {
            return Err(directive_property_refusal(source, "style"));
        }

        let written = written_context(&doc.nodes, &self.path, false, None);
        let schemas = doc.reading_schemas(&self.path, &written);
        let context = restyle::StyleContext {
            schemas: &schemas,
            resolve_timestamps: doc.resolve_timestamps,
            in_flow: written.in_flow,
        };
        if empty {
            if current.is_none() {
                return Ok(());
            }
            if let Some(reason) = restyle::empty_refusal(node, context) {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "cannot write this node as an empty value: {reason}"
                )));
            }
            let node = resolve_path_mut(&mut doc.nodes, &self.path).ok_or_else(stale_node)?;
            rewrite_scalar(node, YamlNodeKind::Null);
            return Ok(());
        }
        let style = match wanted {
            Some(style) => style,
            // An empty value has no text to write in a style of its own.
            None if current.is_none() => return Ok(()),
            None => {
                let write_schema = doc.write_schema_at(&self.path);
                restyle::auto_style(node, doc.double_quotes, write_schema, context).ok_or_else(
                    || {
                        pyo3::exceptions::PyValueError::new_err(
                            "no style can write this scalar so that it reads back as the same value",
                        )
                    },
                )?
            }
        };
        if current == Some(style) {
            return Ok(());
        }
        if let Some(reason) = restyle::style_refusal(node, style, context) {
            let described = match style {
                ScalarStyle::SingleQuoted => "single-quoted",
                ScalarStyle::DoubleQuoted => "double-quoted",
                other => other.name(),
            };
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "cannot write this node as a {described} scalar: {reason}"
            )));
        }

        let node = resolve_path_mut(&mut doc.nodes, &self.path).ok_or_else(stale_node)?;
        let text = match &node.kind {
            YamlNodeKind::Scalar(text, _) => text.clone(),
            _ => String::new(),
        };
        rewrite_scalar(node, YamlNodeKind::Scalar(text, style));
        Ok(())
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
                YAMLRocksNode::at(self.root.clone_ref(py), split.path_to(inner)),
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
                    YAMLRocksNode::at(self.root.clone_ref(py), split.path_to(inner)),
                )
            })
            .collect()
    }

    /// Replace an alias (`*name`) with an independent deep copy of the anchor it
    /// points at, returning the new `YAMLRocksNode`. The copy carries the anchored node's
    /// styles and comments but no anchor of its own, and any aliases inside it
    /// are expanded, so editing it no longer affects the original. A `!secret`
    /// or `!env_var` in it stays a directive. Raises if this node is not an
    /// alias, raises the alias bomb error when the copy would hold more than a
    /// million nodes, and refuses a `!secret` that could read another secret
    /// from the alias's file.
    fn detach(&self, py: Python<'_>) -> PyResult<Py<YAMLRocksNode>> {
        self.writable()?;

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
        // A copy is written out node by node, so one that aliases repeat past
        // the budget is refused, as `loads()` refuses an alias bomb.
        let file_id = node.span.file_id;
        let place = DetachedPlace {
            handles: written_context(&doc.nodes, &self.path, false, None).tag_handles(),
            reads_same_secret: &|from, origin| doc.reads_same_secret(origin, from, file_id),
        };
        let mut clone = detached_clone(target, &refs, &place)
            .map_err(|refusal| doc.detach_refusal(py, &name, node.span, &refusal))?;
        // The copy nests inside every collection around the alias in the
        // file it is written in, and aliases in it can nest it deeper than
        // anything written. Refuse what the parser would refuse to read back
        // from that file, before the document changes.
        let split = split_document(&doc.nodes, &self.path).ok_or_else(stale_node)?;
        let enclosing = holders_in_file(&split.document[0], split.inner, file_id);
        if enclosing + nesting_depth(&clone) > crate::limits::MAX_DEPTH {
            return Err(crate::ffi::errors::parse_error(
                py,
                &crate::parser::nesting_too_deep(node.span),
                &doc.file_map,
            ));
        }
        // The copy is written where the alias is, whichever file the
        // definition came from: an anchor set on it, or an alias made inside
        // it, belongs to that file.
        place_in_file(&mut clone, file_id);
        let directive_edited =
            mark_place_modified(&mut clone) && written_in_root(&doc.nodes, &self.path);

        // An alias used as a key is stepped to by its own key node; the copy
        // replacing it is a key node of its own, so the cursor returned steps
        // to that one. Such a copy is a scalar: no cursor stands on a key that
        // reads as a collection.
        let mut path = self.path.clone();
        if let Some(PathSeg::KeyNode(step)) = path.last_mut() {
            if let Some(copy) = KeyStep::of(&clone, step.reading) {
                *step = copy.at(step.last_seen);
            }
        }

        let (document_root, steps) =
            split_document_mut(&mut doc.nodes, &self.path).ok_or_else(stale_node)?;
        if let Some(id) = item_id_at(document_root, steps) {
            clone.take_over_item_id(id);
        }
        let slot = descend_mut(document_root, steps).ok_or_else(stale_node)?;
        clone.start_in_place_of(slot);
        // The copy of an alias an edit added is as new as the alias was.
        if slot.is_added() {
            clone.set_source_place(Some(Box::new(SourcePlace::Added)));
        }
        *slot = clone;
        doc.directive_edited |= directive_edited;
        Py::new(py, YAMLRocksNode::at(self.root.clone_ref(py), path))
    }

    /// Index into a child by mapping key or sequence index, returning its
    /// `YAMLRocksNode`. Indexing an alias transparently follows it to the anchor it
    /// points at, so the child is a live handle into the shared definition.
    /// A key a merge key (`<<`) brings in is read too, but its cursor refuses
    /// writes (see [`YAMLRocksNode`]). Scalars have no children, so indexing
    /// one raises.
    fn __getitem__(&self, py: Python<'_>, key: &Bound<'_, PyAny>) -> PyResult<Py<YAMLRocksNode>> {
        // The child is found the way `[]` on a view finds it, any Python code
        // of the key's running with no borrow held.
        let found = look_up(
            py,
            self.root.bind(py),
            &self.path,
            key,
            false,
            stale_node,
            |_, contents, child| {
                let in_sequence = contents.is_sequence();
                Ok(match child {
                    Some(child) if child.kept.is_some() => return Err(kept_has_no_node()),
                    Some(child) => Ok(contents.place_of(child)?),
                    None => Err(in_sequence),
                })
            },
        )?;
        let place = found.map_err(|in_sequence| missing_child(in_sequence, key))?;

        Py::new(
            py,
            YAMLRocksNode {
                root: self.root.clone_ref(py),
                path: place.path,
                merged: self.merged || place.merged,
            },
        )
    }

    fn __contains__(&self, py: Python<'_>, key: &Bound<'_, PyAny>) -> PyResult<bool> {
        contains_child(py, self.root.bind(py), &self.path, key, stale_node)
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

/// The `comment_before` lines `comments` hold for the part `scope` addresses,
/// without the `#`. The single definition shared by the cursor and the tree
/// snapshot.
pub(crate) fn head_comment_lines(comments: CommentsView<'_>, scope: HeadScope) -> Vec<String> {
    match scope {
        HeadScope::All => comments
            .head
            .iter()
            .map(|comment| comment.text.to_string())
            .collect(),
        HeadScope::AboveDash => comment_texts(comments.head_above_introducer())
            .map(str::to_owned)
            .collect(),
        HeadScope::BelowDash => comment_texts(comments.head_below_introducer())
            .map(str::to_owned)
            .collect(),
    }
}

/// The comments of `comments` above a node that a cursor with `scope` reads.
fn head_comments(comments: CommentsView<'_>, scope: HeadScope) -> Vec<&HeadComment> {
    match scope {
        HeadScope::All => comments.head.iter().collect(),
        HeadScope::AboveDash => comments.head_above_introducer().collect(),
        HeadScope::BelowDash => comments.head_below_introducer().collect(),
    }
}

/// The text of each of `comments`, without the `#`.
fn comment_texts<'a>(
    comments: impl IntoIterator<Item = &'a HeadComment>,
) -> impl Iterator<Item = &'a str> {
    comments.into_iter().map(|comment| &*comment.text)
}

/// Join stored comment lines (text without `#`) for return to Python.
pub(crate) fn join_comment_lines(lines: &[String]) -> Option<String> {
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

/// Join the comments below a node, one per line, for return to Python: those
/// inside a flow collection's brackets first, as they are written.
pub(crate) fn join_foot_comments(comments: &[FootComment]) -> Option<String> {
    let lines: Vec<&str> = comments.iter().map(|comment| &*comment.text).collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The line breaks only a YAML 1.1 reader honors (NEL, LS, PS). This library
/// does not break lines on them, but PyYAML does, so one inside a comment would
/// end it there and turn the rest of the text into document content.
const YAML_11_LINE_BREAKS: [char; 3] = ['\u{85}', '\u{2028}', '\u{2029}'];

/// Refuse comment text holding a character no YAML document can hold raw. A
/// comment has no escapes, so it would be emitted as it is and the document
/// would not load again. `attribute` names the comment in the message.
fn refuse_non_printable(text: &str, attribute: &str) -> PyResult<()> {
    match crate::scanner::first_non_printable(text) {
        Some(bad) => Err(pyo3::exceptions::PyValueError::new_err(format!(
            "{attribute} cannot contain the non-printable character U+{:04X}",
            bad as u32
        ))),
        None => Ok(()),
    }
}

/// Validate a user-supplied inline comment. It must stay on one line: a line
/// break would end the comment and emit the rest as document content (`k: v #
/// a\nnot: comment` adds a `not` key), so any break is a `ValueError`, and so is
/// a non-printable character.
pub(crate) fn inline_comment_text(text: Option<String>) -> PyResult<Option<String>> {
    let Some(text) = text else {
        return Ok(None);
    };

    if text.contains(['\n', '\r']) || text.contains(YAML_11_LINE_BREAKS) {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "an inline comment cannot contain a line break; use comment_before or \
             comment_after for a multi-line comment",
        ));
    }
    refuse_non_printable(&text, "comment")?;

    Ok(Some(text))
}

/// Split a user-supplied comment string into stored lines, one per line. Every
/// YAML line break separates lines (`\r\n`, a lone `\r`, and `\n`), so none can
/// survive inside a line and turn the rest of it into document content. The
/// YAML 1.1-only breaks are rejected rather than guessed at, and non-printable
/// characters are rejected too. `attribute` is the name the caller set it by.
pub(crate) fn split_comment_lines(text: Option<String>, attribute: &str) -> PyResult<Vec<String>> {
    let Some(text) = text else {
        return Ok(Vec::new());
    };

    if text.contains(YAML_11_LINE_BREAKS) {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "a comment cannot contain NEL, LS, or PS line breaks; use \\n to \
             separate comment lines",
        ));
    }
    refuse_non_printable(&text, attribute)?;

    Ok(text
        .replace("\r\n", "\n")
        .split(['\n', '\r'])
        .map(str::to_owned)
        .collect())
}

/// The foot comments of a node, one per line of `lines`. `in_brackets` says
/// they go above the closing bracket of a flow collection.
pub(crate) fn foot_comments(
    lines: impl IntoIterator<Item = String>,
    in_brackets: bool,
) -> Vec<FootComment> {
    let foot_comment = if in_brackets {
        FootComment::in_brackets
    } else {
        FootComment::below
    };
    lines.into_iter().map(foot_comment).collect()
}

/// Whether the emitter renders a node's foot comment in place: after the last
/// entry of a non-empty block mapping or sequence, or above the closing bracket
/// of a flow one. An empty collection in block style emits inline, with no foot
/// position. The document root is handled separately by its caller, since its
/// foot renders for any node kind.
pub(crate) fn renders_foot(node: &YamlNode) -> bool {
    match &node.kind {
        YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_) if node.style == NodeStyle::Flow => {
            true
        }
        YamlNodeKind::Mapping(pairs) => !pairs.is_empty(),
        YamlNodeKind::Sequence(items) => !items.is_empty(),
        _ => false,
    }
}

// -- Path navigation --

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
/// The emitter renders a head comment above a node, but where it is *stored*
/// depends on position: for a mapping value the comment above its key normally
/// lives on the key node, except the very first key of a mapping, whose leading
/// comment the composer attaches to the enclosing mapping (which is rendered
/// just above that first key). This returns whichever node actually holds it, so
/// `comment_before` reads and writes the same place the emitter renders.
///
/// Returning both together is deliberate: deciding the scope separately means a
/// second copy of this walk, and the two then disagree about which node a path
/// reached.
fn resolve_head<'a>(
    roots: impl Into<Roots<'a>>,
    path: &[PathSeg],
) -> Option<(&'a YamlNode, HeadScope)> {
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
            // above the first key); any later pair carries its own, and so
            // does the first one between braces.
            let idx = step.position(pairs)?;
            let on_mapping =
                idx == 0 && !first_key_holds_its_head(parent_node, stands_in_flow(root, parent));
            if on_mapping {
                Some((parent_node, head_scope_of_parent(parent, parent_node)))
            } else {
                Some((&pairs[idx].0, HeadScope::All))
            }
        }
        // A sequence element holds its own head comment, and owns the block
        // above its dash; a key node holds its own with nothing to divide.
        // Above the first item of a block sequence the lines are the
        // sequence's, as they are the mapping's above a first key.
        Some((step @ PathSeg::Index(_), parent)) => {
            let parent_node = descend(root, parent)?;
            if is_first_block_entry(root, parent, parent_node, step) {
                return Some((parent_node, head_scope_of_parent(parent, parent_node)));
            }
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
    if is_sequence_item && has_comment_on_its_dash(mapping) {
        HeadScope::BelowDash
    } else {
        HeadScope::All
    }
}

/// The scope for a cursor addressing a sequence item itself. Without a comment
/// on its dash there is no dividing line, so the item owns its whole block.
pub(crate) fn head_scope_of_item(item: &YamlNode) -> HeadScope {
    if has_comment_on_its_dash(item) {
        HeadScope::AboveDash
    } else {
        HeadScope::All
    }
}

/// The nodes a path leads through, found in one walk down: what a cursor
/// reads above its node depends on the collections around it.
struct Trail<'a, 'p> {
    roots: Roots<'a>,
    path: &'p [PathSeg],
    /// The steps of `path` below the root of its document.
    steps: &'p [PathSeg],
    /// `nodes[count]` is the node the first `count` of `steps` lead to.
    nodes: Vec<&'a YamlNode>,
    /// `in_flow[count]` is whether that node is written between brackets
    /// (see [`stands_in_flow`]).
    in_flow: Vec<bool>,
}

impl<'a, 'p> Trail<'a, 'p> {
    /// The trail of `path`, or `None` for a path that leads nowhere.
    fn new(roots: impl Into<Roots<'a>>, path: &'p [PathSeg]) -> Option<Self> {
        let roots = roots.into();
        let split = split_document(roots, path)?;

        let root = split.document.first()?;
        let mut nodes = Vec::with_capacity(split.inner.len() + 1);
        let mut in_flow = Vec::with_capacity(split.inner.len() + 1);
        nodes.push(root);
        in_flow.push(enters_flow(root, false));
        for (count, step) in split.inner.iter().enumerate() {
            let node = child_ref(nodes[count], step)?;
            nodes.push(node);
            in_flow.push(enters_flow(node, in_flow[count]));
        }

        Some(Self {
            roots,
            path,
            steps: split.inner,
            nodes,
            in_flow,
        })
    }

    /// The length of the start of the path that its first `count` steps
    /// make: the steps that select the document come before them.
    fn length_of(&self, count: usize) -> usize {
        self.path.len() - self.steps.len() + count
    }

    /// The start of the path that its first `count` steps make.
    fn path_of(&self, count: usize) -> &'p [PathSeg] {
        &self.path[..self.length_of(count)]
    }

    /// The first entry of a block collection the first `count` steps lead
    /// to, with the part of the entry's own head comments that stands above
    /// it: the key of a first pair, or a first item. `None` when they lead
    /// anywhere else.
    ///
    /// A load has no lines there, as it gives them to the collection (see
    /// [`resolve_head`]). An edit can leave some: the entry was second until
    /// the one above it was deleted, or it is a copy that brought its
    /// comments.
    fn first_entry(&self, count: usize) -> Option<(&'a YamlNode, HeadScope)> {
        let step = self.steps.get(count.checked_sub(1)?)?;
        if matches!(step, PathSeg::KeyNode(_)) {
            return None;
        }

        if self.in_flow[count - 1] {
            return None;
        }

        let collection = self.nodes[count - 1];
        own_head_of_first_entry(collection, step_position(collection, step)?)
    }

    /// How many steps lead to the node that holds the lines the cursor
    /// reads first.
    ///
    /// The first entry of a block collection reads the collection's. When
    /// that collection is itself the first item of a block sequence, without
    /// a comment on its dash to divide them, its lines are that sequence's in
    /// turn, and so on up: in `- - a: 1` one block of comment lines stands
    /// above all three.
    fn holder(&self) -> usize {
        let mut count = self.steps.len();
        while self.shares_lines_of_item_around(count) {
            count -= 1;
        }

        count
    }

    /// Whether the first `count` steps lead to the first entry of a
    /// collection that is the first item of a block sequence in turn, and
    /// reads the lines above that item.
    fn shares_lines_of_item_around(&self, count: usize) -> bool {
        count >= 2
            && matches!(self.steps[count - 2], PathSeg::Index(_))
            && self.first_entry(count).is_some()
            && self
                .first_entry(count - 1)
                .is_some_and(|(item, _)| shares_its_head(item))
    }

    /// Where a first comment for the cursor goes: how many steps lead to the
    /// node that holds it, and whether it stands below the dash of that
    /// node.
    ///
    /// It goes on the line right above the cursor's node. Up the entries that
    /// share that line, a sequence the emitter writes below its own dash
    /// (`- !tag\n  - 1`) ends it: the line above its first item is below
    /// that dash.
    fn place_of_first_comment(&self) -> (usize, bool) {
        let mut count = self.steps.len();
        loop {
            if self.is_first_item_below_the_dash_of_its_sequence(count) {
                return (count, true);
            }
            if !self.shares_lines_of_item_around(count) {
                return (count, false);
            }
            count -= 1;
        }
    }

    /// Whether the head comments a cursor at the first `count` steps reads
    /// are held by the node it addresses: a sequence item or a document
    /// root. A mapping value's are held by its key, and those of the first
    /// entry of a block collection by the collection, and neither is ever a
    /// directive. Only a node holding its own reads a directive's comments,
    /// when a directive resolved to it.
    fn head_is_own(&self, count: usize) -> bool {
        !matches!(self.path_of(count).last(), Some(PathSeg::Key(_)))
            && self.first_entry(count).is_none()
    }

    /// The lines the holder at the first `count` steps has for the cursor.
    fn lines_of_holder(&self, count: usize) -> Option<Vec<String>> {
        let (node, scope) = resolve_head(self.roots, self.path_of(count))?;
        let comments = if self.head_is_own(count) {
            emit::written_comments(node)
        } else {
            node.comments()
        };

        Some(head_comment_lines(comments, scope))
    }

    /// The comments the first entries along the path hold above themselves,
    /// from the one the first `count` steps lead to on, and then the ones
    /// below the path that stand above the same line.
    fn own_comments_from(&self, count: usize) -> Vec<&'a HeadComment> {
        let mut comments: Vec<&HeadComment> = (count..=self.steps.len())
            .filter_map(|count| self.first_entry(count))
            .flat_map(|(entry, scope)| head_comments(emit::written_comments(entry), scope))
            .collect();

        // The first entry of a document root or a sequence item can read the
        // lines above it as that node does. A mapping value stands below its
        // key, which divides the two.
        let node = self.nodes[self.steps.len()];
        let shares = match self.steps.last() {
            None => root_shares_its_head(node),
            Some(PathSeg::Index(_)) => shares_its_head(node),
            Some(_) => false,
        };
        if shares && !self.in_flow[self.steps.len()] {
            comments.extend(own_comments_below(node));
        }

        comments
    }

    /// The comment lines the cursor reads above its node, without the `#`.
    fn lines_above(&self) -> Option<Vec<String>> {
        let holder = self.holder();
        let mut lines = self.lines_of_holder(holder)?;
        lines.extend(comment_texts(self.own_comments_from(holder)).map(str::to_owned));

        Some(lines)
    }

    /// Whether the first `count` steps lead to the first item of a block
    /// sequence that is itself a sequence item and is written on a line
    /// below its dash, as `- !tag\n  - 1` is.
    fn is_first_item_below_the_dash_of_its_sequence(&self, count: usize) -> bool {
        let Some([PathSeg::Index(_), PathSeg::Index(_)]) =
            count.checked_sub(2).map(|start| &self.steps[start..count])
        else {
            return false;
        };

        let sequence = self.nodes[count - 1];
        matches!(sequence.kind, YamlNodeKind::Sequence(_))
            && emit::compact_first_item(sequence).is_none()
            && shares_its_head(sequence)
            && self.first_entry(count).is_some()
    }

    /// The first item that holds every line the cursor reads, all of them
    /// below its dash, as how many steps lead to it. The holder at the first
    /// `holder` steps has none for the cursor then, and neither has any
    /// other entry along the path or below it.
    fn item_with_all_lines_below_its_dash(&self, holder: usize) -> Option<usize> {
        let mut with_lines = (holder..=self.steps.len()).filter(|&count| {
            self.first_entry(count)
                .is_some_and(|(entry, _)| !emit::written_comments(entry).head.is_empty())
        });
        let (item, None) = (with_lines.next()?, with_lines.next()) else {
            return None;
        };

        let (entry, _) = self.first_entry(item)?;
        let all_below_its_dash = emit::written_comments(entry)
            .head_above_introducer()
            .next()
            .is_none();
        let none_elsewhere = self.lines_of_holder(holder)?.is_empty()
            && self.own_comments_from(self.steps.len() + 1).is_empty();

        (all_below_its_dash && none_elsewhere).then_some(item)
    }
}

/// Where the setter of `comment_before` puts its lines, and which it
/// replaces. Worked out before the first change, as lengths of the path.
struct HeadPlan {
    /// The start of the path that leads to the node the lines are set on.
    /// The first entries from there on are cleared of their own lines, which
    /// the new ones replace as well.
    holder: usize,
    /// The start of the path that leads to the first item the lines are set
    /// on instead: all of them stand below its dash, as in
    /// `-\n  # note\n  7`, where they stay.
    on_first_item: Option<usize>,
    /// The lines of the first entries that the new ones replace.
    own_of_entries: Vec<String>,
    /// The blank lines below the last of those lines, which stay below the
    /// new ones.
    blank_below_entries: Option<BlankRun>,
    /// Whether the node holds its own lines (see [`Trail::head_is_own`]).
    own: bool,
    /// Whether a first comment goes below the dash of the sequence that
    /// holds it (see [`Trail::place_of_first_comment`]).
    lands_below_dash: bool,
}

impl HeadPlan {
    /// The plan for the cursor at `path`, or `None` for a stale path.
    ///
    /// The first entry of a block collection reads the lines above it from
    /// the collection, and behind those its own. All of them are set as the
    /// collection's, where a load finds them.
    fn of(roots: &DocumentTree, path: &[PathSeg]) -> Option<Self> {
        let trail = Trail::new(roots, path)?;

        let (holder, lands_below_dash) = if trail.lines_above()?.is_empty() {
            trail.place_of_first_comment()
        } else {
            (trail.holder(), false)
        };
        let on_first_item = trail.item_with_all_lines_below_its_dash(holder);
        // Lines that stay on their item are replaced there, not cleared.
        let own_of_entries = match on_first_item {
            Some(_) => Vec::new(),
            None => trail.own_comments_from(holder),
        };

        Some(Self {
            holder: trail.length_of(holder),
            on_first_item: on_first_item.map(|item| trail.length_of(item)),
            blank_below_entries: own_of_entries.last().map(|last| last.blank_run_after()),
            own_of_entries: comment_texts(own_of_entries).map(str::to_owned).collect(),
            own: on_first_item.is_some() || trail.head_is_own(holder),
            lands_below_dash,
        })
    }
}

/// Whether the first entry of `item`, a sequence item, reads the lines above
/// the item: nothing on its dash divides them, and they are not the lines of
/// a file it was included from.
pub(crate) fn shares_its_head(item: &YamlNode) -> bool {
    !has_comment_on_its_dash(item) && item.source().is_none()
}

/// Whether `item`, a sequence item, is written with a comment on its dash
/// and its content below, as `- # note\n  a: 1` is. A loaded item records
/// that. A block collection that got its comment from an edit does not, and
/// is written that way all the same: the comment has no other place. Only a
/// sequence that stays on the line of its dash (`- - 1`) is written without
/// it.
fn has_comment_on_its_dash(item: &YamlNode) -> bool {
    let comments = emit::written_comments(item);
    let below_its_dash = item.source().is_none()
        && item.is_filled_block_collection()
        && emit::compact_first_item(item).is_none();

    comments.inline.is_some() && (comments.inline_before_value || below_its_dash)
}

/// Whether the first entry of `root`, the root of a document, reads the lines
/// above the root. A root that an include directive resolved to has the
/// directive's lines above it, and its first entry the included file's.
pub(crate) fn root_shares_its_head(root: &YamlNode) -> bool {
    root.source().is_none()
}

/// The node at `path`, if its first entry can read the lines above it as the
/// node itself does: a document root, or a sequence item (see
/// [`shares_its_head`]).
fn head_sharing_node_mut<'a>(
    roots: &'a mut [YamlNode],
    path: &[PathSeg],
) -> Option<&'a mut YamlNode> {
    let (root, inner) = split_document_mut(roots, path)?;
    let is_item = match inner.last() {
        None => false,
        Some(PathSeg::Index(_)) => true,
        _ => return None,
    };
    if stands_in_flow(root, inner) {
        return None;
    }

    let node = descend_mut(root, inner)?;
    let shares = if is_item {
        shares_its_head(node)
    } else {
        root_shares_its_head(node)
    };
    shares.then_some(node)
}

/// The lines the first entries below `node` hold above themselves, where
/// they are written above the line `node` starts on: in `- - a: 1` the first
/// entry of each collection in turn. Shared by the path-based cursor and the
/// tree snapshot.
pub(crate) fn own_lines_below(node: &YamlNode) -> Vec<String> {
    comment_texts(own_comments_below(node))
        .map(str::to_owned)
        .collect()
}

/// The comments [`own_lines_below`] reads.
fn own_comments_below(node: &YamlNode) -> Vec<&HeadComment> {
    let mut comments = Vec::new();
    let mut collection = node;
    while let Some((entry, scope)) = own_head_of_first_entry(collection, 0) {
        // A key is as far down as the line goes.
        if matches!(collection.kind, YamlNodeKind::Mapping(_)) {
            comments.extend(head_comments(emit::written_comments(entry), scope));
            break;
        }

        // What stands below the dash of an item is below the line of
        // everything around it.
        comments.extend(emit::written_comments(entry).head_above_introducer());
        if !passes_lines_above_its_dash(entry) {
            break;
        }
        collection = entry;
    }

    comments
}

/// Whether the lines the first entry of `item`, a sequence item, holds above
/// itself are written above the dash of the item, where everything around
/// the item reads them too. Only a sequence the emitter writes on the line
/// of its dash (`- - 1`) has them there: anything else has them below the
/// dash, where they are the item's alone.
pub(crate) fn passes_lines_above_its_dash(item: &YamlNode) -> bool {
    let nothing_below_dash = emit::written_comments(item)
        .head_below_introducer()
        .next()
        .is_none();

    emit::compact_first_item(item).is_some() && nothing_below_dash && shares_its_head(item)
}

/// Remove the lines [`own_lines_below`] reads. Reports whether a directive's
/// comments changed.
fn clear_own_heads_below(node: &mut YamlNode) -> bool {
    let mut directive_edited = false;
    let mut collection = node;
    while own_head_of_first_entry(collection, 0).is_some() {
        let entry = match &mut collection.kind {
            YamlNodeKind::Mapping(pairs) => {
                return directive_edited | clear_own_head(&mut pairs[0].0, HeadScope::All);
            }
            YamlNodeKind::Sequence(items) => &mut items[0],
            _ => break,
        };
        directive_edited |= clear_own_head(entry, HeadScope::AboveDash);

        if !passes_lines_above_its_dash(entry) {
            break;
        }
        collection = entry;
    }

    directive_edited
}

/// Remove the part of the head comments of `entry` that `scope` reads.
/// Reports whether a directive's comments changed.
fn clear_own_head(entry: &mut YamlNode, scope: HeadScope) -> bool {
    if head_comment_lines(emit::written_comments(entry), scope).is_empty() {
        return false;
    }

    let loaded = entry.to_comments();
    change_place_comments(entry, |comments| {
        comments.head.retain(|comment| match scope {
            HeadScope::All => false,
            HeadScope::AboveDash => comment.below_introducer,
            HeadScope::BelowDash => !comment.below_introducer,
        });
    });

    mark_comment_modified(entry, loaded)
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
            let in_flow = stands_in_flow(root, parent);
            let parent_node = descend_mut(root, parent)?;
            // Mirror [`resolve_head`]: the entry the step lands on, and the
            // first pair's head comment lives on the mapping node.
            let idx = match &parent_node.kind {
                YamlNodeKind::Mapping(pairs) => step.position(pairs),
                _ => return None,
            }?;
            if idx == 0 && !first_key_holds_its_head(parent_node, in_flow) {
                let scope = head_scope_of_parent(parent, parent_node);
                Some((parent_node, scope))
            } else if let YamlNodeKind::Mapping(pairs) = &mut parent_node.kind {
                Some((&mut pairs[idx].0, HeadScope::All))
            } else {
                None
            }
        }
        Some((step @ PathSeg::Index(_), parent)) => {
            let in_flow = stands_in_flow(root, parent);
            let parent_node = descend_mut(root, parent)?;
            if !in_flow && step_position(parent_node, step) == Some(0) {
                let scope = head_scope_of_parent(parent, parent_node);
                return Some((parent_node, scope));
            }
            child_ref_mut(parent_node, step).map(|node| {
                let scope = head_scope_of_item(node);
                (node, scope)
            })
        }
        Some((PathSeg::KeyNode(_), _)) => {
            descend_mut(root, inner).map(|node| (node, HeadScope::All))
        }
        Some((PathSeg::Document { .. }, _)) => None,
    }
}

/// Whether the first key of `mapping` holds the comment lines above it, given
/// whether the mapping is written between brackets (`in_flow`).
///
/// In a block mapping those lines are the mapping's. Between braces they
/// stand below the `{`, and the lines of the mapping are the ones above it.
/// A pair without braces (`[a: 1]`) has no `{` to divide the two.
pub(crate) fn first_key_holds_its_head(mapping: &YamlNode, in_flow: bool) -> bool {
    in_flow && value_of_pair_without_braces(mapping).is_none()
}

/// Whether `step` lands on the first entry of `collection`, a block
/// collection that `steps` lead to from `root`. The lines above that entry
/// are the collection's.
fn is_first_block_entry(
    root: &YamlNode,
    steps: &[PathSeg],
    collection: &YamlNode,
    step: &PathSeg,
) -> bool {
    !stands_in_flow(root, steps) && step_position(collection, step) == Some(0)
}

/// Whether the node `steps` lead to from `root` is written between brackets:
/// it is a flow collection, or it stands inside one. A list or mapping that
/// an edit put inside a flow collection is written that way whatever its
/// own style says.
fn stands_in_flow(root: &YamlNode, steps: &[PathSeg]) -> bool {
    let mut in_flow = enters_flow(root, false);
    let mut node = root;
    for step in steps {
        let Some(child) = child_ref(node, step) else {
            break;
        };
        in_flow = enters_flow(child, in_flow);
        node = child;
    }

    in_flow
}

/// Whether `node` is written between brackets, given whether the node
/// around it is (see [`stands_in_flow`]). The content of an include
/// directive is written in its own file, outside any brackets around the
/// directive.
pub(crate) fn enters_flow(node: &YamlNode, in_flow: bool) -> bool {
    (in_flow && node.source().is_none()) || node.is_flow_collection()
}

/// The entry at `position` of `collection` with the scope of its own head
/// comments, if it is the first entry of a block collection (see
/// [`Trail::first_entry`]). Shared by the path-based cursor and the tree
/// snapshot, which knows the position while it walks.
pub(crate) fn own_head_of_first_entry(
    collection: &YamlNode,
    position: usize,
) -> Option<(&YamlNode, HeadScope)> {
    if collection.style != NodeStyle::Block || position != 0 {
        return None;
    }

    match &collection.kind {
        YamlNodeKind::Mapping(pairs) => pairs.first().map(|(key, _)| (key, HeadScope::All)),
        YamlNodeKind::Sequence(items) => items.first().map(|item| (item, head_scope_of_item(item))),
        _ => None,
    }
}

/// Mutable counterpart to [`Trail::first_entry`], for the whole of `path`.
fn first_entry_head_mut<'a>(
    roots: &'a mut [YamlNode],
    path: &[PathSeg],
) -> Option<(&'a mut YamlNode, HeadScope)> {
    let (root, inner) = split_document_mut(roots, path)?;
    let (step, parent) = inner.split_last()?;
    let in_flow = stands_in_flow(root, parent);
    let collection = descend_mut(root, parent)?;
    if in_flow || step_position(collection, step) != Some(0) {
        return None;
    }

    match (&mut collection.kind, step) {
        (YamlNodeKind::Mapping(pairs), PathSeg::Key(_)) => Some((&mut pairs[0].0, HeadScope::All)),
        (YamlNodeKind::Sequence(items), PathSeg::Index(_)) => {
            let scope = head_scope_of_item(&items[0]);
            Some((&mut items[0], scope))
        }
        _ => None,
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

/// The document roots a path is followed in, and the tree that keeps an index
/// of their anchors when they are a round-trip document's own.
#[derive(Clone, Copy)]
pub(crate) struct Roots<'a> {
    nodes: &'a [YamlNode],
    tree: Option<&'a DocumentTree>,
}

impl<'a> Roots<'a> {
    /// The anchors of the document at `document`.
    fn anchors(&self, document: usize) -> AnchorMap<'a> {
        match self.tree {
            Some(tree) => AnchorMap::of_document(tree, document),
            None => build_anchor_map(&self.nodes[document..=document]),
        }
    }
}

impl<'a> From<&'a DocumentTree> for Roots<'a> {
    fn from(tree: &'a DocumentTree) -> Self {
        Self {
            nodes: tree,
            tree: Some(tree),
        }
    }
}

impl<'a> From<&'a [YamlNode]> for Roots<'a> {
    fn from(nodes: &'a [YamlNode]) -> Self {
        Self { nodes, tree: None }
    }
}

impl<'a> From<&'a Vec<YamlNode>> for Roots<'a> {
    fn from(nodes: &'a Vec<YamlNode>) -> Self {
        Self::from(nodes.as_slice())
    }
}

/// A path split at the document it addresses.
struct DocumentPath<'a, 'p> {
    /// The roots the path was split in.
    roots: Roots<'a>,
    /// The position among them of the addressed document.
    index: usize,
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

    /// The anchors of the addressed document.
    fn anchors(&self) -> AnchorMap<'a> {
        self.roots.anchors(self.index)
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
                        .source()
                        .and_then(|inner| included_yaml_11_schema(inner, options_schema)),
                    _ => None,
                })
            }),
        Some(Included::Secret(origin)) => own(&origin.file.directives),
        // A plain include keeps nothing of its file's stream: no directive.
        None if source.target_file_id.is_some() => own(&[]),
        None => None,
    }
}

/// Split `path` at the document of `roots` it addresses (see [`document_index`]).
fn split_document<'a, 'p>(
    roots: impl Into<Roots<'a>>,
    path: &'p [PathSeg],
) -> Option<DocumentPath<'a, 'p>> {
    let roots = roots.into();
    let (index, selecting) = document_index(roots.nodes.len(), path)?;
    let (prefix, inner) = path.split_at(selecting);
    let root = roots.nodes.get(index)?;
    if !alias_keys_hold(root, inner, || roots.anchors(index)) {
        return None;
    }

    Some(DocumentPath {
        roots,
        index,
        document: std::slice::from_ref(root),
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
    let (root, inner) = (roots.get_mut(index)?, &path[selecting..]);
    let holds = alias_keys_hold(root, inner, || build_anchor_map(std::slice::from_ref(root)));
    holds.then_some((root, inner))
}

/// Whether each step of `steps` below the document root `root` made from an
/// alias key (`*k : v`) still lands on an alias that reads as the key it was
/// made for. A step finds its entry by the key node's origin, and an alias
/// key reads as whatever its definition reads as now, so a definition
/// rewritten since (`k: &k a` made `b`) leaves the step leading to an entry
/// with another key. Such a path is stale.
///
/// A path that does not lead anywhere is left to the walk that follows it to
/// fail, and so is a view's path past an alias or a merge, which only
/// [`Contents`] follows, checking the same thing as it goes.
///
/// `anchors` gives the document's anchors, only asked for when there is such a
/// step.
fn alias_keys_hold<'a>(
    root: &'a YamlNode,
    steps: &[PathSeg],
    anchors: impl FnOnce() -> AnchorMap<'a>,
) -> bool {
    let is_alias_key =
        |step: &PathSeg| matches!(step, PathSeg::Key(key) | PathSeg::KeyNode(key) if key.alias_key);
    if !steps.iter().any(is_alias_key) {
        return true;
    }

    let anchors = anchors();
    let mut node = root;
    for step in steps {
        if let (YamlNodeKind::Mapping(pairs), PathSeg::Key(key) | PathSeg::KeyNode(key)) =
            (&node.kind, step)
        {
            let holds = key
                .position(pairs)
                .is_none_or(|position| alias_key_holds(key, &pairs[position].0, &anchors));
            if !holds {
                return false;
            }
        }

        let Some(child) = child_ref(node, step) else {
            return true;
        };
        node = child;
    }
    true
}

/// Whether `key_node`, the key the step `step` lands on, still reads as the
/// key the step was made for. Only a step made from an alias key needs the
/// check: [`KeyStep::position`] reads every other key itself.
fn alias_key_holds(step: &KeyStep, key_node: &YamlNode, anchors: &AnchorMap<'_>) -> bool {
    !step.alias_key
        || anchors
            .definition(key_node)
            .is_some_and(|definition| step.key.matches(definition, step.reading))
}

/// The node a path addresses, together with the one-root slice of the document
/// it sits in (for the anchor map that resolves its aliases).
fn resolve_in_document<'a>(
    roots: impl Into<Roots<'a>>,
    path: &[PathSeg],
) -> Option<(&'a [YamlNode], &'a YamlNode)> {
    let split = split_document(roots, path)?;
    Some((split.document, split.node()?))
}

pub(crate) fn resolve_path<'a>(
    roots: impl Into<Roots<'a>>,
    path: &[PathSeg],
) -> Option<&'a YamlNode> {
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

/// The file a value written at `path` of `roots` lands in, and whether it
/// lands inside a flow collection there: into the node at `path` (`inside`),
/// as an entry of it, or in place of that node.
///
/// The content of an include directive is written in the file it was read
/// from, under that file's directives and outside any flow collection around
/// the directive. A directory include reads several files, each with
/// directives of its own: an entry of its content goes by those of the
/// document that holds it, and one an edit added by none.
fn written_context<'a>(
    roots: &'a [YamlNode],
    path: &[PathSeg],
    inside: bool,
    entry: Option<usize>,
) -> WrittenContext<'a> {
    let Some(split) = split_document(roots, path) else {
        return WrittenContext::default();
    };
    let root = &split.document[0];
    let mut holders = vec![root];
    for step in split.inner {
        let Some(child) = holders.last().and_then(|node| child_ref(node, step)) else {
            break;
        };
        holders.push(child);
    }
    if !inside {
        holders.pop();
    }

    let mut directives: &[String] = root.directives();
    let mut included = false;
    let mut in_flow = false;
    for (depth, holder) in holders.into_iter().enumerate() {
        if let Some(source) = holder.source() {
            let content = source.content_source();
            included = true;
            in_flow = false;
            // Each file a directory include read has directives of its own:
            // those of the file the entry the next step lands in is written
            // in (see [`member_context`]).
            directives = match content.directory() {
                Some(directory) => {
                    let position = match split.inner.get(depth) {
                        Some(step) => step_position(holder, step),
                        None => entry,
                    };
                    let context = position.and_then(|position| {
                        let position = directory.file_position(holder, position)?;
                        let (document, within) = directory.document_holding(position)?;
                        Some(member_context(document, within))
                    });
                    let (member_directives, member_in_flow) = context.unwrap_or((&[], false));
                    in_flow = member_in_flow;
                    member_directives
                }
                None => content.file_directives(),
            };
        }
        if holder.style == NodeStyle::Flow && is_collection(holder) {
            in_flow = true;
        }
    }
    WrittenContext {
        directives,
        included,
        in_flow,
    }
}

/// Where a value is written: the file, and whether inside a flow collection
/// there (see [`written_context`]).
#[derive(Default)]
struct WrittenContext<'a> {
    /// The directives of the file the value is written in.
    directives: &'a [String],
    /// Whether that file is one an include directive read, which reads on
    /// its own under its own directives.
    included: bool,
    /// Whether the value is written inside a flow collection.
    in_flow: bool,
}

impl WrittenContext<'_> {
    /// The `%TAG` handles a tag written there resolves under.
    fn tag_handles(&self) -> TagHandles {
        restyle::tag_handles(self.directives)
    }
}

/// The directives an entry of a directory include is written under, the one
/// at `within` among those of the file's `document`, and whether it is
/// written inside a flow collection. A `_merge` document spreads the entries
/// of its root, which can be a flow collection, or a directive: the entries
/// are then written in the file at the end of its chain, under that file's
/// directives, or in a file of the directory that directive reads.
fn member_context(mut document: &MemberDocument, mut within: usize) -> (&[String], bool) {
    loop {
        let DocumentLayout::Merged { shell, .. } = &document.layout else {
            return (&document.stream.directives, false);
        };
        let in_flow = shell.style == NodeStyle::Flow && is_collection(shell);
        let Some(source) = shell.source() else {
            return (&document.stream.directives, in_flow);
        };

        let content = source.content_source();
        let Some(directory) = content.directory() else {
            return (content.file_directives(), in_flow);
        };
        let Some((nested, position)) = directory.document_holding(within) else {
            return (&[], in_flow);
        };
        (document, within) = (nested, position);
    }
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
            ancestor.source().is_none()
                && ancestor.span.file_id == file_id
                && ancestor.anchor() == Some(name)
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
        (YamlNodeKind::Sequence(items), PathSeg::Index(step)) => {
            step.position(items).map(|position| &items[position])
        }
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
        (YamlNodeKind::Sequence(items), PathSeg::Index(step)) => {
            let position = step.position(items)?;
            Some(&mut items[position])
        }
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
// in the `dict` that `to_dict()` returns. A collection key reads as a `tuple`
// there, so a `tuple` finds it, by Python `==`, and no other key is compared
// with one. On a duplicate key the last occurrence wins,
// the entry `loads()` keeps. Every way in (`[]`, `get()`, `in`, a write, a
// delete, the node cursor) matches through [`KeyLookup`], and the path step it
// takes to the entry is that entry's own [`KeyStep`], so following the path
// later lands on the very entry the lookup found.

/// How a key is matched against the keys of one mapping.
enum KeyLookup<'k> {
    /// A key whose identity is known without running any Python code, matched
    /// in Rust.
    Known(KnownKey<'k>),
    /// Any other key, compared with Python `==` against each key as it reads.
    /// Building this costs one Python object per key on every call, which
    /// only keys that are not an exact `str`, `int`, `bool`, `float` or
    /// `None` pay.
    Object(ObjectKeys),
}

/// The kind of key of a mapping a key that is not a [`KnownKey`] is compared
/// with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ComparedKeys {
    /// Scalar and null keys.
    Scalars,
    /// Collection keys, for an exact `tuple`, which equals no scalar.
    Collections,
    /// Both, for a `tuple` subclass, whose own `__eq__` can equal anything.
    All,
}

impl ComparedKeys {
    /// What `key` is compared with. A collection key reads as a `tuple`, so
    /// only a `tuple` is worth converting one for.
    fn of(key: &Bound<'_, PyAny>) -> Self {
        if key.is_exact_instance_of::<PyTuple>() {
            Self::Collections
        } else if key.is_instance_of::<PyTuple>() {
            Self::All
        } else {
            Self::Scalars
        }
    }
}

/// The keys a key that is not a [`KnownKey`] is compared with, converted to
/// Python under the borrow so the comparisons can run after it is released.
struct ObjectKeys {
    /// Each of the [`ComparedKeys`] of the mapping itself, by its position in
    /// the mapping.
    explicit: Vec<(usize, Py<PyAny>)>,
    /// Where a key equal to `"<<"` leads, which neither list holds: see
    /// [`MergeString`].
    merge_string: MergeStringAt,
    /// The pairs a delete by a key equal to `"<<"` removes.
    merge_string_removes: Vec<usize>,
    /// The pairs an insert next to a key equal to `"<<"` goes by.
    merge_string_neighbours: Vec<usize>,
}

impl ObjectKeys {
    /// Whether `key` is looked up as `"<<"`: where `"<<"` leads somewhere,
    /// and the key equals it. Runs the key's `__eq__`.
    fn is_merge_string(&self, key: &Bound<'_, PyAny>) -> PyResult<bool> {
        Ok(self.merge_string != MergeStringAt::Absent && key.eq("<<")?)
    }
}

/// A key matched in Rust.
enum KnownKey<'k> {
    /// An exact `str`, by far the most common, borrowed from the Python key.
    Text(&'k str),
    /// An exact `int`, `bool`, `float` or `None`.
    Id(KeyId),
}

impl<'k> KnownKey<'k> {
    /// The key with the identity `id`. A string is matched as text, so
    /// `"<<"` reaches a merge directive as it does for a Python `str`.
    fn of(id: &'k KeyId) -> Self {
        match id {
            KeyId::Scalar(ScalarKey::Str(text)) => Self::Text(text),
            id => Self::Id(id.clone()),
        }
    }

    /// The identity a mapping key has when it is this key.
    fn identity(&self) -> KeyIdentity<'_> {
        match self {
            Self::Text(text) => KeyIdentity::Scalar(ScalarKey::Str(Cow::Borrowed(text))),
            Self::Id(id) => id.clone(),
        }
    }

    /// Whether the mapping key `key_node` is this key in a document read
    /// under `reading`.
    fn matches(&self, key_node: &YamlNode, reading: Reading) -> bool {
        match self {
            Self::Text(text) => reads_as_str(key_node, text, reading),
            Self::Id(id) => id.matches(key_node, reading),
        }
    }

    /// [`matches`](Self::matches), reading an alias key (`*k : v`) as the
    /// definition it refers to, as `to_dict()` reads it.
    fn matches_entry(
        &self,
        key_node: &YamlNode,
        reading: Reading,
        anchors: &AnchorMap<'_>,
    ) -> bool {
        match key_node.kind {
            YamlNodeKind::Alias(_) => anchors
                .definition(key_node)
                .is_some_and(|definition| self.matches(definition, reading)),
            _ => self.matches(key_node, reading),
        }
    }

    /// The position of the pair of `pairs` this key addresses: the last one
    /// with this key, the one `to_dict()` keeps. `"<<"` leads where
    /// [`MergeString`] says, and to no pair of the mapping's own when that is
    /// an entry a merge brings in.
    ///
    /// This is the hot loop of a lookup in a mapping without an index (see
    /// [`Contents::own_position`]): a key spelled differently is ruled out on
    /// its text alone, and only an alias key costs more.
    fn last_in<'a>(
        &self,
        pairs: &'a [(YamlNode, YamlNode)],
        reading: Reading,
        anchors: &AnchorMap<'a>,
    ) -> Option<usize> {
        match self {
            Self::Text("<<") => MergeString::of(pairs, reading, anchors).own_position(pairs),
            Self::Text(text) => Self::last_text_in(text, pairs, reading, anchors),
            Self::Id(_) => pairs
                .iter()
                .rposition(|(key_node, _)| self.matches_entry(key_node, reading, anchors)),
        }
    }

    /// [`last_in`](Self::last_in) for the string `text`, without the merge
    /// directive `"<<"` falls back to.
    ///
    /// A string key is by far the most common lookup, and the scan is the hot
    /// loop of every one, so it runs in two steps. The scan only rules out
    /// what cannot be `text` on sight, a scalar spelled otherwise, with one
    /// comparison and no call. Each key it stops at (a scalar spelled `text`,
    /// or any other kind of key, like an alias) then takes the full check,
    /// and a miss resumes the scan where it stopped.
    fn last_text_in(
        text: &str,
        pairs: &[(YamlNode, YamlNode)],
        reading: Reading,
        anchors: &AnchorMap<'_>,
    ) -> Option<usize> {
        let mut end = pairs.len();
        loop {
            let candidate =
                pairs[..end]
                    .iter()
                    .rposition(|(key_node, _)| match &key_node.kind {
                        YamlNodeKind::Scalar(lexeme, _) => lexeme == text,
                        _ => true,
                    })?;
            if KnownKey::Text(text).matches_entry(&pairs[candidate].0, reading, anchors) {
                return Some(candidate);
            }
            end = candidate;
        }
    }

    /// Every position of `pairs` that holds this key, in order, as
    /// [`last_in`](Self::last_in) matches it (for `"<<"`, see
    /// [`MergeString::removes`]).
    fn all_in<'a>(
        &self,
        pairs: &'a [(YamlNode, YamlNode)],
        reading: Reading,
        anchors: &AnchorMap<'a>,
    ) -> Vec<usize> {
        if let Self::Text("<<") = self {
            return MergeString::of(pairs, reading, anchors).removes(pairs, reading, anchors);
        }

        pairs
            .iter()
            .enumerate()
            .filter(|(_, (key_node, _))| self.matches_entry(key_node, reading, anchors))
            .map(|(position, _)| position)
            .collect()
    }
}

impl<'k> KeyLookup<'k> {
    /// Prepare to match `key` against `pairs` of a document read under
    /// `reading`, whose anchors are `anchors`. Fails where `to_dict()` would:
    /// on a key Python refuses to build (a decimal integer past
    /// `sys.get_int_max_str_digits()`), or a collection key that aliases
    /// repeat past the read's copy budget.
    fn new<'a>(
        py: Python<'_>,
        key: &'k Bound<'_, PyAny>,
        pairs: &'a [(YamlNode, YamlNode)],
        reading: Reading,
        anchors: &AnchorMap<'a>,
    ) -> PyResult<Self> {
        if let Some(text) = exact_text(key) {
            return Ok(Self::Known(KnownKey::Text(text)));
        }
        if let Some(id) = exact_key_id(key) {
            return Ok(Self::Known(KnownKey::Id(id)));
        }

        // Every key that reads as `"<<"`, a merge directive included, is
        // looked up as `"<<"` is (see `MergeString`), so neither list has one.
        let is_merge_string_key = |key_node: &YamlNode| {
            is_ast_merge_key(key_node, anchors) || is_merge_string(key_node, reading, anchors)
        };
        let own_keys = pairs
            .iter()
            .enumerate()
            .filter(|(_, (key_node, _))| !is_merge_string_key(key_node))
            .map(|(position, (key_node, _))| (position, key_node));
        let explicit = object_keys(py, ComparedKeys::of(key), own_keys, reading, anchors)?;

        let merge_string = MergeString::of(pairs, reading, anchors);
        Ok(Self::Object(ObjectKeys {
            explicit,
            merge_string: merge_string.at(pairs),
            merge_string_removes: merge_string.removes(pairs, reading, anchors),
            merge_string_neighbours: merge_string.neighbours(pairs, reading, anchors),
        }))
    }
}

/// Each key the mapping at `path` of `root` has only through its merge keys
/// that `key`, which is not a [`KnownKey`], is compared with, by its
/// [rank](RankedEntry::rank) and converted to Python. In the order a lookup
/// tries them: the first that matches is the one `to_dict()` reads.
///
/// Only a lookup the mapping's own keys missed asks for these, so a merged
/// key Python refuses to build (a decimal integer past
/// `sys.get_int_max_str_digits()`) fails no lookup of a key of its own. The
/// document is read again, and must not have changed since `revision`, the
/// one the own keys were matched in.
fn merged_object_keys(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    key: &Bound<'_, PyAny>,
    revision: u64,
    stale: fn() -> PyErr,
) -> PyResult<Vec<(usize, Py<PyAny>)>> {
    let doc = read_unchanged(root, revision)?;
    let contents = Contents::of(py, &doc, path, stale)?;
    let YamlNodeKind::Mapping(pairs) = &contents.node.kind else {
        return Err(stale());
    };
    // Only a mapping with a merge key pays for the keys it merges in.
    if !mapping_has_merge_key(pairs, &contents.anchors) {
        return Ok(Vec::new());
    }

    let (reading, anchors) = (contents.reading, &contents.anchors);
    let merged_keys = merge_walk(pairs, reading, anchors, |entry| {
        // The mapping's own pairs have the lowest ranks, and were compared
        // already.
        entry.rank >= pairs.len() && !is_merge_string_entry(entry, reading, anchors)
    })
    .by_rank()
    .into_iter()
    .map(|entry| (entry.rank, entry.key));
    object_keys(py, ComparedKeys::of(key), merged_keys, reading, anchors)
}

/// Convert the `compared` keys among `keys` to Python, as `to_dict()` keys a
/// `dict` by them, keeping each one's position. An alias key converts as the
/// definition it reads as. A null key (`~: x`, or the key `doc[None] = x` adds)
/// is matched too, so assigning or deleting it again finds the pair it made.
fn object_keys<'a>(
    py: Python<'_>,
    compared: ComparedKeys,
    keys: impl Iterator<Item = (usize, &'a YamlNode)>,
    reading: Reading,
    anchors: &AnchorMap<'a>,
) -> PyResult<Vec<(usize, Py<PyAny>)>> {
    let (schema, resolve_timestamps) = (reading.schema, reading.resolve_timestamps);
    // A scalar key resolves no alias, so it converts without the anchors. One
    // that carries an anchor would have the whole document indexed for nothing.
    let no_anchors = AnchorMap::empty();
    let mut cache = ObjectCache::new();
    let mut converted = Vec::new();
    for (position, key_node) in keys {
        let definition = resolved(key_node, anchors);
        let value = match definition.kind {
            YamlNodeKind::Scalar(..) | YamlNodeKind::Null
                if compared != ComparedKeys::Collections =>
            {
                node_to_python_with(py, definition, schema, resolve_timestamps, &no_anchors)?
            }
            YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_)
                if compared != ComparedKeys::Scalars =>
            {
                node_to_python_key(
                    py,
                    key_node,
                    schema,
                    resolve_timestamps,
                    anchors,
                    &mut cache,
                )?
            }
            _ => continue,
        };
        converted.push((position, value));
    }
    Ok(converted)
}

/// The AST of a document, as [`ranked_entries`] walks it.
struct MergedNodes<'m, 'a> {
    reading: Reading,
    anchors: &'m AnchorMap<'a>,
}

impl<'a> WalkTree<'a> for MergedNodes<'_, 'a> {
    type Node = YamlNode;

    fn is_merge_key(&self, key: &'a YamlNode) -> bool {
        is_ast_merge_key(key, self.anchors)
    }

    fn definition(&self, value: &'a YamlNode) -> &'a YamlNode {
        resolved(value, self.anchors)
    }

    fn source(&self, value: &'a YamlNode) -> WalkSource<'a, YamlNode> {
        match &value.kind {
            YamlNodeKind::Mapping(pairs) => MergeSource::Mapping(pairs),
            YamlNodeKind::Sequence(items) => MergeSource::List { items, place: () },
            YamlNodeKind::Scalar(..) | YamlNodeKind::Null
                if !reads_as_null(value, self.reading) =>
            {
                MergeSource::Unmergeable(value)
            }
            // An alias that refers to nothing reads as null too.
            _ => MergeSource::Nothing,
        }
    }
}

/// Whether the scalar or empty node `node` reads as null. A tag can make an
/// empty value something else (`<<: !!str` is "").
fn reads_as_null(node: &YamlNode, reading: Reading) -> bool {
    KeyId::of(node, reading) == Some(KeyId::Scalar(ScalarKey::Null))
}

/// `node`, or the definition it refers to when it is an alias.
fn resolved<'a>(node: &'a YamlNode, anchors: &AnchorMap<'a>) -> &'a YamlNode {
    match node.kind {
        YamlNodeKind::Alias(_) => anchors.definition(node).unwrap_or(node),
        _ => node,
    }
}

/// The `wanted` entries the mapping `pairs` has or merges (see
/// [`ranked_entries`]).
///
/// The entries are the document's own nodes: an alias is followed to its
/// definition, never expanded, so a merge of a large anchor costs a walk
/// over its keys and nothing more.
fn merge_walk<'a>(
    pairs: &'a [(YamlNode, YamlNode)],
    reading: Reading,
    anchors: &AnchorMap<'a>,
    wanted: impl Fn(&RankedEntry<'a, YamlNode>) -> bool,
) -> RankedEntries<'a, YamlNode> {
    ranked_entries(&MergedNodes { reading, anchors }, pairs, wanted)
}

/// The entry the mapping `pairs` has through its merge keys for the key that
/// `matches`, the one `to_dict()` reads when the mapping has no such key of its
/// own. A mapping without merge keys pays only for looking for one.
///
/// Not for `"<<"`, which a merge key of the mapping's own can hold too (see
/// [`MergeString`]).
fn merged_entry<'a>(
    pairs: &'a [(YamlNode, YamlNode)],
    reading: Reading,
    anchors: &AnchorMap<'a>,
    matches: impl Fn(&YamlNode) -> bool,
) -> Option<RankedEntry<'a, YamlNode>> {
    if !mapping_has_merge_key(pairs, anchors) {
        return None;
    }

    merge_walk(pairs, reading, anchors, |entry| {
        entry.merged && matches(entry.key)
    })
    .winner()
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
        return Some(KeyId::Scalar(ScalarKey::Null));
    }
    if let Ok(flag) = key.cast_exact::<PyBool>() {
        return Some(KeyId::Scalar(ScalarKey::bool(
            flag.is_true(),
            KeyEquality::Python,
        )));
    }
    if let Ok(number) = key.cast_exact::<PyInt>() {
        if let Ok(number) = number.extract::<i64>() {
            return Some(KeyId::Scalar(ScalarKey::Int(number)));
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
        return Some(KeyId::Scalar(ScalarKey::BigInt(Identity::Big(hex))));
    }
    if let Ok(number) = key.cast_exact::<PyFloat>() {
        let number = number.value();
        return (!number.is_nan())
            .then(|| KeyId::Scalar(ScalarKey::float(number, KeyEquality::Python)));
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

/// The position of the first key in `keys` that `== key`, running each
/// comparison once, in order, until one matches. A comparison that raises is
/// raised, as in [`last_equal`].
fn first_equal(
    py: Python<'_>,
    keys: &[(usize, Py<PyAny>)],
    key: &Bound<'_, PyAny>,
) -> PyResult<Option<usize>> {
    for (position, candidate) in keys {
        if candidate.bind(py).eq(key)? {
            return Ok(Some(*position));
        }
    }
    Ok(None)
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

/// Where a key matched in a container.
enum Match {
    /// The mapping's own pair at this position, or the sequence's item.
    Own(usize),
    /// The entry with this [rank](RankedEntry::rank), brought in by a merge.
    Merged(usize),
    /// Where `"<<"` leads (see [`MergeString`]).
    MergeString,
}

/// What is left to do for a lookup once the document is no longer borrowed.
enum Pending {
    /// Compare the key with these keys, with Python `==`.
    Compare(ObjectKeys),
    /// Turn the key into an index of a sequence of this length, with its own
    /// `__index__`.
    Index(usize),
}

/// Look `key` up in the container at `path` of `root`, the way `[]` reads it,
/// and hand the container and the child found, if any, to `finish`, with the
/// document borrowed. Returns what `finish` returns.
///
/// An alias at `path` is read as the definition it refers to, and a mapping
/// with merge keys has the keys they bring in too, the way `to_dict()` reads
/// them both. With `mapping_only`, a container that is not a mapping finds
/// nothing, and the key is not turned into an index: `in` only asks a mapping.
///
/// A key's own Python code (its `__eq__`, its `__index__`) runs with no
/// borrow held. A position it gives is only meaningful in the tree it was
/// found in, so a write in between fails the lookup rather than reading what
/// moved into that position.
fn look_up<R>(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    key: &Bound<'_, PyAny>,
    mapping_only: bool,
    stale: fn() -> PyErr,
    finish: impl for<'d> FnOnce(&'d YAMLRocksDocument, &Contents<'d>, Option<Child<'d>>) -> PyResult<R>,
) -> Result<R, LookupFailure> {
    // A stale handle is a failed lookup, not a miss: the container itself can
    // no longer be read, so `get()` raises the same error `[]` does.
    let doc = read_document(root)?;
    let pending = {
        let contents = Contents::of(py, &doc, path, stale)?;
        let found = match &contents.node.kind {
            YamlNodeKind::Mapping(pairs) => {
                match KeyLookup::new(py, key, pairs, contents.reading, &contents.anchors)? {
                    KeyLookup::Known(known) => Ok(contents.known_child(&known, pairs)),
                    KeyLookup::Object(keys) => Err(Pending::Compare(keys)),
                }
            }
            YamlNodeKind::Sequence(items) if !mapping_only => {
                if converts_without_python(key) {
                    Ok(index_from_key(key)?
                        .and_then(|index| position_of(index, items.len()))
                        .and_then(|index| contents.child(&Match::Own(index))))
                } else {
                    Err(Pending::Index(items.len()))
                }
            }
            _ => Ok(None),
        };

        match found {
            Ok(child) => return Ok(finish(&doc, &contents, child)?),
            Err(pending) => pending,
        }
    };

    let revision = doc.revision;
    drop(doc);
    let matched = match pending {
        // The mapping's own keys first; `"<<"` only after they miss, so a
        // key is compared with it only when it could be it.
        Pending::Compare(keys) => match last_equal(py, &keys.explicit, key)? {
            Some(position) => Some(Match::Own(position)),
            None if keys.is_merge_string(key)? => Some(Match::MergeString),
            None => {
                let merged = merged_object_keys(py, root, path, key, revision, stale)?;
                first_equal(py, &merged, key)?.map(Match::Merged)
            }
        },
        Pending::Index(len) => index_from_key(key)?
            .and_then(|index| position_of(index, len))
            .map(Match::Own),
    };

    let doc = read_unchanged(root, revision)?;
    let contents = Contents::of(py, &doc, path, stale)?;
    let child = matched.and_then(|matched| contents.child(&matched));
    Ok(finish(&doc, &contents, child)?)
}

/// `index` as a position among `len` items, a negative one counting from the
/// end, as a `list` reads it. `None` when it is out of range.
fn position_of(index: i64, len: usize) -> Option<usize> {
    let len = i64::try_from(len).ok()?;
    let position = if index < 0 { index + len } else { index };
    usize::try_from(position)
        .ok()
        .filter(|&position| (position as u64) < len as u64)
}

/// Read `container[key]` for the container at `path` of `root`: a scalar
/// resolves to plain Python, a mapping or sequence to a [`YAMLRocksDocumentView`]
/// at the child.
fn get_child(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    key: &Bound<'_, PyAny>,
    stale: fn() -> PyErr,
) -> Result<Py<PyAny>, LookupFailure> {
    let found = look_up(py, root, path, key, false, stale, |doc, contents, child| {
        let Some(child) = child else {
            return Ok(Err(contents.is_sequence()));
        };

        let value = contents.read_child(py, root, doc.resolve_timestamps, child)?;
        Ok(Ok(value))
    })?;

    // Naming the key runs its `__str__`, so the error is built only now,
    // with the document no longer borrowed.
    found.map_err(|in_sequence| LookupFailure::Missing(missing_child(in_sequence, key)))
}

/// The error for a cursor asked for a `<<` value no single node holds.
fn kept_has_no_node() -> PyErr {
    pyo3::exceptions::PyValueError::new_err(
        "no node holds this '<<' value: it is what is left of a merge list, or \
         collected from several merge keys (<<), so it reads as a snapshot and \
         has no cursor",
    )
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
    Ok(look_up(py, root, path, key, true, stale, |_, _, child| {
        Ok(child.is_some())
    })?)
}

/// Wrap a node for return to Python: scalars as plain values, containers as
/// live [`YAMLRocksDocumentView`] proxies at `path`.
fn wrap_node(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: Vec<PathSeg>,
    node: &YamlNode,
    anchors: &AnchorMap<'_>,
    schema: Schema,
    resolve_timestamps: bool,
) -> PyResult<Py<PyAny>> {
    // An alias of a collection is a view at the alias, which reads through
    // to the definition (see [`Contents`]); finding the definition is enough
    // to tell, nothing is expanded. An alias of a scalar reads as that
    // scalar.
    let is_view = match &node.kind {
        YamlNodeKind::Alias(_) => anchors.definition(node).is_some_and(is_collection),
        _ => is_collection(node),
    };
    if is_view {
        let view = YAMLRocksDocumentView {
            root: root.clone().unbind(),
            path,
        };
        return Ok(Py::new(py, view)?.into_any());
    }

    node_to_python_with(py, node, schema, resolve_timestamps, anchors)
}

/// What a write or delete of `container[key]` found under its first, shared
/// borrow: the document's settings and revision, and what the container is.
struct Inspection<'k> {
    revision: u64,
    target: ValueTarget,
    /// Whether the container is the content of a directory include, whose
    /// entries are each written in a file of their own.
    of_directory: bool,
    reading: Reading,
    container: Container<'k>,
}

/// The container a write or delete addresses.
enum Container<'k> {
    Mapping(KeyLookup<'k>),
    Sequence {
        len: usize,
    },
    /// A scalar or null: nothing to write into or delete from.
    Leaf,
}

/// Take the first, shared look at the container at `path` of `root`. Runs no
/// Python code of the caller's.
///
/// A path through an alias or a merge key, or to an alias, reaches a node
/// written in another part of the document, shared with every other place
/// that refers to it. A write there would change all of them at once, so it
/// is refused, before anything is converted. Every other path leads to where
/// its node is written, so the write can follow it as it is.
fn inspect<'k>(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    key: &'k Bound<'_, PyAny>,
    stale: fn() -> PyErr,
) -> PyResult<Inspection<'k>> {
    let doc = read_document(root)?;
    let contents = Contents::of(py, &doc, path, stale)?;
    if let Some(shared) = &contents.shared {
        return Err(shared.refusal());
    }

    let container = match &contents.node.kind {
        YamlNodeKind::Mapping(pairs) => Container::Mapping(KeyLookup::new(
            py,
            key,
            pairs,
            contents.reading,
            &contents.anchors,
        )?),
        YamlNodeKind::Sequence(items) => Container::Sequence { len: items.len() },
        _ => Container::Leaf,
    };
    let of_directory = contents
        .node
        .source()
        .is_some_and(|source| source.content_source().directory().is_some());
    Ok(Inspection {
        revision: doc.revision,
        target: doc.scalar_target_at(path),
        of_directory,
        reading: contents.reading,
        container,
    })
}

/// The key node for a new pair keyed by `key`. A key that converts into a
/// collection (a `list`, a `dict`) is refused, as a `dict` refuses it: no
/// lookup by that key finds the pair again (only a `tuple` finds a collection
/// key). Decided by what the key converts to, so the key's own `__hash__` is
/// never called, as on every other path.
fn new_key_node(
    py: Python<'_>,
    key: &Bound<'_, PyAny>,
    target: &ValueTarget,
) -> PyResult<YamlNode> {
    // A list or dict is refused before its contents are converted, so a
    // self-containing one raises the same `TypeError` and not the
    // converter's nesting limit.
    if key.is_instance_of::<PyList>() || key.is_instance_of::<PyDict>() {
        return Err(unhashable_key(key));
    }

    let node = python_to_key_node(py, key, target)?;
    if is_collection(&node) {
        return Err(unhashable_key(key));
    }
    Ok(node)
}

/// The error for assigning to the `tuple` `key` in a mapping without an entry
/// of its own for it. A `tuple` stands for a collection key, but not for how
/// to write one: `('a', 1)` is the sequence `[a, 1]`, `(('a', 1),)` both
/// `[[a, 1]]` and `{a: 1}`. So nothing is added, not even to override an
/// entry a merge key brings in (`merged`).
fn new_collection_key_refusal(key: &Bound<'_, PyAny>, merged: bool) -> PyErr {
    let key = key
        .repr()
        .map_or_else(|_| "this key".to_owned(), |repr| repr.to_string());
    let message = if merged {
        format!(
            "cannot assign to {key}: this mapping has it only through a merge key \
             (<<), and a collection key can't be added this way to override it, as a \
             tuple doesn't say whether it is a sequence or a mapping. Assign to it in \
             the mapping it is merged from"
        )
    } else {
        format!(
            "cannot add {key}: a collection key can't be added this way, as a tuple \
             doesn't say whether it is a sequence or a mapping. Only the value of a \
             collection key the mapping already has can be assigned"
        )
    };
    pyo3::exceptions::PyTypeError::new_err(message)
}

/// Where a write into a mapping lands, as far as the first look tells.
enum PlannedSlot<'k> {
    /// A key matched in Rust, still to be matched under the write borrow, and
    /// the key node a new pair gets when it is not there.
    Known(KnownKey<'k>, Box<YamlNode>),
    /// A slot Python `==` settled before the write borrow.
    Settled(MappingSlot),
}

/// Where a write into a mapping lands.
enum MappingSlot {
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
    styling: Styling,
    stale: fn() -> PyErr,
) -> PyResult<()> {
    replace_in_document(document_root, files, new_val, styling, stale, |root| {
        match &mut descend_mut(root, steps)?.kind {
            YamlNodeKind::Mapping(pairs) => pairs.get_mut(position).map(|(_, value)| value),
            _ => None,
        }
    })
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
    styling: Styling,
    stale: fn() -> PyErr,
    locate: impl for<'a> Fn(&'a mut YamlNode) -> Option<&'a mut YamlNode>,
) -> PyResult<()> {
    let target = locate(document_root).ok_or_else(stale)?;
    if !holds_nested_anchor(target) {
        replace_keeping_metadata(target, new_val, styling);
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
    replace_keeping_metadata(target, new_val, styling);

    let target = locate(document_root).ok_or_else(stale)?;
    let replacing = edited_below(target);
    let Some(rebound) = first_rebound_alias(document_root, &replacing, &before) else {
        return Ok(());
    };
    *locate(document_root).ok_or_else(stale)? = old;
    Err(rebound_alias_error("replacing this node", &rebound, files))
}

/// Whether an anchor is written anywhere below `node` itself.
fn holds_nested_anchor(node: &YamlNode) -> bool {
    // Grow the native stack on demand: the old value is as deep as the input
    // nests. See [`crate::stack`].
    crate::stack::guard(|| match &node.kind {
        YamlNodeKind::Mapping(pairs) => pairs.iter().any(|(key, value)| {
            key.anchor().is_some()
                || value.anchor().is_some()
                || holds_nested_anchor(key)
                || holds_nested_anchor(value)
        }),
        YamlNodeKind::Sequence(items) => items
            .iter()
            .any(|item| item.anchor().is_some() || holds_nested_anchor(item)),
        _ => false,
    })
}

/// Where a write of `key` into the mapping at `path` of `root` lands, as far
/// as the first look, `lookup`, and Python `==` tell. Runs the key's own
/// `__eq__` and converts it, so the caller holds no borrow. `target` is how
/// the mapping's scalars are written, and `revision` the document's revision
/// at the first look.
///
/// A key the mapping has only through a merge key (`<<`) gets a pair of its
/// own, as any other missing key. A `tuple` gets none (see
/// [`new_collection_key_refusal`]).
#[allow(clippy::too_many_arguments)]
fn plan_slot<'k>(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    key: &Bound<'_, PyAny>,
    lookup: KeyLookup<'k>,
    target: &ValueTarget,
    revision: u64,
    stale: fn() -> PyErr,
) -> PyResult<PlannedSlot<'k>> {
    let slot = match lookup {
        KeyLookup::Known(known) => {
            let new_key = match &known {
                // A string that needs quoting under the schema is quoted, so
                // the key reads back as the string it is.
                KnownKey::Text(text) => {
                    assigned_scalar(ResolvedValue::String((*text).to_owned()), target)
                }
                KnownKey::Id(_) => python_to_key_node(py, key, target)?,
            };
            PlannedSlot::Known(known, Box::new(new_key))
        }
        // A key a merge brings in gets an override, as for any key.
        KeyLookup::Object(keys) => match last_equal(py, &keys.explicit, key)? {
            Some(position) => PlannedSlot::Settled(MappingSlot::Replace(position)),
            // `"<<"` where it leads to a pair of the mapping's own; a `"<<"` a
            // merge brings in gets an override, as any key.
            None if keys.is_merge_string(key)? => PlannedSlot::Settled(match keys.merge_string {
                MergeStringAt::Own(position) => MappingSlot::Replace(position),
                _ => MappingSlot::Add(Box::new(new_key_node(py, key, target)?)),
            }),
            None if key.is_instance_of::<PyTuple>() => {
                let merged = merged_object_keys(py, root, path, key, revision, stale)?;
                let is_merged = first_equal(py, &merged, key)?.is_some();
                // The comparisons can have changed what the refusal is about.
                read_unchanged(root, revision)?;
                return Err(new_collection_key_refusal(key, is_merged));
            }
            // No key of the mapping's own matched: add one, building the key
            // node from the Python key so a non-string key (`doc[True] = ...`)
            // emits correctly.
            None => {
                PlannedSlot::Settled(MappingSlot::Add(Box::new(new_key_node(py, key, target)?)))
            }
        },
    };
    Ok(slot)
}

/// The position of the pair the write `slot` plans lands on in the mapping at
/// `path` of `doc`: `None` for a new pair.
///
/// This is the one place that decides it. An entry of a directory's content
/// asks it before the write to know which file's directives the value is
/// written under, and [`settle_slot`] asks it again under the write borrow,
/// after checking nothing changed since. So both get the same answer.
///
/// A key matched in Rust is matched here, with the anchors an alias key reads
/// through. That runs no Python code of the caller's: the key is an exact
/// built-in type.
fn slot_position(
    doc: &YAMLRocksDocument,
    path: &[PathSeg],
    slot: &PlannedSlot<'_>,
    reading: Reading,
    stale: fn() -> PyErr,
) -> PyResult<Option<usize>> {
    if let PlannedSlot::Settled(MappingSlot::Replace(position)) = slot {
        return Ok(Some(*position));
    }

    let split = split_document(&doc.nodes, path).ok_or_else(stale)?;
    let YamlNodeKind::Mapping(pairs) = &split.node().ok_or_else(stale)?.kind else {
        return Err(stale());
    };
    let anchors = build_anchor_map(split.document).with_files(&doc.file_map);
    Ok(match slot {
        PlannedSlot::Known(known, _) => known.last_in(pairs, reading, &anchors),
        // Python `==` found no pair for the key, but its own `__eq__` can
        // say so of a key that converts to one the mapping has: a `str`
        // subclass that is never equal, or a value object. Written, it would
        // be that key twice, so the key is matched as it reads in the
        // document too.
        PlannedSlot::Settled(MappingSlot::Add(new_key)) => {
            last_pair_reading_as(new_key, pairs, reading, &anchors)
        }
        PlannedSlot::Settled(MappingSlot::Replace(position)) => Some(*position),
    })
}

/// Settle where the write `slot` plans lands in the mapping at `path` of
/// `doc`, which is borrowed for writing (see [`slot_position`]).
fn settle_slot(
    doc: &YAMLRocksDocument,
    path: &[PathSeg],
    slot: PlannedSlot<'_>,
    reading: Reading,
    stale: fn() -> PyErr,
) -> PyResult<MappingSlot> {
    let position = slot_position(doc, path, &slot, reading, stale)?;
    if position.is_none() {
        refuse_key_the_file_has(doc, path, &slot, reading, stale)?;
    }
    Ok(match (position, slot) {
        (Some(position), _) => MappingSlot::Replace(position),
        (None, PlannedSlot::Known(_, new_key)) => MappingSlot::Add(new_key),
        // Only a new pair has no position.
        (None, PlannedSlot::Settled(slot)) => slot,
    })
}

/// Fail when the new key of `slot` is not a key of the mapping at `path` of
/// `doc` as the document reads it, but is one as the file it is written in
/// reads on its own, under the other YAML version (see
/// [`YAMLRocksDocument::reading_schemas`]). Written, that file would have the
/// key twice, and lose one of the two values.
fn refuse_key_the_file_has(
    doc: &YAMLRocksDocument,
    path: &[PathSeg],
    slot: &PlannedSlot<'_>,
    reading: Reading,
    stale: fn() -> PyErr,
) -> PyResult<()> {
    let context = written_context(&doc.nodes, path, true, None);
    let [_, file_schema] = doc.reading_schemas(path, &context);
    if file_schema == reading.schema {
        return Ok(());
    }
    let new_key = match slot {
        PlannedSlot::Known(_, new_key) | PlannedSlot::Settled(MappingSlot::Add(new_key)) => new_key,
        PlannedSlot::Settled(MappingSlot::Replace(_)) => return Ok(()),
    };

    let split = split_document(&doc.nodes, path).ok_or_else(stale)?;
    let YamlNodeKind::Mapping(pairs) = &split.node().ok_or_else(stale)?.kind else {
        return Err(stale());
    };
    let anchors = build_anchor_map(split.document).with_files(&doc.file_map);
    let file_reading = Reading {
        schema: file_schema,
        ..reading
    };
    if last_pair_reading_as(new_key, pairs, file_reading, &anchors).is_none() {
        return Ok(());
    }
    Err(pyo3::exceptions::PyValueError::new_err(format!(
        "cannot add this key: the file it is written in reads on its own under \
         YAML {}, where it is the same key as one the mapping has already",
        if file_schema.is_yaml_11() {
            "1.1"
        } else {
            "1.2"
        }
    )))
}

/// The position of the last pair of `pairs` whose key reads as `key`, a key
/// node an edit made, does in the document. The text `<<` reads as the merge
/// key of the mapping, as it does when a key is looked up.
fn last_pair_reading_as<'a>(
    key: &YamlNode,
    pairs: &'a [(YamlNode, YamlNode)],
    reading: Reading,
    anchors: &AnchorMap<'a>,
) -> Option<usize> {
    let identity = KeyId::of(key, reading)?;
    // The text `<<` goes the way a lookup of it goes: to a literal `<<` first,
    // also one a merge brings in, which has no pair here to replace.
    if matches!(&key.kind, YamlNodeKind::Scalar(text, _) if text == "<<") {
        return MergeString::of(pairs, reading, anchors).own_position(pairs);
    }

    pairs.iter().rposition(|(key_node, _)| {
        let key_node = match key_node.kind {
            YamlNodeKind::Alias(_) => anchors.definition(key_node),
            _ => Some(key_node),
        };
        key_node.is_some_and(|key_node| identity.matches(key_node, reading))
    })
}

/// Write `container[key] = value` for the container at `path` of `root`.
///
/// The key and value are converted, each exactly once, with no borrow held.
/// The write then happens under one write borrow that first checks the
/// document's revision, so the slot found earlier is still the same slot.
///
/// A key the mapping has only through a merge key (`<<`) gets an entry of its
/// own, added to this mapping: it overrides the merged value here, as an
/// explicit key does in `to_dict()`, and leaves the mapping merged in alone.
/// A `tuple` gets no new entry (see [`new_collection_key_refusal`]).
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
        of_directory,
        reading,
        container,
    } = inspect(py, root, path, key, stale)?;

    match container {
        Container::Mapping(lookup) => {
            // An entry of a directory's content is written in the file it
            // came from, under that file's directives: the slot comes first.
            // So it does for a parsed node: what an alias in it refers to
            // depends on where the copy goes.
            let (mut new_val, target, slot) = if of_directory || holds_parsed_node(py, value) {
                let slot = plan_slot(py, root, path, key, lookup, &target, revision, stale)?;
                let (target, position) = {
                    let doc = read_unchanged(root, revision)?;
                    let position = slot_position(&doc, path, &slot, reading, stale)?;
                    (doc.scalar_target_for_entry(path, position), position)
                };
                let lands_at = position.map_or(Slot::New(usize::MAX), Slot::Entry);
                let target = YAMLRocksDocument::landing_target(
                    root, path, lands_at, revision, value, target,
                );
                (python_to_node(py, value, &target)?, target, slot)
            } else {
                let new_val = python_to_node(py, value, &target)?;
                let slot = plan_slot(py, root, path, key, lookup, &target, revision, stale)?;
                (new_val, target, slot)
            };
            if is_own_place(&target) {
                return Ok(());
            }
            let own = own_style(value, &target);

            let mut guard = write_unchanged(root, revision)?;
            let doc = &mut *guard;
            let slot = settle_slot(doc, path, slot, reading, stale)?;
            let position = match &slot {
                MappingSlot::Replace(position) => *position,
                MappingSlot::Add(_) => usize::MAX,
            };
            if keep_restated(py, doc, path, Some(position), &target, &mut new_val)? {
                return Ok(());
            }

            let (document_root, steps) =
                split_document_mut(&mut doc.nodes, path).ok_or_else(stale)?;
            refuse_too_deep(document_root, steps, position, &new_val).ok_or_else(stale)??;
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
                        Styling::of(own, &target),
                        stale,
                    )?;
                }
                MappingSlot::Add(mut new_key) => {
                    if let Some(landing) = &target.landing {
                        landing.settle_pair(&mut new_key, &new_val);
                    }
                    mark_placed(&mut new_val);
                    pairs.push((added_key(*new_key), new_val));
                    note_entries_added(container, 1);
                    place_added_entry_in_file(container);
                }
            }
            finish_landing(doc, &target);
            Ok(())
        }
        Container::Sequence { len } => {
            let index = sequence_position(key, len)?;
            let target = match of_directory {
                true => read_document(root)?.scalar_target_for_entry(path, Some(index)),
                false => target,
            };
            let target = YAMLRocksDocument::landing_target(
                root,
                path,
                Slot::Entry(index),
                revision,
                value,
                target,
            );
            let mut new_val = python_to_node(py, value, &target)?;
            if is_own_place(&target) {
                return Ok(());
            }
            let own = own_style(value, &target);

            let mut guard = write_unchanged(root, revision)?;
            let doc = &mut *guard;
            if keep_restated(py, doc, path, Some(index), &target, &mut new_val)? {
                return Ok(());
            }

            let (document_root, steps) =
                split_document_mut(&mut doc.nodes, path).ok_or_else(stale)?;
            refuse_too_deep(document_root, steps, index, &new_val).ok_or_else(stale)??;
            let container = descend_mut(document_root, steps).ok_or_else(stale)?;
            place_in_file(&mut new_val, entry_file(container, index));
            let styling = Styling::of_item(own, &target, &mut new_val);
            if let YamlNodeKind::Sequence(items) = &container.kind {
                let replaced = items.get(index).ok_or_else(stale)?;
                new_val.take_over_item_id(replaced.item_id());
            }
            let files = &doc.file_map;
            replace_in_document(document_root, files, new_val, styling, stale, |root| {
                match &mut descend_mut(root, steps)?.kind {
                    YamlNodeKind::Sequence(items) => items.get_mut(index),
                    _ => None,
                }
            })?;
            finish_landing(doc, &target);
            Ok(())
        }
        Container::Leaf => Err(not_a_container()),
    }
}

/// Keep what `new_val` only states the value of, where it is about to replace
/// a node of `doc`: the entry at `entry` of the collection at `path`, or
/// without one the node at `path` itself. Whether `new_val` states that node
/// as a whole, so there is nothing to replace. `target` is how `new_val` was
/// converted.
///
/// What is kept is a `!secret` or `!env_var` directive, and the spelling of a
/// number, bool, null, date or quoted string (see [`restyle::restates`]).
/// Inside a collection, a changed string keeps its quotes too (see
/// [`restyle::keep_text`]). Writing `new_val` as it is would put the value of
/// a secret in the document in place of the directive, or `31` in place of
/// `0x1F`, for an assignment that does not change it (`doc["pw"] =
/// doc["pw"]`). In a collection, they are looked for under the same keys and
/// indexes, and moved into `new_val`.
///
/// Raises when `new_val` copies includes, and they are too many for a load with
/// the directives that were kept.
fn keep_restated(
    py: Python<'_>,
    doc: &YAMLRocksDocument,
    path: &[PathSeg],
    entry: Option<usize>,
    target: &ValueTarget,
    new_val: &mut YamlNode,
) -> PyResult<bool> {
    // A copy of a parsed node says itself how it is written.
    let is_copy = |landing: &Rc<Landing>| landing.is_copy(new_val);
    if target.landing.as_ref().is_some_and(is_copy) {
        return Ok(false);
    }
    let Some(split) = split_document(&doc.nodes, path) else {
        return Ok(false);
    };
    let node = match (split.node(), entry) {
        (Some(container), Some(position)) => match &container.kind {
            YamlNodeKind::Mapping(pairs) => pairs.get(position).map(|(_, value)| value),
            YamlNodeKind::Sequence(items) => items.get(position),
            _ => None,
        },
        (node, _) => node,
    };
    let Some(node) = node else {
        return Ok(false);
    };

    let style_context = restyle::StyleContext {
        schemas: &target.reading_schemas,
        resolve_timestamps: target.resolve_timestamps,
        in_flow: target.in_flow,
    };
    if restyle::restates(node, node.resolved_tag(), new_val, style_context) {
        return Ok(true);
    }
    // Most values replace no directive, and a scalar has nothing inside it.
    let has_directive = holds_directive(node);
    if !has_directive && !(is_collection(node) && is_collection(new_val)) {
        return Ok(false);
    }

    let keeper = RestatedKeeper {
        py,
        doc,
        reading: doc.reading_at(path),
        style_context,
        landing: target.landing.as_deref(),
        kept: Cell::default(),
        anchors: split.anchors(),
        repeated_anchors: match has_directive {
            true => repeated_anchors(node),
            false => HashSet::new(),
        },
    };
    if keeper.is_restated(node, new_val) {
        return Ok(true);
    }
    keeper.keep_inside(node, new_val);
    if let Some(landing) = &target.landing {
        landing.refuse_too_many_files(py, keeper.kept.get())?;
    }
    Ok(false)
}

/// Whether `node` is what a `!secret` or an `!env_var` resolved to.
fn is_directive_value(node: &YamlNode) -> bool {
    node.source()
        .is_some_and(IncludeSource::is_secret_or_env_var)
}

/// Whether a `!secret` or an `!env_var` is written at `node` or inside it, in
/// the same file: an include holds its directives in a file of its own.
fn holds_directive(node: &YamlNode) -> bool {
    if node.source().is_some() {
        return is_directive_value(node);
    }
    // Grow the native stack on demand. See [`crate::stack`].
    crate::stack::guard(|| match &node.kind {
        YamlNodeKind::Mapping(pairs) => pairs.iter().any(|(_, value)| holds_directive(value)),
        YamlNodeKind::Sequence(items) => items.iter().any(holds_directive),
        _ => false,
    })
}

/// The key and the value node of an entry of a mapping.
type WrittenEntry<'n> = (&'n YamlNode, &'n YamlNode);

/// The entries written in a mapping, to find by the keys of the `dict` it
/// reads as.
struct EntriesByKey<'n> {
    /// The entries by what their keys read as, without the NaN keys.
    by_key: HashMap<KeyId, WrittenEntry<'n>>,
    /// The entries under a NaN key, in the order of the `dict`: nothing else
    /// tells them apart. `None` is one a merge key brings in.
    nans: std::vec::IntoIter<Option<WrittenEntry<'n>>>,
}

impl<'n> EntriesByKey<'n> {
    /// The entry for the next key of the `dict`, which reads as `key`.
    fn next(&mut self, key: &KeyId) -> Option<WrittenEntry<'n>> {
        if is_nan_key(key) {
            return self.nans.next().flatten();
        }
        self.by_key.get(key).copied()
    }
}

/// Whether `key` is a NaN, which equals no key in Python, itself included.
fn is_nan_key(key: &KeyId) -> bool {
    matches!(key, KeyIdentity::Scalar(key) if key.is_nan())
}

/// Finds the directives and scalars an assigned value states the value of
/// again, see [`keep_restated`].
struct RestatedKeeper<'py, 'a> {
    py: Python<'py>,
    /// The document assigned into.
    doc: &'a YAMLRocksDocument,
    /// How the document assigned into reads.
    reading: Reading,
    /// How a scalar of the assigned value reads where it is written.
    style_context: restyle::StyleContext<'a>,
    /// Which nodes of the assigned value are copies of parsed nodes, which say
    /// themselves how they are written.
    landing: Option<&'a Landing>,
    /// What a load reads for the directives that were kept: one can be an
    /// include of a file that is a `!secret`.
    kept: Cell<LoadCost>,
    anchors: AnchorMap<'a>,
    /// The anchor names the replaced node defines more than once, where it
    /// holds a directive. An alias further down means the last of them, and
    /// would mean another one when only some of them stay.
    repeated_anchors: HashSet<&'a str>,
}

impl<'a> RestatedKeeper<'_, 'a> {
    /// Put the directives and the spellings inside the collection `old` in
    /// place of the values in `new` that restate them.
    fn keep_inside(&self, old: &'a YamlNode, new: &mut YamlNode) {
        if old.source().is_some() {
            return;
        }
        crate::stack::guard(|| match (&old.kind, &mut new.kind) {
            (YamlNodeKind::Mapping(old), YamlNodeKind::Mapping(new)) => {
                let mut entries = self.entries_by_key(old);
                for (new_key, new_value) in new {
                    let entry = self.key_of(new_key).and_then(|key| entries.next(&key));
                    let Some((key, value)) = entry else {
                        continue;
                    };
                    if !self.keep(value, new_value) {
                        continue;
                    }

                    // The comment above a value in a mapping is on its key,
                    // so the key stays as well. An alias has to stay behind
                    // its anchor, so it is not copied. Neither is a key that
                    // would take a tag off the one assigned.
                    let is_alias = matches!(key.kind, YamlNodeKind::Alias(_));
                    if !is_alias
                        && !self.repeats_an_anchor(key)
                        && custom_tag(key) == custom_tag(new_key)
                    {
                        *new_key = key.clone();
                    }
                }
            }
            (YamlNodeKind::Sequence(old), YamlNodeKind::Sequence(new)) => {
                for (old, new) in old.iter().zip(new) {
                    self.keep(old, new);
                }
            }
            _ => {}
        });
    }

    /// Whether the anchor on `node` is one the replaced node defines again
    /// elsewhere.
    fn repeats_an_anchor(&self, node: &YamlNode) -> bool {
        node.anchor()
            .is_some_and(|anchor| self.repeated_anchors.contains(anchor))
    }

    /// What a key reads as. `1`, `1.0` and `True` are one key to a `dict`,
    /// but written differently, so they are kept apart.
    fn key_of(&self, key: &YamlNode) -> Option<KeyId> {
        let key = self.anchors.definition(key).unwrap_or(key);
        KeyIdentity::read_as(key, self.reading, KeyEquality::SameType).map(KeyIdentity::into_owned)
    }

    /// The entries of a mapping by what their keys read as. A repeated key
    /// reads as its last entry.
    fn entries_by_key(&self, pairs: &'a [(YamlNode, YamlNode)]) -> EntriesByKey<'a> {
        let mut by_key: HashMap<KeyId, WrittenEntry<'a>> = pairs
            .iter()
            .filter_map(|(key, value)| Some((self.key_of(key)?, (key, value))))
            .collect();

        let entries_before = by_key.len();
        by_key.retain(|key, _| !is_nan_key(key));
        let has_nans = by_key.len() < entries_before;
        let nans = if has_nans {
            self.nan_entries(pairs)
        } else {
            Vec::new()
        };
        EntriesByKey {
            by_key,
            nans: nans.into_iter(),
        }
    }

    /// The entries under the NaN keys of the `dict` that `pairs` reads as, in
    /// its order, `None` for one a merge key brings in.
    fn nan_entries(&self, pairs: &'a [(YamlNode, YamlNode)]) -> Vec<Option<WrittenEntry<'a>>> {
        // The aliases of one anchor read as one object, which a `dict` does
        // find again, so a key is its definition here.
        let mut places: HashMap<*const YamlNode, usize> = HashMap::new();
        let place = |key: &'a YamlNode, next: usize| {
            let definition = std::ptr::from_ref(resolved(key, &self.anchors));
            Ok::<_, std::convert::Infallible>(*places.entry(definition).or_insert(next))
        };
        let Ok(entries) = merge_walk(pairs, self.reading, &self.anchors, |entry| {
            self.key_of(entry.key).is_some_and(|key| is_nan_key(&key))
        })
        .merged(place);

        entries
            .into_iter()
            .map(|entry| (!entry.merged).then_some((entry.key, entry.value)))
            .collect()
    }

    /// Whether every custom tag in `new` is on the node of `old` in the same
    /// place already: under the same key, at the same index. A tag does not
    /// show in what a node reads as, so one that moved is an edit.
    fn has_the_tags_of(&self, old: &'a YamlNode, new: &YamlNode) -> bool {
        if custom_tag(new).is_some_and(|tag| custom_tag(old) != Some(tag)) {
            return false;
        }

        // Grow the native stack on demand. See [`crate::stack`].
        crate::stack::guard(|| match (&old.kind, &new.kind) {
            (YamlNodeKind::Mapping(old), YamlNodeKind::Mapping(new)) => {
                let mut entries = self.entries_by_key(old);
                new.iter().all(|(new_key, new_value)| {
                    let entry = self.key_of(new_key).and_then(|key| entries.next(&key));
                    entry.is_some_and(|(key, value)| {
                        self.has_the_tags_of(key, new_key) && self.has_the_tags_of(value, new_value)
                    })
                })
            }
            (YamlNodeKind::Sequence(old), YamlNodeKind::Sequence(new)) => {
                old.len() == new.len()
                    && old
                        .iter()
                        .zip(new)
                        .all(|(old, new)| self.has_the_tags_of(old, new))
            }
            // Nothing in `old` to hold a tag from inside `new`.
            _ => !matches!(
                new.kind,
                YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_)
            ),
        })
    }

    /// Put the directive `old` in place of `new` when `new` restates it, or
    /// else keep the text or what is inside `old` that `new` restates.
    /// Whether `old` as a whole was kept.
    fn keep(&self, old: &'a YamlNode, new: &mut YamlNode) -> bool {
        if self.landing.is_some_and(|landing| landing.is_copy(new)) {
            return false;
        }
        let restated = self.is_restated(old, new) && !self.repeats_an_anchor(old);
        if restated {
            let mut read = ReadFiles::default();
            read.add_node(old, &self.doc.file_map, 0);
            read.cost += self.kept.get();
            self.kept.set(read.cost);

            *new = old.clone();
        } else {
            restyle::keep_text(old, self.doc.source_of(old), new, self.style_context);
            self.keep_inside(old, new);
        }
        restated
    }

    /// Whether `node` is a directive and `new_val` what it resolved to.
    ///
    /// Both sides are compared as they read, and exactly: `1`, `1.0`, `True`
    /// and `"1"` are four values. A custom tag does not show in what a node
    /// reads as, so one that `new_val` brings along has to be there already.
    fn is_restated(&self, node: &'a YamlNode, new_val: &YamlNode) -> bool {
        if !is_directive_value(node)
            || self
                .landing
                .is_some_and(|landing| landing.holds_copy(new_val))
        {
            return false;
        }

        // Most values bring no tag along, whatever the node is made of.
        if holds_custom_tag(new_val) && !self.has_the_tags_of(node, new_val) {
            return false;
        }

        // A value that cannot be read is not one the caller read here before.
        let Reading {
            schema,
            resolve_timestamps,
        } = self.reading;
        let read = |node: &YamlNode, anchors: &AnchorMap<'_>| {
            node_to_python_with(self.py, node, schema, resolve_timestamps, anchors)
        };
        let resolved = read(node, &self.anchors);
        let assigned = read(new_val, &build_anchor_map(std::slice::from_ref(new_val)));
        match (resolved, assigned) {
            (Ok(resolved), Ok(assigned)) => {
                same_value(resolved.bind(self.py), assigned.bind(self.py)).unwrap_or(false)
            }
            _ => false,
        }
    }
}

/// The anchor names that `node` and the nodes in it define more than once, in
/// the same file.
fn repeated_anchors(node: &YamlNode) -> HashSet<&str> {
    fn collect<'a>(node: &'a YamlNode, seen: &mut HashSet<&'a str>, again: &mut HashSet<&'a str>) {
        if let Some(anchor) = node.anchor() {
            if !seen.insert(anchor) {
                again.insert(anchor);
            }
        }
        // What a directive read has anchors of its own file.
        if node.source().is_some() {
            return;
        }
        // Grow the native stack on demand. See [`crate::stack`].
        crate::stack::guard(|| match &node.kind {
            YamlNodeKind::Mapping(pairs) => {
                for (key, value) in pairs {
                    collect(key, seen, again);
                    collect(value, seen, again);
                }
            }
            YamlNodeKind::Sequence(items) => {
                for item in items {
                    collect(item, seen, again);
                }
            }
            _ => {}
        });
    }

    let mut again = HashSet::new();
    collect(node, &mut HashSet::new(), &mut again);
    again
}

/// The custom tag on `node` itself, if it has one.
fn custom_tag(node: &YamlNode) -> Option<&str> {
    node.resolved_tag()
        .filter(|tag| crate::decode::is_custom_tag(tag))
}

/// Whether `node` or anything in it has a custom tag.
fn holds_custom_tag(node: &YamlNode) -> bool {
    if custom_tag(node).is_some() {
        return true;
    }
    // Grow the native stack on demand, as the other walks here do. See
    // [`crate::stack`].
    crate::stack::guard(|| match &node.kind {
        YamlNodeKind::Mapping(pairs) => pairs
            .iter()
            .any(|(key, value)| holds_custom_tag(key) || holds_custom_tag(value)),
        YamlNodeKind::Sequence(items) => items.iter().any(holds_custom_tag),
        _ => false,
    })
}

/// Whether two values read from a document are the same: of one type, with
/// the same content all the way down. Python's `==` alone takes `1`, `1.0`
/// and `True` for one value. The order of a mapping's keys does not count, as
/// it does not to a `dict`, except among NaN keys, which nothing else tells
/// apart.
fn same_value(one: &Bound<'_, PyAny>, other: &Bound<'_, PyAny>) -> PyResult<bool> {
    if !one.get_type().is(other.get_type()) {
        return Ok(false);
    }

    crate::stack::guard(|| {
        if let (Ok(one), Ok(other)) = (one.cast::<PyDict>(), other.cast::<PyDict>()) {
            // A `dict` finds a key by `==`, so `1` finds `True` and `nan`
            // finds nothing, not even itself. The keys are matched by how
            // they are spelled instead, which tells the first two apart and
            // finds the last.
            if one.len() != other.len() {
                return Ok(false);
            }
            let mut others: HashMap<String, SmallVec<[Bound<'_, PyAny>; 1]>> =
                HashMap::with_capacity(other.len());
            for (key, value) in other {
                others.entry(key_spelling(&key)?).or_default().push(value);
            }
            // Keys spelled the same (`nan` twice) are matched in order, the
            // last one first. Each entry is taken out as it is found, so that
            // no two keys find the same one.
            let entries: Vec<_> = one.iter().collect();
            for (key, value) in entries.into_iter().rev() {
                let found = others.get_mut(&key_spelling(&key)?).and_then(SmallVec::pop);
                match found {
                    Some(found) if same_value(&value, &found)? => {}
                    _ => return Ok(false),
                }
            }
            return Ok(true);
        }
        if let (Ok(one), Ok(other)) = (one.cast::<PyList>(), other.cast::<PyList>()) {
            if one.len() != other.len() {
                return Ok(false);
            }
            for (item, found) in one.iter().zip(other) {
                if !same_value(&item, &found)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }

        // `==` takes `0.0` for `-0.0`, two times in different zones for one,
        // and `nan` for nothing at all, not even itself.
        if one.is_instance_of::<PyFloat>() || one.is_instance_of::<PyDateTime>() {
            return Ok(one.repr()?.to_string() == other.repr()?.to_string());
        }
        one.eq(other)
    })
}

/// How a key of a mapping read from a document is spelled, which tells `1`,
/// `1.0` and `True` apart where `==` does not.
fn key_spelling(key: &Bound<'_, PyAny>) -> PyResult<String> {
    // Python refuses to write a very long integer in decimal. In hex it
    // writes any, and nothing else is spelled with this prefix.
    if key.is_exact_instance_of::<PyInt>() {
        let hex = key.call_method1("__format__", ("x",))?;
        return Ok(format!("int:{hex}"));
    }
    Ok(key.repr()?.to_string())
}

/// The values `extend` adds, given what it was called with.
///
/// Iterating a view gives its scalars as plain data. Its cursor gives a cursor
/// for each item, so the items of a parsed sequence are all copied with what
/// is written around them, as they are when added one by one.
fn values_to_add<'py>(values: &Bound<'py, PyAny>) -> PyResult<Vec<Bound<'py, PyAny>>> {
    let cursor = if let Ok(view) = values.cast::<YAMLRocksDocumentView>() {
        let view = view.get();
        let root = view.root.bind(values.py());
        let is_sequence = {
            let doc = read_document(root)?;
            let contents = Contents::of(values.py(), &doc, &view.path, stale_view)?;
            matches!(contents.node.kind, YamlNodeKind::Sequence(_))
        };
        is_sequence.then(|| values.getattr("node")).transpose()?
    } else if let Ok(doc) = values.cast::<YAMLRocksDocument>() {
        let is_sequence = matches!(
            read_document(doc)?.nodes.as_slice(),
            [root] if matches!(root.kind, YamlNodeKind::Sequence(_))
        );
        is_sequence.then(|| values.getattr("node")).transpose()?
    } else {
        None
    };
    cursor.as_ref().unwrap_or(values).try_iter()?.collect()
}

/// Insert `values` into the sequence at `path` of `root`, the first in front
/// of the item `index` addresses (`None` for behind the last), the rest
/// behind it in order. `method` names the call in an error.
///
/// As for [`set_child`], the index and the values are converted with no
/// borrow held, each value the way an assigned one is, and all of them before
/// any goes in: one that cannot be converted leaves the sequence as it was.
/// The write then happens under one write borrow that checks the document's
/// revision first.
///
/// A new item has no text in the source: it is marked as added, and written
/// below the item before it, or above the first one (see `splice`).
fn insert_items(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    method: &str,
    index: Option<&Bound<'_, PyAny>>,
    values: &[Bound<'_, PyAny>],
    stale: fn() -> PyErr,
) -> PyResult<()> {
    let (revision, target, len) = {
        let doc = read_document(root)?;
        let contents = Contents::of(py, &doc, path, stale)?;
        if let Some(shared) = &contents.shared {
            return Err(shared.refusal());
        }
        let YamlNodeKind::Sequence(items) = &contents.node.kind else {
            return Err(not_a_sequence(method, contents.node));
        };
        (doc.revision, doc.scalar_target_at(path), items.len())
    };

    let at = match index {
        Some(index) => insert_position(index, len)?,
        None => len,
    };
    let mut target = target;
    if values.iter().any(|value| holds_parsed_node(py, value)) {
        let landing = Landing::new(root, path, Slot::New(at), revision);
        target.landing = Some(Rc::new(landing));
    }
    let nodes = values
        .iter()
        .map(|value| {
            let mut node = python_to_node(py, value, &target)?;
            if let Some(landing) = &target.landing {
                landing.settle_item(&mut node);
            }
            Ok(node)
        })
        .collect::<PyResult<Vec<_>>>()?;
    // Nothing to add, as for `extend([])`, changes nothing.
    if nodes.is_empty() {
        return Ok(());
    }

    let mut guard = write_unchanged(root, revision)?;
    let doc = &mut *guard;
    let (document_root, steps) = split_document_mut(&mut doc.nodes, path).ok_or_else(stale)?;
    for node in &nodes {
        refuse_too_deep(document_root, steps, usize::MAX, node).ok_or_else(stale)??;
    }
    let container = descend_mut(document_root, steps).ok_or_else(stale)?;
    // A new item is written in the file its sequence is.
    let file_id = container.content_file_id();
    let count = nodes.len();
    for (offset, mut node) in nodes.into_iter().enumerate() {
        let position = at + offset;
        place_in_file(&mut node, file_id);
        container.note_entry_inserted(position);
        let is_flow = container.style == NodeStyle::Flow;
        let YamlNodeKind::Sequence(items) = &mut container.kind else {
            return Err(stale());
        };

        // A new first item takes over the blank lines that opened the
        // sequence, as the item that moves up does when the first is deleted.
        if position == 0 {
            if let Some(first) = items.first_mut() {
                let blank_lines = change_place_comments(first, Comments::take_blank_before);
                node.set_blank_before(blank_lines);
                // And the comments that open a flow sequence, which are
                // above its first item.
                if is_flow {
                    node.take_over_opening_comments(first);
                }
            }
        }
        items.insert(position, added_item(node));
    }
    note_entries_added(container, count);
    finish_landing(doc, &target);
    Ok(())
}

/// The key a new key goes next to, as `insert` names it with `before=` or
/// `after=`.
enum Neighbour<'py> {
    Before(Bound<'py, PyAny>),
    After(Bound<'py, PyAny>),
}

impl<'py> Neighbour<'py> {
    /// The neighbour the keyword arguments of `insert` name: `None` when
    /// they name none, for `list.insert` on a sequence. Taking them as they
    /// came tells leaving one out apart from passing `None`, the key `~`
    /// reads as.
    fn of(keywords: Option<&Bound<'py, PyDict>>) -> PyResult<Option<Self>> {
        let Some(keywords) = keywords else {
            return Ok(None);
        };

        let mut neighbour = None;
        for (name, key) in keywords.iter() {
            let found = match name.extract::<&str>() {
                Ok("before") => Self::Before(key),
                Ok("after") => Self::After(key),
                _ => {
                    return Err(pyo3::exceptions::PyTypeError::new_err(format!(
                        "insert() got an unexpected keyword argument {}",
                        name.repr()?
                    )));
                }
            };
            if neighbour.replace(found).is_some() {
                return Err(pyo3::exceptions::PyTypeError::new_err(
                    "insert() takes before= or after=, not both",
                ));
            }
        }
        Ok(neighbour)
    }

    /// The key it names.
    fn key(&self) -> &Bound<'py, PyAny> {
        match self {
            Self::Before(key) | Self::After(key) => key,
        }
    }

    /// Where the new pair goes, for a neighbour at the position `neighbour`.
    fn position(&self, neighbour: usize) -> usize {
        match self {
            Self::Before(_) => neighbour,
            Self::After(_) => neighbour + 1,
        }
    }
}

/// Insert the pair `key: value` into the mapping at `path` of `root`, next
/// to the pair of the mapping's own that `neighbour` names: in front of it
/// for `before=`, behind it for `after=`. A key the mapping has more than
/// once is named by its first pair, the place it has in `to_dict()`.
///
/// The key and value are converted the way `view[key] = value` converts
/// them, with no borrow held, and the write happens under one write borrow
/// that checks the document's revision first, as for [`set_child`]. A key
/// the mapping has a pair for already is refused with `ValueError`: that is
/// an assignment. One it has only through a merge key (`<<`) gets a pair of
/// its own, which overrides the merged value, as assigning it does. The
/// neighbour must be a pair of the mapping's own: `KeyError` when it is
/// missing, or only merged in.
///
/// The new pair has no text in the source: its key is marked as added, and
/// it is written below the pair before it, or above the first one (see
/// `splice`).
fn insert_pair(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    key: &Bound<'_, PyAny>,
    value: &Bound<'_, PyAny>,
    neighbour: &Neighbour<'_>,
    stale: fn() -> PyErr,
) -> PyResult<()> {
    let neighbour_key = neighbour.key();
    let Inspection {
        revision,
        target,
        reading,
        container,
        ..
    } = inspect(py, root, path, neighbour_key, stale)?;
    let neighbour_lookup = match container {
        Container::Mapping(lookup) => lookup,
        Container::Sequence { .. } => return Err(keyed_insert_refusal("insert", "a sequence")),
        Container::Leaf => return Err(keyed_insert_refusal("insert", "a scalar")),
    };
    // The same mapping, read again for the new key. Should anything change
    // it in the meantime, the write below finds it past `revision`.
    let Container::Mapping(key_lookup) = inspect(py, root, path, key, stale)?.container else {
        return Err(stale());
    };

    let neighbour_pairs = plan_own_pairs(
        py,
        root,
        path,
        neighbour_key,
        neighbour_lookup,
        revision,
        stale,
        PairsFor::Insert,
    )?;
    let slot = plan_slot(py, root, path, key, key_lookup, &target, revision, stale)?;
    // A copied alias refers to what is written before it, so where the pair
    // goes is settled for a parsed node before it is copied.
    let target = if holds_parsed_node(py, value) {
        let doc = read_unchanged(root, revision)?;
        let positions = settle_own_pairs(
            &doc,
            path,
            &neighbour_pairs,
            reading,
            neighbour_key,
            stale,
            PairsFor::Insert,
        )?;
        let position = positions
            .first()
            .map_or(0, |&first| neighbour.position(first));
        drop(doc);
        let slot = Slot::New(position);
        YAMLRocksDocument::landing_target(root, path, slot, revision, value, target)
    } else {
        target
    };
    let mut new_val = python_to_node(py, value, &target)?;

    let mut guard = write_unchanged(root, revision)?;
    let doc = &mut *guard;
    let positions = settle_own_pairs(
        doc,
        path,
        &neighbour_pairs,
        reading,
        neighbour_key,
        stale,
        PairsFor::Insert,
    )?;
    let Some(&neighbour_position) = positions.first() else {
        return Err(pyo3::exceptions::PyKeyError::new_err((neighbour_key
            .clone()
            .unbind(),)));
    };
    let mut new_key = match settle_slot(doc, path, slot, reading, stale)? {
        MappingSlot::Add(new_key) => *new_key,
        MappingSlot::Replace(_) => return Err(key_present_refusal(key)),
    };
    let position = neighbour.position(neighbour_position);
    if let Some(landing) = &target.landing {
        landing.settle_pair(&mut new_key, &new_val);
    }

    let (document_root, steps) = split_document_mut(&mut doc.nodes, path).ok_or_else(stale)?;
    refuse_too_deep(document_root, steps, usize::MAX, &new_val).ok_or_else(stale)??;
    let container = descend_mut(document_root, steps).ok_or_else(stale)?;
    // A new pair is written in the file its mapping is.
    let file_id = container.content_file_id();
    let mut new_key = added_key(new_key);
    mark_placed(&mut new_val);
    place_in_file(&mut new_key, file_id);
    place_in_file(&mut new_val, file_id);

    container.note_entry_inserted(position);
    let is_flow = container.style == NodeStyle::Flow;
    let YamlNodeKind::Mapping(pairs) = &mut container.kind else {
        return Err(stale());
    };
    // A new first pair takes over the blank lines that opened the mapping,
    // as the pair that moves up does when the first is deleted.
    if position == 0 {
        if let Some((first, _)) = pairs.first_mut() {
            new_key.set_blank_before(first.take_blank_before());
            // And the comments that open a flow mapping, which are above
            // its first key.
            if is_flow {
                new_key.take_over_opening_comments(first);
            }
        }
    }
    pairs.insert(position, (new_key, new_val));
    note_entries_added(container, 1);
    finish_landing(doc, &target);
    Ok(())
}

/// Fail when the scalar `new_key`, about to take the place of the key node at
/// `path` of `doc`, is the key of another entry of its mapping. A collection is
/// compared after the edit instead (see [`mappings_reading`]). `value` is what it was
/// converted from.
///
/// It is compared under the schema of the document and that of the file it is
/// written in (see [`YAMLRocksDocument::reading_schemas`]): with the key twice
/// under either, that reader would lose one of the two values. One the mapping
/// repeats already can be set to itself, which loses nothing new.
fn refuse_taken_key(
    doc: &YAMLRocksDocument,
    path: &[PathSeg],
    value: &Bound<'_, PyAny>,
    new_key: &YamlNode,
    target: &ValueTarget,
) -> PyResult<()> {
    let Some((PathSeg::KeyNode(step), mapping)) = path.split_last() else {
        return Ok(());
    };
    let split = split_document(&doc.nodes, mapping).ok_or_else(stale_node)?;
    let YamlNodeKind::Mapping(pairs) = &split.node().ok_or_else(stale_node)?.kind else {
        return Err(stale_node());
    };
    let own = step.position(pairs).ok_or_else(stale_node)?;

    // The new key goes under the tag of the old one, which says how it reads.
    let mut new_key = new_key.clone();
    if new_key.tag().is_none() {
        new_key.set_tag(pairs[own].0.tag().cloned());
    }

    let anchors = split.anchors().with_files(&doc.file_map);
    for schema in target.reading_schemas {
        let reading = Reading {
            schema,
            resolve_timestamps: doc.resolve_timestamps,
        };
        let is_unchanged = KeyId::of(&new_key, reading)
            .is_some_and(|identity| identity.matches(resolved(&pairs[own].0, &anchors), reading));
        if !is_unchanged && other_pair_has_key(&new_key, pairs, own, reading, &anchors) {
            return Err(taken_key_refusal(value));
        }
    }
    Ok(())
}

/// Whether an entry of `pairs` other than the one at `own` has the scalar
/// `new_key` as its key, as `to_dict()` compares them.
fn other_pair_has_key<'a>(
    new_key: &YamlNode,
    pairs: &'a [(YamlNode, YamlNode)],
    own: usize,
    reading: Reading,
    anchors: &AnchorMap<'a>,
) -> bool {
    let mut others = pairs
        .iter()
        .enumerate()
        .filter(|(position, _)| *position != own)
        .map(|(_, (key, _))| key);

    // The text `<<` leads to a merge key too, as it does in a lookup.
    if matches!(&new_key.kind, YamlNodeKind::Scalar(text, _) if text == "<<") {
        return others.any(|key| {
            is_ast_merge_key(key, anchors) || reads_as_str(resolved(key, anchors), "<<", reading)
        });
    }

    // A new NaN is another object than any the mapping has, and so another key
    // in Python.
    KeyId::of(new_key, reading)
        .filter(|identity| !is_nan_key(identity))
        .is_some_and(|identity| others.any(|key| identity.matches(resolved(key, anchors), reading)))
}

/// One step down the tree by position, which an edit of the node below leaves
/// valid where a step by key does not.
#[derive(Clone, Copy)]
enum Hop {
    /// The key of the entry at this position of a mapping.
    Key(usize),
    /// The value of the entry at this position of a mapping.
    Value(usize),
    /// The item at this position of a sequence.
    Item(usize),
}

/// A mapping with a key that reads a node about to be edited.
struct MappingReading {
    /// Where the mapping is.
    at: Vec<Hop>,
    /// Whether the node is itself a key of the mapping, and compared as one.
    has_the_node_as_key: bool,
    /// Which of its keys are the same before the edit (see [`same_keys`]),
    /// under each reading the keys are compared by.
    before: Vec<(Reading, Vec<SameKey>)>,
    /// Whether a key held a directive before the edit (see [`directive_in`]).
    /// No load gives one, but an edit that is not checked here can.
    held_a_directive: bool,
}

/// Which key an entry of a mapping has, next to the other entries.
#[derive(Clone, Copy, PartialEq)]
struct SameKey {
    /// The position of the entry that stands for all with this key.
    first: usize,
    /// Whether it is a merge key (`<<`), which an edit can turn into a key.
    merges: bool,
}

/// What is wrong with a mapping key after an edit.
enum KeyConflict {
    /// The node is itself a key, and is one its mapping has already.
    OwnKey,
    /// A key that reads the node is one its mapping has already.
    KeyReading,
    /// A key that reads the node holds this directive, which does not load.
    Directive(String),
}

impl KeyConflict {
    /// The error that refuses the edit.
    fn refusal(&self) -> PyErr {
        pyo3::exceptions::PyValueError::new_err(match self {
            Self::OwnKey | Self::KeyReading => {
                "cannot change this node: a mapping key that contains it or refers to it \
                 would become one the mapping has already. Delete or rename the other entry \
                 first"
                    .to_owned()
            }
            Self::Directive(tag) => format!(
                "cannot change this node: a mapping key that contains it or refers to it \
                 would hold {tag}, which cannot be used in a mapping key"
            ),
        })
    }
}

/// The mappings with a key that reads the node at `path` of `doc`, so that an
/// edit of it can make that another key: a collection it is in, and a key that
/// holds an alias of it, or of something around it. The mapping the node is
/// itself a key of counts when `own` is set. Nearly always empty.
fn mappings_reading(
    py: Python<'_>,
    doc: &YAMLRocksDocument,
    path: &[PathSeg],
    own: bool,
) -> PyResult<Vec<MappingReading>> {
    let split = split_document(&doc.nodes, path).ok_or_else(stale_node)?;
    let root = &split.document[0];

    // Without an anchor to refer to or a key around the node, no other place
    // reads it, and the walk of the document is spared.
    let mut node = root;
    let mut is_read_elsewhere = node.anchor().is_some();
    for (depth, step) in split.inner.iter().enumerate() {
        node = child_ref(node, step).ok_or_else(stale_node)?;
        let counts = own || depth + 1 < split.inner.len();
        is_read_elsewhere |=
            node.anchor().is_some() || (counts && matches!(step, PathSeg::KeyNode(_)));
    }
    if !is_read_elsewhere {
        return Ok(Vec::new());
    }

    let mut walk = MappingsReadingWalk {
        edited: node,
        own,
        index: AnchorIndex::build(std::slice::from_ref(root)),
        definitions: HashSet::new(),
        at: Vec::new(),
        found: Vec::new(),
    };
    walk.reads_edited(root);

    let index = AnchorIndex::build(std::slice::from_ref(root));
    let anchors = build_anchor_map(std::slice::from_ref(root));
    // An alias is in the file of its anchor, and a key holds no include, so the
    // file of the node is the one the mappings are written in as well.
    let context = written_context(&doc.nodes, path, false, None);
    let mut schemas = doc.reading_schemas(path, &context).to_vec();
    schemas.dedup();
    walk.found
        .into_iter()
        .map(|at| {
            let pairs = pairs_at(root, &at)?;
            let before = schemas
                .iter()
                .map(|&schema| {
                    let reading = Reading {
                        schema,
                        resolve_timestamps: doc.resolve_timestamps,
                    };
                    Ok((reading, same_keys(py, pairs, reading, &anchors)?))
                })
                .collect::<PyResult<_>>()?;
            Ok(MappingReading {
                at,
                has_the_node_as_key: own && pairs.iter().any(|(key, _)| std::ptr::eq(key, node)),
                before,
                held_a_directive: directive_in_keys(pairs, &index).is_some(),
            })
        })
        .collect()
}

/// The state of the search of [`mappings_reading`].
struct MappingsReadingWalk<'a> {
    edited: &'a YamlNode,
    /// Whether the mapping the edited node is a key of counts.
    own: bool,
    index: AnchorIndex<'a>,
    /// The anchored nodes that read the edited one, met so far. An alias comes
    /// after its definition, so one walk in document order is enough.
    definitions: HashSet<*const YamlNode>,
    /// Where the walk is.
    at: Vec<Hop>,
    /// Where the mappings with a key that reads the edited node are.
    found: Vec<Vec<Hop>>,
}

impl MappingsReadingWalk<'_> {
    /// Whether `node` is the edited node, holds it, or holds an alias that
    /// leads to it.
    fn reads_edited(&mut self, node: &YamlNode) -> bool {
        // Recurses once per nesting level over attacker-controlled depth.
        crate::stack::guard(|| {
            let reads = std::ptr::eq(node, self.edited) || self.content_reads_edited(node);
            if reads && node.anchor().is_some() {
                self.definitions.insert(std::ptr::from_ref(node));
            }
            reads
        })
    }

    fn content_reads_edited(&mut self, node: &YamlNode) -> bool {
        let mut reads = false;
        match &node.kind {
            YamlNodeKind::Alias(_) => {
                return self
                    .index
                    .target(node)
                    .is_some_and(|target| self.definitions.contains(&std::ptr::from_ref(target)));
            }
            YamlNodeKind::Mapping(pairs) => {
                let mut by_a_key = false;
                for (position, (key, value)) in pairs.iter().enumerate() {
                    if self.child_reads_edited(Hop::Key(position), key) {
                        reads = true;
                        by_a_key |= self.own || !std::ptr::eq(key, self.edited);
                    }
                    reads |= self.child_reads_edited(Hop::Value(position), value);
                }
                if by_a_key {
                    self.found.push(self.at.clone());
                }
            }
            YamlNodeKind::Sequence(items) => {
                for (position, item) in items.iter().enumerate() {
                    reads |= self.child_reads_edited(Hop::Item(position), item);
                }
            }
            _ => {}
        }
        reads
    }

    fn child_reads_edited(&mut self, hop: Hop, child: &YamlNode) -> bool {
        self.at.push(hop);
        let reads = self.reads_edited(child);
        self.at.pop();
        reads
    }
}

/// The child of `node` that `hop` leads to.
fn hop_child(node: &YamlNode, hop: Hop) -> Option<&YamlNode> {
    match (&node.kind, hop) {
        (YamlNodeKind::Mapping(pairs), Hop::Key(at)) => pairs.get(at).map(|(key, _)| key),
        (YamlNodeKind::Mapping(pairs), Hop::Value(at)) => pairs.get(at).map(|(_, value)| value),
        (YamlNodeKind::Sequence(items), Hop::Item(at)) => items.get(at),
        _ => None,
    }
}

/// The entries of the mapping at `hops` below `root`.
fn pairs_at<'a>(root: &'a YamlNode, hops: &[Hop]) -> PyResult<&'a [(YamlNode, YamlNode)]> {
    let node = hops
        .iter()
        .try_fold(root, |node, &hop| hop_child(node, hop))
        .ok_or_else(stale_node)?;
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => Ok(pairs),
        _ => Err(stale_node()),
    }
}

/// The tag of a directive in `node`, or in what an alias in it refers to.
/// `seen` holds the definitions searched already.
fn directive_in<'a>(
    node: &'a YamlNode,
    index: &AnchorIndex<'a>,
    seen: &mut HashSet<*const YamlNode>,
) -> Option<&'a str> {
    if let Some(source) = node.source() {
        return Some(source.tag.resolved());
    }

    // Recurses once per nesting level over attacker-controlled depth.
    crate::stack::guard(|| match &node.kind {
        YamlNodeKind::Alias(_) => {
            let target = index.target(node)?;
            seen.insert(std::ptr::from_ref(target))
                .then(|| directive_in(target, index, seen))?
        }
        YamlNodeKind::Mapping(pairs) => pairs.iter().find_map(|(key, value)| {
            directive_in(key, index, seen).or_else(|| directive_in(value, index, seen))
        }),
        YamlNodeKind::Sequence(items) => items
            .iter()
            .find_map(|item| directive_in(item, index, seen)),
        _ => None,
    })
}

/// The tag of a directive in a key of `pairs` (see [`directive_in`]).
fn directive_in_keys<'a>(
    pairs: &'a [(YamlNode, YamlNode)],
    index: &AnchorIndex<'a>,
) -> Option<&'a str> {
    let mut seen = HashSet::new();
    pairs
        .iter()
        .find_map(|(key, _)| directive_in(key, index, &mut seen))
}

/// For each entry of `pairs`, which key it has.
/// The keys are read into a `dict` with one cache, as `to_dict()` does, so what
/// counts as the same key here is what does there. A merge key is no
/// key, but what does not merge is kept under a literal `<<`, so with one of
/// those in the mapping it has the same key.
fn same_keys<'a>(
    py: Python<'_>,
    pairs: &'a [(YamlNode, YamlNode)],
    reading: Reading,
    anchors: &AnchorMap<'a>,
) -> PyResult<Vec<SameKey>> {
    anchors.start_read();
    let mut cache = ObjectCache::new();
    let first_uses = PyDict::new(py);
    let mut leftovers = Vec::new();
    let mut same = Vec::with_capacity(pairs.len());
    for (position, (key, value)) in pairs.iter().enumerate() {
        if is_ast_merge_key(key, anchors) {
            let tree = MergedNodes { reading, anchors };
            if !merges_whole(value, &tree, &mut HashSet::new()) {
                leftovers.push(position);
            }
            same.push(SameKey {
                first: position,
                merges: true,
            });
            continue;
        }

        let key = read_key(py, key, reading, anchors, &mut cache)?;
        let first = match first_uses.get_item(&key)? {
            Some(first) => first.extract()?,
            None => {
                first_uses.set_item(&key, position)?;
                position
            }
        };
        same.push(SameKey {
            first,
            merges: false,
        });
    }

    // Leftovers alone go into one list together, which loses none of them.
    if let Some(literal) = first_uses.get_item("<<")? {
        let literal = literal.extract()?;
        for position in leftovers {
            same[position].first = literal;
        }
    }
    Ok(same)
}

/// Whether `value`, the value of a merge key, leaves nothing under the literal
/// `<<`. `seen` holds the lists read already.
fn merges_whole<'a>(
    value: &'a YamlNode,
    tree: &MergedNodes<'_, 'a>,
    seen: &mut HashSet<*const YamlNode>,
) -> bool {
    let value = tree.definition(value);
    // Recurses once per nesting level over attacker-controlled depth.
    crate::stack::guard(|| match tree.source(value) {
        MergeSource::Mapping(_) | MergeSource::Nothing => true,
        MergeSource::List { items, .. } => {
            !seen.insert(std::ptr::from_ref(value))
                || items.iter().all(|item| merges_whole(item, tree, seen))
        }
        MergeSource::Unmergeable(_) => false,
    })
}

/// What an edit broke in the keys of `mappings`, taken before it: two entries
/// have the same key now, or a key holds a directive. What was so before the
/// edit does not count.
fn find_key_conflict(
    py: Python<'_>,
    root: &YamlNode,
    mappings: &[MappingReading],
) -> PyResult<Option<KeyConflict>> {
    if mappings.is_empty() {
        return Ok(None);
    }

    let index = AnchorIndex::build(std::slice::from_ref(root));
    let anchors = build_anchor_map(std::slice::from_ref(root));
    for mapping in mappings {
        let pairs = pairs_at(root, &mapping.at)?;
        if !mapping.held_a_directive {
            if let Some(tag) = directive_in_keys(pairs, &index) {
                return Ok(Some(KeyConflict::Directive(tag.to_owned())));
            }
        }

        for (reading, before) in &mapping.before {
            let after = same_keys(py, pairs, *reading, &anchors)?;
            // Two entries have the same key now, and did not before: they were
            // told apart, or one of them was a merge key and is not anymore, or
            // the other way around.
            let is_new = |(position, now): (usize, &SameKey)| {
                let first = now.first;
                let was_same = before[position].first == before[first].first
                    && before[position].merges == now.merges
                    && before[first].merges == after[first].merges;
                first != position && !was_same
            };
            if after.iter().enumerate().any(is_new) {
                return Ok(Some(match mapping.has_the_node_as_key {
                    true => KeyConflict::OwnKey,
                    false => KeyConflict::KeyReading,
                }));
            }
        }
    }
    Ok(None)
}

/// The mapping key `key` as `to_dict()` reads it, for a comparison.
fn read_key(
    py: Python<'_>,
    key: &YamlNode,
    reading: Reading,
    anchors: &AnchorMap<'_>,
    cache: &mut ObjectCache,
) -> PyResult<Py<PyAny>> {
    node_to_python_key(
        py,
        key,
        reading.schema,
        reading.resolve_timestamps,
        anchors,
        cache,
    )
}

/// Run `replace`, which replaces the node at `path` of `doc`. When that breaks
/// a mapping key that reads the node, it is undone, and the conflict returned.
/// The node counts as such a key itself when `own` is set.
fn replace_read_by_keys(
    py: Python<'_>,
    doc: &mut YAMLRocksDocument,
    path: &[PathSeg],
    own: bool,
    replace: impl FnOnce(&mut YAMLRocksDocument) -> PyResult<()>,
) -> PyResult<Option<KeyConflict>> {
    let mappings = mappings_reading(py, doc, path, own)?;
    if mappings.is_empty() {
        return replace(doc).map(|()| None);
    }

    let split = split_document(&doc.nodes, path).ok_or_else(stale_node)?;
    let index = split.index;
    let slot = PinnedSlot::of(&split.document[0], split.inner).ok_or_else(stale_node)?;
    let old = slot.get(&split.document[0]).ok_or_else(stale_node)?.clone();
    replace(doc)?;

    // The path is stale after a rename, so the document is found by its index.
    let root = &mut doc.nodes[index];
    let conflict = find_key_conflict(py, root, &mappings);
    if !matches!(conflict, Ok(None)) {
        *slot.get_mut(root).ok_or_else(stale_node)? = old;
    }
    conflict
}

/// The error for renaming a key to `key`, which another entry of the mapping
/// has already.
fn taken_key_refusal(key: &Bound<'_, PyAny>) -> PyErr {
    let key = key
        .repr()
        .map_or_else(|_| "this key".to_owned(), |repr| repr.to_string());
    pyo3::exceptions::PyValueError::new_err(format!(
        "cannot rename this key to {key}: the mapping has that key already. Delete or \
         rename the other entry first"
    ))
}

/// Whether `node` is written as a block scalar (`|` or `>`).
fn is_block_scalar(node: &YamlNode) -> bool {
    matches!(
        node.kind,
        YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded)
    )
}

/// The error for `insert` naming `neighbour`, a key the mapping has only
/// through a merge key (`<<`): there is no pair of its own to go next to.
fn merged_neighbour_refusal(neighbour: &Bound<'_, PyAny>) -> PyErr {
    let neighbour = neighbour
        .repr()
        .map_or_else(|_| "this key".to_owned(), |repr| repr.to_string());
    pyo3::exceptions::PyKeyError::new_err(format!(
        "cannot insert next to {neighbour}: this mapping has it only through a merge \
         key (<<), so there is no entry here to put the new key next to. Name a key \
         the mapping has itself"
    ))
}

/// The error for `insert` of `key`, a key the mapping has a pair for already.
fn key_present_refusal(key: &Bound<'_, PyAny>) -> PyErr {
    let key = key
        .repr()
        .map_or_else(|_| "this key".to_owned(), |repr| repr.to_string());
    pyo3::exceptions::PyValueError::new_err(format!(
        "cannot insert {key}: this mapping has it already. Assign to it to change \
         its value"
    ))
}

/// The error for `method` with `before=` or `after=` called on `what`, which
/// is no mapping.
fn keyed_insert_refusal(method: &str, what: &str) -> PyErr {
    pyo3::exceptions::PyTypeError::new_err(format!(
        "{method}() with before= or after= needs a mapping, not {what}"
    ))
}

/// The index `pop` was called with, `None` when it was left out. Taking the
/// arguments as they came tells leaving it out apart from passing `None`,
/// which a list refuses like any other index that is no integer.
fn pop_index<'py>(args: &Bound<'py, PyTuple>) -> PyResult<Option<Bound<'py, PyAny>>> {
    match args.len() {
        0 => Ok(None),
        1 => args.get_item(0).map(Some),
        count => Err(pyo3::exceptions::PyTypeError::new_err(format!(
            "pop expected at most 1 argument, got {count}"
        ))),
    }
}

/// Take the item `index` addresses (`None` for the last) out of the sequence
/// at `path` of `root`, and return it as plain data, as `unwrap()` reads it.
/// The item is deleted as `del` deletes it, refused the same way.
fn pop_item(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    index: Option<&Bound<'_, PyAny>>,
    stale: fn() -> PyErr,
) -> PyResult<Py<PyAny>> {
    // Its own `__index__` runs with no borrow held.
    let requested = match index {
        // One too large for an `i64` is past either end of any sequence.
        Some(index) => integer_index(index)?.extract::<i64>().unwrap_or(i64::MAX),
        None => -1,
    };

    let (revision, position, value) = {
        let doc = read_document(root)?;
        let contents = Contents::of(py, &doc, path, stale)?;
        if let Some(shared) = &contents.shared {
            return Err(shared.refusal());
        }
        let YamlNodeKind::Sequence(items) = &contents.node.kind else {
            return Err(not_a_sequence("pop", contents.node));
        };
        if items.is_empty() {
            return Err(pyo3::exceptions::PyIndexError::new_err(
                "pop from empty list",
            ));
        }
        let position = position_of(requested, items.len())
            .ok_or_else(|| pyo3::exceptions::PyIndexError::new_err("pop index out of range"))?;
        let value = node_to_python_with(
            py,
            &items[position],
            contents.reading.schema,
            doc.resolve_timestamps,
            &contents.anchors,
        )?;
        (doc.revision, position, value)
    };

    let mut doc = write_unchanged(root, revision)?;
    remove_entries(&mut doc, path, Removal::Item(position), stale)?;
    Ok(value)
}

/// Where `list.insert` puts an item at `index` in a sequence of `len` items:
/// a negative index counts from the end, and one past either end stops there.
fn insert_position(index: &Bound<'_, PyAny>, len: usize) -> PyResult<usize> {
    let index = integer_index(index)?;
    let len_index = i64::try_from(len).unwrap_or(i64::MAX);
    // An index too large for an `i64` is past either end of any sequence.
    let index = match index.extract::<i64>() {
        Ok(index) => index,
        Err(_) if index.lt(0)? => i64::MIN,
        Err(_) => i64::MAX,
    };
    let position = if index < 0 {
        index.saturating_add(len_index).max(0)
    } else {
        index.min(len_index)
    };
    Ok(usize::try_from(position).unwrap_or(len))
}

/// `index` as a Python `int`, through its `__index__`, or the `TypeError` a
/// `list` raises for anything else.
fn integer_index<'py>(index: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyInt>> {
    index_of(index)?.ok_or_else(|| {
        let name = index
            .get_type()
            .name()
            .map_or_else(|_| "object".to_owned(), |name| name.to_string());
        pyo3::exceptions::PyTypeError::new_err(format!(
            "'{name}' object cannot be interpreted as an integer"
        ))
    })
}

/// The error for a list method (`method`) called on `node`, which is no
/// sequence. A mapping takes `insert` with the key to go next to.
fn not_a_sequence(method: &str, node: &YamlNode) -> PyErr {
    let kind = node_kind_name(node);
    if method == "insert" && kind == "mapping" {
        return pyo3::exceptions::PyTypeError::new_err(
            "insert() on a mapping needs before= or after=, the key the new one goes next to",
        );
    }
    pyo3::exceptions::PyTypeError::new_err(format!("{method}() needs a sequence, not a {kind}"))
}

/// Whether a merge key of `pairs` brings in the key `known`.
fn merges_in<'a>(
    known: &KnownKey<'_>,
    pairs: &'a [(YamlNode, YamlNode)],
    reading: Reading,
    anchors: &AnchorMap<'a>,
) -> bool {
    if let KnownKey::Text("<<") = known {
        return MergeString::of(pairs, reading, anchors).is_merged();
    }

    merged_entry(pairs, reading, anchors, |key_node| {
        known.matches_entry(key_node, reading, anchors)
    })
    .is_some()
}

/// The item of a sequence of `len` items that `key` addresses for a write or
/// delete, a negative index counting from the end, as a `list` reads it.
/// Runs the key's `__index__`, so the caller holds no borrow.
fn sequence_position(key: &Bound<'_, PyAny>, len: usize) -> PyResult<usize> {
    let Some(index) = index_of(key)? else {
        let name = key
            .get_type()
            .name()
            .map_or_else(|_| "object".to_owned(), |name| name.to_string());
        return Err(pyo3::exceptions::PyTypeError::new_err(format!(
            "sequence indices must be integers, not {name}"
        )));
    };

    // An index too large for an `i64` is past either end of any sequence.
    index
        .extract::<i64>()
        .ok()
        .and_then(|index| position_of(index, len))
        .ok_or_else(index_out_of_range)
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

/// The blank lines above the first entry of the collection `node`, or `None`
/// for a node without entries.
fn blank_above_first_entry(node: &mut YamlNode) -> Option<BlankRun> {
    first_entry(&mut node.kind).map(|entry| emit::written_comments(entry).blank_run_before())
}

/// Set the blank lines above the first entry of the collection `node`. Any
/// other node has no such place, so nothing changes.
pub(super) fn set_blank_above_first_entry(node: &mut YamlNode, blank_lines: BlankRun) {
    let Some(entry) = first_entry(&mut node.kind) else {
        return;
    };

    if emit::written_comments(entry).blank_run_before() != blank_lines {
        change_place_comments(entry, |comments| comments.set_blank_before(blank_lines));
    }
}

/// Whether the anchor or tag of `node` stands on a line below its introducer,
/// between the comment lines there and the value.
fn has_properties_below_introducer(node: &YamlNode) -> bool {
    node.properties_below_introducer() && (node.anchor().is_some() || node.tag().is_some())
}

/// Leave `blank_lines` below the last head comment of `node`, which are there
/// for its first entry while it is a block collection (see
/// [`HeadComment::blank_after`]). Nothing changes without blank lines or a
/// comment between them and the `---` of the document.
fn set_blank_below_head(node: &mut YamlNode, blank_lines: BlankRun) {
    if blank_lines.count == 0 {
        return;
    }
    if let Some(last) = node.head_comments_mut().last_mut() {
        if !last.above_marker {
            last.set_blank_after(blank_lines);
        }
    }
}

/// Change the comments that hold `node`'s place in the file being edited:
/// its blank lines and the comments around it. For a value an include
/// directive resolved to, those are the directive's; its own belong to the
/// included file. The directive's are created empty when it had none.
fn change_place_comments<T>(node: &mut YamlNode, change: impl FnOnce(&mut Comments) -> T) -> T {
    if let Some(source) = node.source_mut() {
        return change(source.comments.get_or_insert_with(Box::default));
    }

    // A node keeps its comments split up, so they are changed as one value
    // and put back.
    let mut comments = node.take_comments();
    let result = change(&mut comments);
    node.set_comments(comments);
    result
}

/// Mark `node`'s place in the file being edited as changed. For a value an
/// include directive resolved to, that place is the directive's: marking the
/// content would rewrite the included file instead, and leave the file
/// holding the directive as it was. Returns whether it was a directive's,
/// which no node's modified flag shows the root document, so the caller
/// records it in [`YAMLRocksDocument::directive_edited`] when the directive
/// is written in the root file (see [`written_in_root`]).
fn mark_place_modified(node: &mut YamlNode) -> bool {
    match node.source() {
        Some(_) => {
            change_place_comments(node, |comments| comments.modified = true);
            true
        }
        None => {
            node.mark_modified();
            false
        }
    }
}

/// Mark the new value `node` as the edit it is where it now stands, as
/// [`mark_place_modified`] does. The text of a copied scalar stays the one it
/// was copied with. Where the place has a comment of its own, the one behind
/// the header of a copied block scalar goes.
fn mark_placed(node: &mut YamlNode) {
    let keeps_raw = node.raw_was_copied() && settle_header_comment(node);
    mark_place_modified(node);
    node.set_raw_was_copied(keeps_raw);
}

/// Take the comment behind the header out of the source of the block scalar
/// `node`, when the node has another one. Returns whether that source can be
/// written: with two comments, on the introducer and behind the header, the
/// header alone does not tell which is which.
fn settle_header_comment(node: &mut YamlNode) -> bool {
    let comments = node.comments();
    let has_two = comments.head.iter().any(|comment| comment.behind_header);
    let settled = comments
        .raw
        .and_then(|raw| emit::without_other_header_comment(raw, comments.inline));

    match settled {
        Some(raw) => {
            node.set_raw(Some(raw));
            !has_two
        }
        None => true,
    }
}

/// The value of `item` when the source wrote it as a pair without braces in
/// a flow sequence (`[a: 1]`), and it still holds that one pair. Also with an
/// empty key (`[: 1]`), which a rebuild writes in braces.
fn value_of_pair_without_braces(item: &YamlNode) -> Option<&YamlNode> {
    let YamlNodeKind::Mapping(pairs) = &item.kind else {
        return None;
    };
    let [(_, value)] = pairs.as_slice() else {
        return None;
    };

    let without_braces = item.compact && item.style == NodeStyle::Flow && item.source().is_none();
    without_braces.then_some(value)
}

/// Mark the comments of `node` changed, as [`mark_place_modified`] does.
/// `loaded` are its comments from before the edit. A node still as it was
/// loaded keeps its text, so only its comments are written anew (see
/// [`SourcePlace::Retouched`]). Returns whether it was a directive's place.
fn mark_comment_modified(node: &mut YamlNode, loaded: Comments) -> bool {
    let anchor = node.anchor().map(str::to_owned);
    let tag = node.tag().cloned();
    mark_retouched(node, loaded, anchor, tag, false)
}

/// Mark the comments, anchor or tag of `node` changed, as
/// [`mark_place_modified`] does. `comments`, `anchor` and `tag` are its own
/// from before the edit. A node still as it was loaded keeps its text, so
/// only those are written anew (see [`SourcePlace::Retouched`]). So does a
/// value an edit put in the place of another when only its anchor or tag
/// changed (`properties_only`): its text knows the ones the source holds.
/// Returns whether it was a directive's place.
fn mark_retouched(
    node: &mut YamlNode,
    comments: Comments,
    anchor: Option<String>,
    tag: Option<NodeTag>,
    properties_only: bool,
) -> bool {
    let place = match node.take_source_place().map(|place| *place) {
        // Edited before: what the source holds is still what it was loaded with.
        Some(place @ (SourcePlace::Retouched { .. } | SourcePlace::Rewritten { .. })) => {
            Some(place)
        }
        // A new entry is written whole, with whatever comments and anchor
        // it has by then.
        Some(place @ SourcePlace::Added) => Some(place),
        Some(place @ SourcePlace::Replacing(_)) if properties_only => Some(place),
        // A loaded scalar in a new style, with other comments now too: kept
        // with the comments it was loaded with, which these still are.
        Some(SourcePlace::Replacing(text)) if node.serial() == 0 => Some(SourcePlace::Rewritten {
            text,
            comments: Box::new(comments),
        }),
        Some(_) => None,
        None => node.unedited_text().map(|mut text| {
            text.anchor = anchor;
            text.tag = tag;
            SourcePlace::Retouched {
                text,
                comments: Box::new(comments),
            }
        }),
    };

    // A copy written with the one line of source it was copied with keeps
    // that: its text is as it was.
    let keeps_copied_source = node.raw_was_copied()
        && node
            .comments()
            .raw
            .is_some_and(|raw| emit::one_line_source_outlasts_retouching(node, raw));

    let in_directive = mark_place_modified(node);
    if node.source().is_none() {
        node.set_source_place(place.map(Box::new));
    }
    if keeps_copied_source {
        node.set_raw_was_copied(true);
    }
    node.restore_if_unedited();
    in_directive
}

/// Write the scalar or empty value `node` as `kind`, the same value in
/// another style: a new text, written over the old one. The node stays
/// itself otherwise: its comments, anchor and tag, and what the source holds
/// of it, so setting its old style again restores it, also after its
/// comments changed (see [`SourcePlace::Rewritten`]).
fn rewrite_scalar(node: &mut YamlNode, kind: YamlNodeKind) {
    let place = match node.source_place() {
        Some(SourcePlace::Added) => Some(SourcePlace::Added),
        Some(SourcePlace::Retouched { .. } | SourcePlace::Rewritten { .. }) => {
            node.take_source_place().map(|place| *place)
        }
        _ => node.replaced_text().map(SourcePlace::Replacing),
    };

    node.kind = kind;
    node.mark_modified();
    node.set_source_place(place.map(Box::new));
    node.restore_if_unedited();
}

/// Write the collection at `path` of `doc` in `style`, `"block"` or `"flow"`,
/// for `node.style = ...`. In block style, so are the flow collections inside
/// it (see [`block`]). Flow style is only for one that has it already.
fn set_collection_style(
    doc: &mut YAMLRocksDocument,
    path: &[PathSeg],
    style: &str,
) -> PyResult<()> {
    let node = resolve_path(&doc.nodes, path).ok_or_else(stale_node)?;
    refuse_in_key(path, "style")?;
    if let Some(source) = node.source() {
        return Err(directive_property_refusal(source, "style"));
    }

    // A collection assigned inside a flow one is written in flow style as
    // well, whatever style it holds itself.
    let around_is_flow = written_context(&doc.nodes, path, false, None).in_flow;
    if style == "flow" {
        if around_is_flow || node.style == NodeStyle::Flow {
            return Ok(());
        }
        return Err(pyo3::exceptions::PyValueError::new_err(
            "cannot write a block collection in flow style: only a flow collection can take \
             the other style",
        ));
    }

    if around_is_flow {
        // One that keeps its brackets in either style has nothing to refuse.
        if block::keeps_brackets(node) {
            return Ok(());
        }
        return Err(pyo3::exceptions::PyValueError::new_err(
            "cannot write this node in block style: it is inside a flow collection, so set \
             the style of the outermost one instead",
        ));
    }

    // A file a directory include read has its root here as an entry.
    let is_root = split_document(&doc.nodes, path).is_some_and(|split| {
        split.inner.is_empty()
            || entry_at(&split.document[0], split.inner)
                .is_some_and(|(container, position)| is_member_document(container, position))
    });
    let node = resolve_path_mut(&mut doc.nodes, path).ok_or_else(stale_node)?;
    block::set_block_style(node, is_root);
    Ok(())
}

/// Fail when `path` leads to a mapping key, or into one: a key with another
/// `what` (tag, style) can read as another key, or as a key the mapping has
/// already.
fn refuse_in_key(path: &[PathSeg], what: &str) -> PyResult<()> {
    if path.iter().any(|step| matches!(step, PathSeg::KeyNode(_))) {
        return Err(pyo3::exceptions::PyValueError::new_err(format!(
            "cannot change the {what} of a mapping key, or of a node inside one"
        )));
    }
    Ok(())
}

/// The error for changing the `what` (tag, style) of a node written as the
/// directive `source`: what the source holds there is the directive.
fn directive_property_refusal(source: &IncludeSource, what: &str) -> PyErr {
    pyo3::exceptions::PyValueError::new_err(format!(
        "this node is written as a '{}' directive, which decides its {what}; replace or \
         remove the directive first",
        source.tag.resolved()
    ))
}

/// Put `new_val` in place of the node at `path` of `doc`: in the file and
/// the item slot of the node it replaces, keeping that node's comments,
/// anchor, and tag unless it brings its own (see [`replace_keeping_metadata`]).
fn replace_node_at(
    doc: &mut YAMLRocksDocument,
    path: &[PathSeg],
    mut new_val: YamlNode,
    own: Option<OwnStyle>,
    target: &ValueTarget,
) -> PyResult<()> {
    let styling = match path.last() {
        Some(PathSeg::Index(_)) => Styling::of_item(own, target, &mut new_val),
        _ => Styling::of(own, target),
    };
    let (document_root, steps) = split_document_mut(&mut doc.nodes, path).ok_or_else(stale_node)?;
    // A document root is in no entry, and always written in the root file.
    let file_id = file_at(document_root, steps).unwrap_or(ROOT_FILE_ID);
    place_in_file(&mut new_val, file_id);
    if let Some(id) = item_id_at(document_root, steps) {
        new_val.take_over_item_id(id);
    }
    // The step to a key is stale once the key is another one, and the
    // replacement may have to be undone after that.
    let slot = PinnedSlot::of(document_root, steps).ok_or_else(stale_node)?;
    replace_in_document(
        document_root,
        &doc.file_map,
        new_val,
        styling,
        stale_node,
        |root| slot.get_mut(root),
    )
}

/// Whether the node at `path` sits in the root file: a document root, or an
/// entry of a collection written there. A directive in an included file is
/// that file's to write, and its edit must not make `save()` write the root.
fn written_in_root(roots: &[YamlNode], path: &[PathSeg]) -> bool {
    split_document(roots, path).is_some_and(|document| {
        file_at(&document.document[0], document.inner).is_none_or(|file_id| file_id == 0)
    })
}

/// `key`, marked as the key of an entry an edit added (see
/// [`SourcePlace::Added`]).
fn added_key(key: YamlNode) -> YamlNode {
    let mut key = marked_modified(key);
    key.set_source_place(Some(Box::new(SourcePlace::Added)));
    key
}

/// `node`, marked as an item an edit added to a sequence (see
/// [`SourcePlace::Added`]).
fn added_item(mut node: YamlNode) -> YamlNode {
    mark_placed(&mut node);
    node.set_source_place(Some(Box::new(SourcePlace::Added)));
    node
}

/// `node`, marked as modified so the document re-emits it.
fn marked_modified(mut node: YamlNode) -> YamlNode {
    node.mark_modified();
    node
}

/// Refuse `value`, about to become the entry at `position` (past the end for
/// a new one) of the collection `steps` below `document_root`, when it would
/// nest deeper than the parser reads back from the file it is written in.
/// `None` when `steps` leads nowhere.
///
/// The parser refuses a node that starts at [`MAX_DEPTH`] collections deep,
/// so the collections around the entry and the levels of the value, its
/// scalars counted as one, may add up to that and no more.
///
/// [`MAX_DEPTH`]: crate::limits::MAX_DEPTH
fn refuse_too_deep(
    document_root: &YamlNode,
    steps: &[PathSeg],
    position: usize,
    value: &YamlNode,
) -> Option<PyResult<()>> {
    let container = steps.iter().try_fold(document_root, child_ref)?;
    let file_id = entry_file(container, position);
    let entry = match &container.kind {
        YamlNodeKind::Mapping(pairs) => pairs.get(position).map(|(_, value)| value),
        YamlNodeKind::Sequence(items) => items.get(position),
        _ => None,
    };
    // The collection holds the entry in its own file, or the root collection
    // of the file a merging directory include took the entry from does.
    // A sequence that replaces a whole document of `!include_dir_merge_list`
    // is written as the one item of a sequence, so it still reads back as
    // one entry: that sequence holds it as well.
    let wrapped = matches!(value.kind, YamlNodeKind::Sequence(_))
        && container
            .source()
            .and_then(|source| source.content_source().directory())
            .is_some_and(|directory| directory.form == DirectoryForm::MergeList)
        && is_member_document(container, position);
    let held = file_id == container.content_file_id()
        || entry.is_some_and(|entry| merged_member_of(container, entry) == Some(file_id));
    let enclosing =
        holders_in_file(document_root, steps, file_id) + usize::from(held) + usize::from(wrapped);

    Some(too_deep(enclosing + nesting_depth(value)))
}

/// Fail when a value nested `depth` levels deep, what holds it included, is
/// past what the parser reads back.
fn too_deep(depth: usize) -> PyResult<()> {
    if depth <= crate::limits::MAX_DEPTH {
        return Ok(());
    }
    Err(pyo3::exceptions::PyValueError::new_err(format!(
        "value is too deeply nested to write here: {depth} levels deep with what \
         holds it, past the maximum nesting depth ({}) the document is read back with",
        crate::limits::MAX_DEPTH
    )))
}

/// How many of the collections holding the node `steps` below
/// `document_root` are written in the file `file_id`: how deep that file
/// nests a value put there, before the value's own levels. The collections
/// of a file that includes this one are written in that file, not here.
fn holders_in_file(document_root: &YamlNode, steps: &[PathSeg], file_id: u32) -> usize {
    let mut holder = document_root;
    let mut holders = 0;
    for step in steps {
        if holder.content_file_id() == file_id {
            holders += 1;
        }
        let Some(child) = child_ref(holder, step) else {
            break;
        };
        // A directory include that merges its files takes their root
        // collections away, but each still holds its entries in its file.
        if merged_member_of(holder, child) == Some(file_id) {
            holders += 1;
        }
        holder = child;
    }
    holders
}

/// The file whose root collection holds `child`, an entry of `container`,
/// when `container` is the content of a directory include that merged the
/// entries of that root into it (`!include_dir_merge_named`, or a sequence
/// document of `!include_dir_merge_list`). See [`merged_root_file`].
fn merged_member_of(container: &YamlNode, child: &YamlNode) -> Option<u32> {
    let directory = container.source()?.content_source().directory()?;
    let (position, entries) = match &container.kind {
        YamlNodeKind::Mapping(pairs) => (
            pairs
                .iter()
                .position(|(key, value)| std::ptr::eq(key, child) || std::ptr::eq(value, child))?,
            pairs.len(),
        ),
        YamlNodeKind::Sequence(items) => (
            items.iter().position(|item| std::ptr::eq(item, child))?,
            items.len(),
        ),
        _ => return None,
    };

    if position >= entries {
        return None;
    }
    let position = directory.file_position(container, position)?;
    merged_root_file(directory, position)
}

/// The file whose root collection holds the entry at `position` of the
/// content `directory` read, when the document it is from was merged into
/// that content. That is the member file, unless the member's root is a
/// directive: then the root collection, as `save()` writes it back, is in
/// the file at the end of the directive's chain, or deeper still when that
/// is a merging directory include in turn.
///
/// `position` counts the entries the files hold: the caller leaves out the
/// items an edit added (see [`IncludedDirectory::file_position`]).
fn merged_root_file(directory: &IncludedDirectory, position: usize) -> Option<u32> {
    // Entries line up with the files by position, unless an edit added a
    // key or replaced the content: then no file holds them (see
    // `IncludedDirectory`).
    let lines_up = matches!(
        directory.change,
        None | Some(crate::roundtrip::ast::DirectoryChange::Removed)
    );
    if !lines_up {
        return None;
    }

    let mut first = 0;
    for member in &directory.members {
        for document in &member.documents {
            let entries = document.layout.entry_count();
            if position < first + entries {
                let DocumentLayout::Merged { shell, .. } = &document.layout else {
                    return None;
                };
                let Some(directive) = shell.source() else {
                    return Some(member.file_id);
                };

                let end = directive.content_source();
                return match end.directory() {
                    Some(inner) if inner.entry_count() == entries => {
                        merged_root_file(inner, position - first)
                    }
                    Some(_) => None,
                    None => end.target_file(),
                };
            }
            first += entries;
        }
    }
    None
}

/// How many nodes deep `node` nests where it is written, itself included: a
/// scalar is one, and a collection one more than its deepest child. A
/// directive kept in it is one as well, since what it read is in its own file.
fn nesting_depth(node: &YamlNode) -> usize {
    if node.source().is_some() {
        return 1;
    }

    // As deep as aliases nested the copy, past what the parser reads.
    crate::stack::guard(|| {
        let deepest_child = match &node.kind {
            YamlNodeKind::Mapping(pairs) => pairs
                .iter()
                .map(|(key, value)| nesting_depth(key).max(nesting_depth(value)))
                .max(),
            YamlNodeKind::Sequence(items) => items.iter().map(nesting_depth).max(),
            _ => None,
        };
        1 + deepest_child.unwrap_or(0)
    })
}

/// Record that `value`, built from Python for an edit, is written in the file
/// `file_id`: every node of it, since an alias can later be made of any of
/// them. A value built from Python starts out in the root file, and an anchor
/// or alias is scoped to the file it is written in. Left there, a value
/// assigned in an included file would take over the root file's anchor
/// instead of its own file's.
///
/// They are not in the text that was loaded, so a copy of a loaded node, which
/// comes here with the position of its original, loses it.
fn place_in_file(value: &mut YamlNode, file_id: u32) {
    // Grow the native stack on demand: a value is as deep as the Python object
    // it was built from. See [`crate::stack`].
    crate::stack::guard(|| {
        // The content of a directive kept in the value is in its own file, and
        // stays where it is there. A secret, an environment variable and what
        // has no file of its own, like a directory, are where the directive is.
        if let Some(source) = value.source() {
            let is_in_place = matches!(source.tag.resolved(), "!secret" | "!env_var");
            if is_in_place || value.span.file_id == file_id {
                value.be_written_in(file_id);
            }
            return;
        }
        value.be_written_in(file_id);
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
    let (parent, position) = entry_at(document_root, steps)?;
    Some(entry_file(parent, position))
}

/// The collection holding the node at `steps` below `document_root`, and the
/// position of its entry there. `None` for the document root itself, or a
/// path that does not lead anywhere.
fn entry_at<'a>(document_root: &'a YamlNode, steps: &[PathSeg]) -> Option<(&'a YamlNode, usize)> {
    let (last, parent_steps) = steps.split_last()?;
    let parent = parent_steps.iter().try_fold(document_root, child_ref)?;
    Some((parent, step_position(parent, last)?))
}

/// The position of the entry `step` leads to in the collection `node`.
fn step_position(node: &YamlNode, step: &PathSeg) -> Option<usize> {
    match (&node.kind, step) {
        (YamlNodeKind::Mapping(pairs), PathSeg::Key(step) | PathSeg::KeyNode(step)) => {
            step.position(pairs)
        }
        (YamlNodeKind::Sequence(items), PathSeg::Index(step)) => step.position(items),
        _ => None,
    }
}

/// The identity of the sequence item at `steps` below `document_root`, which
/// a node written in its place takes over, so a cursor on the item stays on
/// it. `None` when the steps end anywhere but at a sequence item.
fn item_id_at(document_root: &YamlNode, steps: &[PathSeg]) -> Option<ItemId> {
    match steps.last()? {
        PathSeg::Index(_) => descend(document_root, steps).map(YamlNode::item_id),
        _ => None,
    }
}

/// Whether the entry at `position` of `container` is the whole of a
/// document a directory include read: the value under a `_named` key, an
/// item of a `_list`, or a `_merge_list` document that is no sequence. It is
/// that document's root in the file it was read from.
fn is_member_document(container: &YamlNode, position: usize) -> bool {
    container
        .source()
        .and_then(|source| source.content_source().directory())
        .and_then(|directory| directory.member_document_at(container, position))
        .is_some_and(|document| matches!(document.layout, DocumentLayout::Whole))
}

/// Whether the value converted for `target` is the very node it would replace,
/// so the assignment changes nothing.
fn is_own_place(target: &ValueTarget) -> bool {
    target
        .landing
        .as_ref()
        .is_some_and(|landing| landing.is_own_place())
}

/// Record in `doc` what the parsed nodes copied into the value of `target`
/// bring along, once that value is written.
fn finish_landing(doc: &mut YAMLRocksDocument, target: &ValueTarget) {
    if let Some(landing) = &target.landing {
        landing.finish(doc);
    }
}

/// How the value an edit puts in the place of another is styled.
#[derive(Clone, Copy)]
enum Styling {
    /// As an assigned value: under the tag of the one it replaces, and where
    /// it picks its own style, in the quotes or the block style of that one.
    Assigned(Option<OwnStyle>),
    /// As an assigned value that holds a copy of the one it replaces, and
    /// the comments inside that one with it.
    Wrapping { is_item: bool },
    /// As an assigned value that holds a copy of the value of the pair it
    /// replaces, a pair without braces in a flow sequence, and the comment
    /// behind that pair with it.
    WrappingPairValue,
    /// As the parsed node it is a copy of.
    Copied,
}

impl Styling {
    /// The styling of the value converted for `target`.
    fn of(own: Option<OwnStyle>, target: &ValueTarget) -> Self {
        match &target.landing {
            Some(landing) if landing.is_whole_copy() => Self::Copied,
            Some(landing) if landing.wraps_replaced() => Self::Wrapping { is_item: false },
            Some(landing) if landing.wraps_pair_value() => Self::WrappingPairValue,
            _ => Self::Assigned(own),
        }
    }

    /// The styling of `item`, the value converted for `target` in the place of
    /// a sequence item. The comments inside a copy go below its dash.
    fn of_item(own: Option<OwnStyle>, target: &ValueTarget, item: &mut YamlNode) -> Self {
        if let Some(landing) = &target.landing {
            landing.settle_inside_item(item);
        }
        match Self::of(own, target) {
            Self::Wrapping { .. } => Self::Wrapping { is_item: true },
            styling => styling,
        }
    }
}

/// Fail when `value`, about to take the place of the node at `path` of `doc`,
/// would nest deeper than the parser reads back (see [`refuse_too_deep`]).
fn refuse_too_deep_at(doc: &YAMLRocksDocument, path: &[PathSeg], value: &YamlNode) -> PyResult<()> {
    let split = split_document(&doc.nodes, path).ok_or_else(stale_node)?;
    let root = &split.document[0];
    match entry_at(root, split.inner) {
        Some((_, position)) => {
            let holder = &split.inner[..split.inner.len() - 1];
            refuse_too_deep(root, holder, position, value).ok_or_else(stale_node)?
        }
        None => too_deep(nesting_depth(value)),
    }
}

/// Replace `target` with `new_val`, keeping the metadata attached to the
/// position rather than to the value: its blank lines and comments, anchor,
/// and tag. An edit then does not silently drop nearby spacing, comments or
/// markup. [`Comments::adopt_position_from`] says which trivia moves over. A
/// value that carries a tag of its own, a value object's, keeps that one.
///
/// A copy of a parsed node brings its tag, or that it has none, and the
/// comments inside it.
fn replace_keeping_metadata(target: &mut YamlNode, mut new_val: YamlNode, styling: Styling) {
    let is_copy = matches!(styling, Styling::Copied);
    // An item an edit added has no text to write over, and its replacement
    // is as new as it was.
    let added = target.is_added();
    // Read here: taking its comments below marks the target as unedited.
    let was_modified = target.modified;
    let replaced = target.replaced_text();
    // The new value starts on the line the old one did, its anchor and tag
    // stay on the line they were written, as they stay with the position. Ones
    // set in front of a value on a line of its own have no such line in the
    // source: with a block collection, they go behind its key or dash.
    let starts_below = target.starts_below_introducer();
    let has_properties = match &replaced {
        Some(loaded) => loaded.anchor.is_some() || loaded.tag.is_some(),
        None => target.anchor().is_some() || target.tag().is_some(),
    };
    let properties_below = target.properties_below_introducer()
        && (has_properties || !new_val.is_filled_block_collection());
    let blank_below = target.blank_run_below_introducer();
    let blanks_behind_introducer = target.blanks_behind_introducer().into();
    let blanks_behind_properties = target.blanks_behind_properties().into();

    // A pair written without braces in a flow sequence (`[a: 1, # note`) has
    // the comment behind it on its value. It is the comment of the item all
    // the same, and stays behind what is written there. A pair that is
    // wrapped goes into the new value with it, and so does its value.
    //
    // A value an include directive resolved to has the comments of the file
    // it was read from, which stay in that file: the one behind the pair is
    // the directive's.
    let comment_behind_pair = match styling {
        Styling::Wrapping { .. } | Styling::WrappingPairValue => None,
        _ => value_of_pair_without_braces(target)
            .and_then(|value| match value.source() {
                Some(source) => source.comments.as_deref().cloned(),
                None => Some(value.to_comments()),
            })
            .filter(|comments| comments.inline.is_some()),
    };

    // A value an include directive resolved to carries the comments of the
    // file it was read from. The position's own are the directive's: those
    // around `!include x.yaml` here, which the new value takes over.
    let mut position_comments = match target.source() {
        Some(source) => source.comments.as_deref().cloned().unwrap_or_default(),
        None => target.take_comments(),
    };
    if let Some(behind) = comment_behind_pair {
        position_comments.inline = behind.inline;
        position_comments.inline_spaces = behind.inline_spaces;
        position_comments.inline_unspaced = behind.inline_unspaced;
        position_comments.blanks_behind_inline = behind.blanks_behind_inline;
    }
    // A tab stays in front of the comment of the value it was loaded with.
    position_comments.blanks_before_inline = Box::default();
    if let Styling::Wrapping { is_item } = styling {
        copy::drop_inside_comments(&mut position_comments, is_item);
    }
    if is_copy {
        copy::adopt_place_comments(&mut new_val, position_comments);
    } else {
        new_val.adopt_position_from(position_comments);
    }
    new_val.set_starts_below_introducer(starts_below);
    new_val.set_properties_below_introducer(properties_below);
    new_val.set_blank_below_introducer(blank_below);
    new_val.set_blanks_behind_introducer(blanks_behind_introducer);
    new_val.set_blanks_behind_properties(blanks_behind_properties);
    new_val.take_flow_place_of(target);
    // Those behind the `:` of a value left out say nothing about a value
    // written there.
    if emit::is_loaded_empty(target) {
        new_val.forget_blanks_of_left_out_value();
    }

    // The blank lines between the comments or properties and the first entry
    // of a block collection stay as well. The entries of an include
    // directive's value are in another file, with their blank lines.
    if target.source().is_none() && target.is_filled_block_collection() {
        let blank_lines = blank_above_first_entry(target).unwrap_or_default();
        if new_val.is_filled_block_collection() {
            set_blank_above_first_entry(&mut new_val, blank_lines);
        } else if !(properties_below && has_properties) {
            set_blank_below_head(&mut new_val, blank_lines);
        }
    }

    // Its anchor is the directive's, so it is the position's too: an alias in
    // this file keeps naming the value there. Its tag is the content's, from
    // the file it was read from, and does not carry over to a value written
    // here.
    //
    // The ones it takes over stay laid out as they were written: in that
    // order, that far apart. The blanks behind those of a value left out are
    // not ones in front of a value (`[ &a  ]`).
    if target.source().is_none() {
        if let Some(written) = target.properties_text() {
            // A null an edit put there has no text either: what tells is the
            // text it stands in the place of.
            let has_no_text = match &replaced {
                Some(loaded) => loaded.range.is_empty(),
                None => !was_modified && target.end_offset <= target.span.offset,
            };
            let is_left_out = matches!(target.kind, YamlNodeKind::Null) && has_no_text;
            let written = if is_left_out {
                written.trim_end_matches([' ', '\t'])
            } else {
                written
            };
            new_val.set_properties_text(written.into());
        }
    }
    new_val.set_anchor(target.take_anchor());
    if target.source().is_none() && new_val.tag().is_none() && !is_copy {
        new_val.set_tag(target.take_tag());
    }
    // A null under the tag it keeps has one spelling that reads back as
    // itself: the tag alone (`key: !t`). With a token after it (`!t null`,
    // `!t ~`) it reads as that text under the tag. So it is no longer a null
    // for the document's null style to spell, but exactly what loading
    // `key: !t` gives, and the emitter writes it that way in every position:
    // after a comment, inside a flow collection, in any null style.
    if new_val.tag().is_some() && matches!(new_val.kind, YamlNodeKind::Null) {
        new_val.synthetic = false;
    }
    // A string in the place of a quoted or block scalar keeps its style, under
    // the tag it took over. A block scalar is never inside a flow collection,
    // and quotes are written the same there.
    if let (Styling::Assigned(Some(own)), YamlNodeKind::Scalar(old_text, old_style)) =
        (styling, &target.kind)
    {
        if target.source().is_none() {
            let context = restyle::StyleContext {
                schemas: &own.schemas,
                resolve_timestamps: own.resolve_timestamps,
                in_flow: false,
            };
            restyle::keep_style(old_text, *old_style, &mut new_val, context);
        }
    }
    // Only a scalar has a line of its own to keep the comment behind a block
    // scalar's header on. Any other value gets it on a line above it.
    if !matches!(new_val.kind, YamlNodeKind::Scalar(..)) && new_val.source().is_none() {
        for comment in new_val.head_comments_mut() {
            comment.behind_header = false;
        }
    }
    keep_document_header(target, &mut new_val);
    mark_placed(&mut new_val);
    new_val.set_source_place(if added {
        Some(Box::new(SourcePlace::Added))
    } else if new_val.source().is_some() {
        // The place of a directive's value is one in the file it reads, and
        // that text is in this one. A new directive rebuilds this file.
        None
    } else {
        replaced.map(|text| Box::new(SourcePlace::Replacing(text)))
    });
    *target = new_val;
}

/// Move the parts of a document root that belong to its place in the stream
/// from `target` to `replacement`: the empty documents around it, its
/// `%YAML`/`%TAG` directives, its `---` and the blank lines at its edges. A
/// nested node has none of them.
///
/// The directives must stay with the document: its `%YAML` picks the schema
/// the replacement was converted under, so dropping it would have the new
/// value read back under another one (`1:20`, written as a 1.2 string, would
/// come back as the 1.1 integer 80).
fn keep_document_header(target: &mut YamlNode, replacement: &mut YamlNode) {
    replacement.set_empty_documents(target.take_empty_documents());
    replacement.set_directives(target.take_directives());
    replacement.explicit_start = target.explicit_start;
    replacement.set_document_spacing(target.take_document_spacing());

    // A value an include directive resolved to has the blanks of its own
    // file's `---`, which are not the ones behind this document's.
    if target.source().is_none() {
        replacement.set_blanks_behind_start_marker(target.blanks_behind_start_marker().into());
    }
}

/// Note on the directory include that read `container`, if one did, that
/// `count` entries were added to its content.
fn note_entries_added(container: &mut YamlNode, count: usize) {
    if let Some(directory) = container
        .source_mut()
        .and_then(IncludeSource::content_directory_mut)
    {
        directory.note_entries_added(count);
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
pub(crate) fn edited_below(node: &YamlNode) -> std::collections::HashSet<*const YamlNode> {
    let mut nodes = edited_nodes(node);
    if node.anchor().is_some() {
        nodes.remove(&std::ptr::from_ref(node));
    }
    nodes
}

/// The error refusing an edit (`action`, as in "deleting this node") that
/// would make the alias `rebound` refer to another definition than it does
/// now. `files` holds the paths of the files an include read, by `file_id`:
/// an alias in an included file is said to be there.
///
/// It compares with the entry file, not with the file of the document's root
/// node: a root that is only `!include child.yaml` carries `child.yaml`'s
/// `file_id`, and an alias there must still name `child.yaml`.
fn rebound_alias_error(action: &str, rebound: &ReboundAlias, files: &[PathBuf]) -> PyErr {
    let name = shown(&rebound.name);
    let line = rebound.span.line + 1;
    let column = rebound.span.column + 1;
    let file_id = rebound.span.file_id;
    let place = if file_id == ROOT_FILE_ID {
        format!("at line {line}, column {column}")
    } else {
        match files.get(file_id as usize) {
            Some(path) => format!("at line {line}, column {column} of {}", shown_path(path)),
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

/// What a delete removes, as far as the first look tells.
enum PlannedRemoval<'k> {
    /// The pairs of a mapping with a key.
    Pairs(PlannedPairs<'k>),
    /// The sequence item at this index.
    Item(usize),
}

/// The pairs of a mapping's own that hold a key, as far as the first look
/// tells.
enum PlannedPairs<'k> {
    /// Every pair with this key, still to be matched under the write borrow.
    Known(KnownKey<'k>),
    /// The pairs at these positions, settled before the write borrow.
    Settled(Vec<usize>),
}

/// What the pairs of a mapping's own that hold a key are looked up for. The
/// two differ in `"<<"` only: see [`MergeString::neighbours`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum PairsFor {
    /// A delete, which removes them.
    Delete,
    /// An insert, which goes next to the first of them.
    Insert,
}

impl PairsFor {
    /// The error for a key the mapping has only through a merge key (`<<`):
    /// it has no pair of its own.
    fn merged_refusal(self, key: &Bound<'_, PyAny>) -> PyErr {
        match self {
            Self::Delete => merged_key_refusal(key),
            Self::Insert => merged_neighbour_refusal(key),
        }
    }
}

/// The pairs of the mapping at `path` of `root` that hold `key`, as far as
/// the first look, `lookup`, and Python `==` tell: those a delete removes, or
/// an insert goes next to, as `purpose` says.
/// Runs the key's own `__eq__`, so the caller holds no borrow. `revision` is
/// the document's revision at the first look.
///
/// A key the mapping has only through a merge key (`<<`) has no pair of its
/// own, which is refused.
#[allow(clippy::too_many_arguments)]
fn plan_own_pairs<'k>(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    key: &Bound<'_, PyAny>,
    lookup: KeyLookup<'k>,
    revision: u64,
    stale: fn() -> PyErr,
    purpose: PairsFor,
) -> PyResult<PlannedPairs<'k>> {
    let keys = match lookup {
        KeyLookup::Known(known) => return Ok(PlannedPairs::Known(known)),
        KeyLookup::Object(keys) => keys,
    };

    let mut positions = all_equal(py, &keys.explicit, key)?;
    // `"<<"` only after the mapping's own keys missed (see `look_up`).
    if positions.is_empty() && keys.is_merge_string(key)? {
        positions = match purpose {
            PairsFor::Delete => keys.merge_string_removes,
            PairsFor::Insert => keys.merge_string_neighbours,
        };
        if positions.is_empty() && keys.merge_string == MergeStringAt::Merged {
            read_unchanged(root, revision)?;
            return Err(purpose.merged_refusal(key));
        }
    } else if positions.is_empty() {
        let merged = merged_object_keys(py, root, path, key, revision, stale)?;
        if first_equal(py, &merged, key)?.is_some() {
            // The comparisons can have changed what the refusal is about.
            read_unchanged(root, revision)?;
            return Err(purpose.merged_refusal(key));
        }
    }
    Ok(PlannedPairs::Settled(positions))
}

/// Settle which pairs of the mapping at `path` of `doc`, which is borrowed
/// for writing, `pairs` plans: in order, none when the mapping has no such
/// key. A key matched in Rust is matched here, with the anchors an alias key
/// reads through. The key is an exact built-in type, so neither matching it
/// nor naming it in an error runs Python code. A key only a merge key (`<<`)
/// brings in is refused, as in [`plan_own_pairs`].
fn settle_own_pairs(
    doc: &YAMLRocksDocument,
    path: &[PathSeg],
    pairs: &PlannedPairs<'_>,
    reading: Reading,
    key: &Bound<'_, PyAny>,
    stale: fn() -> PyErr,
    purpose: PairsFor,
) -> PyResult<Vec<usize>> {
    let known = match pairs {
        PlannedPairs::Known(known) => known,
        PlannedPairs::Settled(positions) => return Ok(positions.clone()),
    };

    let split = split_document(&doc.nodes, path).ok_or_else(stale)?;
    let YamlNodeKind::Mapping(pairs) = &split.node().ok_or_else(stale)?.kind else {
        return Err(stale());
    };
    let anchors = build_anchor_map(split.document).with_files(&doc.file_map);
    let positions = match (&known, purpose) {
        (KnownKey::Text("<<"), PairsFor::Insert) => {
            MergeString::of(pairs, reading, &anchors).neighbours(pairs, reading, &anchors)
        }
        _ => known.all_in(pairs, reading, &anchors),
    };
    if positions.is_empty() && merges_in(known, pairs, reading, &anchors) {
        return Err(purpose.merged_refusal(key));
    }
    Ok(positions)
}

/// What a delete removes.
enum Removal {
    /// The pairs at these positions.
    Pairs(Vec<usize>),
    /// The sequence item at this index.
    Item(usize),
}

/// Delete `container[key]` for the container at `path` of `root`, with the
/// same two steps as [`set_child`]: the key is matched or converted with no
/// borrow held, then the removal happens under one write borrow that checks
/// the document's revision first.
///
/// A key the mapping has only through a merge key (`<<`) has no entry here to
/// delete, so that is refused, naming the merge instead of a missing key.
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
    let planned = match container {
        Container::Mapping(lookup) => PlannedRemoval::Pairs(plan_own_pairs(
            py,
            root,
            path,
            key,
            lookup,
            revision,
            stale,
            PairsFor::Delete,
        )?),
        Container::Sequence { len } => PlannedRemoval::Item(sequence_position(key, len)?),
        Container::Leaf => return Err(not_a_container()),
    };

    let mut doc = write_unchanged(root, revision)?;
    let removal = match planned {
        PlannedRemoval::Pairs(pairs) => Removal::Pairs(settle_own_pairs(
            &doc,
            path,
            &pairs,
            reading,
            key,
            stale,
            PairsFor::Delete,
        )?),
        PlannedRemoval::Item(index) => Removal::Item(index),
    };
    if matches!(&removal, Removal::Pairs(positions) if positions.is_empty()) {
        return Err(pyo3::exceptions::PyKeyError::new_err((key
            .clone()
            .unbind(),)));
    }

    remove_entries(&mut doc, path, removal, stale)
}

/// Take the entries `removal` names out of the container at `path` of `doc`,
/// which is borrowed for writing. Refused, and undone, when an alias would
/// lose its anchor or read another one.
fn remove_entries(
    doc: &mut YAMLRocksDocument,
    path: &[PathSeg],
    removal: Removal,
    stale: fn() -> PyErr,
) -> PyResult<()> {
    let (document_root, inner) = split_document_mut(&mut doc.nodes, path).ok_or_else(stale)?;
    // Guard against orphaning an alias, or handing it to an earlier anchor of
    // its name: if the document has aliases, snapshot the tree, delete, then
    // roll back if any surviving alias now refers to another definition.
    // Aliases never reach across documents, so this document is the whole of
    // what to check.
    let snapshot =
        document_has_aliases(std::slice::from_ref(document_root)).then(|| document_root.clone());
    let node = descend_mut(document_root, inner).ok_or_else(stale)?;
    let was_block = node.is_filled_block_collection();
    let removes_first = match &removal {
        Removal::Pairs(positions) => positions.first() == Some(&0),
        Removal::Item(index) => *index == 0,
    };
    // Copied for a removal of the first entry alone: every other one leaves
    // these lines where they are.
    let leading_blank_lines = removes_first
        .then(|| blank_above_first_entry(node))
        .flatten();
    // The root of an included file keeps its place in that file, which is
    // written on its own.
    let unedited = node.loaded_text();

    // Where the removed entries are among those the files of a directory
    // include hold, which leaves out the entries an edit added, and how many
    // of those go.
    let in_files = directory_positions(node, &removal);
    let (removed, gone) = match (&mut node.kind, removal) {
        (YamlNodeKind::Mapping(pairs), Removal::Pairs(positions)) => {
            let entries = remove_pairs(pairs, &positions);
            (positions, entries)
        }
        (YamlNodeKind::Sequence(items), Removal::Item(index)) => {
            if index >= items.len() {
                return Err(index_out_of_range());
            }
            let entry = RemovedEntry {
                position: index,
                key: None,
                node: items.remove(index),
            };
            (vec![index], vec![entry])
        }
        _ => return Err(stale()),
    };

    // A directory include's content keeps track of which file each entry
    // came from, so an edit is written back to the right one.
    if let Some(directory) = node
        .source_mut()
        .and_then(IncludeSource::content_directory_mut)
    {
        let (positions, added) = in_files;
        if !positions.is_empty() {
            directory.note_removed(&positions);
        }
        for _ in 0..added {
            directory.note_added_entry_removed();
        }
    }

    // The entry that moves up to first place takes over the spacing the old
    // first entry had. Its own blank lines separated it from the entry that is
    // gone; kept, they would open the container (or the document) with a blank
    // line the author never wrote there.
    if removes_first {
        if let Some(blank_lines) = leading_blank_lines {
            set_blank_above_first_entry(node, blank_lines.clone());

            // Without an entry left, they stay below the comment lines that
            // stood above the first one.
            let emptied = was_block && !node.is_filled_block_collection();
            if emptied && node.source().is_none() && !has_properties_below_introducer(node) {
                set_blank_below_head(node, blank_lines);
            }
        }
    }

    // Mark the container modified, so its source text is no longer copied as
    // it is: that still holds the removed entries. It keeps them, to find
    // their lines in that text (see `splice`).
    node.mark_entries_removed(unedited, gone);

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
            *document_root = snapshot;
            return Err(rebound_alias_error(
                "deleting this node",
                &rebound,
                &doc.file_map,
            ));
        }
    }
    Ok(())
}

/// Where the entries `removal` names of `container`, the content of a
/// directory include, are among the entries its files hold, in order, and how
/// many of them an edit added, which none of the files holds. Nothing for
/// any other container.
fn directory_positions(container: &YamlNode, removal: &Removal) -> (Vec<usize>, usize) {
    let is_directory = container
        .source()
        .is_some_and(|source| source.content_source().directory().is_some());
    if !is_directory {
        return (Vec::new(), 0);
    }

    let added: Vec<bool> = match &container.kind {
        YamlNodeKind::Mapping(pairs) => pairs.iter().map(|(key, _)| key.is_added()).collect(),
        YamlNodeKind::Sequence(items) => items.iter().map(YamlNode::is_added).collect(),
        _ => return (Vec::new(), 0),
    };
    let positions = match removal {
        Removal::Pairs(positions) => positions.as_slice(),
        Removal::Item(index) => std::slice::from_ref(index),
    };

    // The positions come in ascending order, so one walk over the entries
    // counts the added ones in front of each.
    let mut in_files = Vec::with_capacity(positions.len());
    let mut added_count = 0;
    let mut added_before = 0;
    let mut wanted = positions.iter().copied().peekable();
    for (position, &is_added) in added.iter().enumerate() {
        if wanted.next_if_eq(&position).is_some() {
            if is_added {
                added_count += 1;
            } else {
                in_files.push(position - added_before);
            }
        }
        if is_added {
            added_before += 1;
        }
    }
    (in_files, added_count)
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
fn remove_pairs(pairs: &mut Vec<(YamlNode, YamlNode)>, positions: &[usize]) -> Vec<RemovedEntry> {
    let mut doomed = positions.iter().peekable();
    let mut kept = Vec::with_capacity(pairs.len());
    let mut removed = Vec::with_capacity(positions.len());
    for (position, (key, node)) in std::mem::take(pairs).into_iter().enumerate() {
        if doomed.next_if_eq(&&position).is_some() {
            removed.push(RemovedEntry {
                position,
                key: Some(key),
                node,
            });
        } else {
            kept.push((key, node));
        }
    }
    *pairs = kept;
    removed
}

/// Whether the explicit key `key_node` reads as the string `<<` (an alias key
/// as its definition).
fn is_merge_string(key_node: &YamlNode, reading: Reading, anchors: &AnchorMap<'_>) -> bool {
    KnownKey::Text("<<").matches_entry(key_node, reading, anchors)
}

/// Whether `entry` sits under the string `<<`: as a literal key, or as what a
/// merge could not fold.
fn is_merge_string_entry(
    entry: &RankedEntry<'_, YamlNode>,
    reading: Reading,
    anchors: &AnchorMap<'_>,
) -> bool {
    entry.leftover || is_merge_string(entry.key, reading, anchors)
}

impl<'a> Kept<'a, YamlNode> {
    /// This value as plain Python, exactly as `to_dict()` gives it.
    ///
    /// The list items that builds are charged to the read's merge budget up
    /// front, as `to_dict()` charges a merge, so a list that aliases repeat
    /// past it is refused before anything is built.
    fn to_python(
        &self,
        py: Python<'_>,
        reading: Reading,
        anchors: &AnchorMap<'a>,
    ) -> PyResult<Py<PyAny>> {
        if !anchors.spend_on_copies(self.items_built(anchors, &mut HashMap::new())) {
            let span = self.first_node().map(|node| node.span).unwrap_or_default();
            return Err(alias_bomb_error(py, span, anchors.files()));
        }

        KeptReader {
            py,
            reading,
            anchors,
            cache: ObjectCache::new(),
            nodes: HashMap::new(),
            paid: false,
        }
        .value(self)
    }

    /// The list items converting this value builds, counting a list once per
    /// time aliases repeat it. `counted` holds the count of each list counted
    /// so far, so a repeated one is not gone through again, and counting
    /// takes time linear in the distinct lists.
    fn items_built(
        &self,
        anchors: &AnchorMap<'a>,
        counted: &mut HashMap<*const Vec<Kept<'a, YamlNode>>, usize>,
    ) -> usize {
        let (Kept::List(items) | Kept::Joined(items)) = self else {
            return 0;
        };
        if let Some(&count) = counted.get(&Rc::as_ptr(items)) {
            return count;
        }

        // A joined list holds the items of each part, flattened one level
        // (see `KeptReader::append_items`); a list holds each item itself.
        let joined = matches!(self, Kept::Joined(_));
        // Lists nest as deep as merge lists do, which the input controls.
        let count = crate::stack::guard(|| {
            items.iter().fold(0usize, |count, item| {
                let built = match item {
                    Kept::Node(node) if joined => match &resolved(node, anchors).kind {
                        YamlNodeKind::Sequence(items) => items.len(),
                        _ => 1,
                    },
                    Kept::Node(_) => 1,
                    _ if joined => item.items_built(anchors, counted),
                    _ => item.items_built(anchors, counted).saturating_add(1),
                };
                count.saturating_add(built)
            })
        });
        counted.insert(Rc::as_ptr(items), count);
        count
    }

    /// The first node this value holds, to say where an error is.
    fn first_node(&self) -> Option<&'a YamlNode> {
        let mut kept = self;
        loop {
            kept = match kept {
                Kept::Node(node) => return Some(node),
                Kept::List(items) => items.first()?,
                Kept::Joined(parts) => parts.first()?,
            };
        }
    }
}

/// Converts a [`Kept`] value to Python for one read, the way `to_dict()`
/// converts it: into one cache, so each definition a kept node reaches is
/// converted once and every alias of it shares the object.
///
/// The list items it builds are charged before it starts (see
/// [`Kept::to_python`]). A node repeated through aliases is converted once
/// and shared, as `to_dict()` shares it, and each repeat is charged what the
/// node expands to (see [`AnchorMap::charge_expansion`]).
struct KeptReader<'r, 'a, 'py> {
    py: Python<'py>,
    reading: Reading,
    anchors: &'r AnchorMap<'a>,
    /// The object of each definition converted so far.
    cache: ObjectCache,
    /// The object of each kept node converted so far, by node.
    nodes: HashMap<*const YamlNode, Py<PyAny>>,
    /// Whether an alias charged already brought in what is read now, so
    /// nothing in it is charged again.
    paid: bool,
}

impl<'a> KeptReader<'_, 'a, '_> {
    /// `kept` as plain Python.
    fn value(&mut self, kept: &Kept<'a, YamlNode>) -> PyResult<Py<PyAny>> {
        match kept {
            Kept::Node(node) => self.node(node),
            Kept::List(items) => {
                let list = PyList::empty(self.py);
                for item in items.iter() {
                    list.append(self.item(item)?)?;
                }
                Ok(list.into_any().unbind())
            }
            Kept::Joined(parts) => {
                let list = PyList::empty(self.py);
                for part in parts.iter() {
                    self.append_items(&list, part)?;
                }
                Ok(list.into_any().unbind())
            }
        }
    }

    /// Append the items `kept` adds to a joined list: a list's items,
    /// flattened one level, or the value itself.
    fn append_items(
        &mut self,
        list: &Bound<'_, PyList>,
        kept: &Kept<'a, YamlNode>,
    ) -> PyResult<()> {
        match kept {
            Kept::Node(node) => match &resolved(node, self.anchors).kind {
                YamlNodeKind::Sequence(items) => {
                    // An alias is charged what it expands to before its
                    // items are taken out of it, which then are paid for.
                    let paid_before = self.paid;
                    if !self.paid && matches!(node.kind, YamlNodeKind::Alias(_)) {
                        if !self.anchors.charge_alias(node) {
                            return Err(alias_bomb_error(self.py, node.span, self.anchors.files()));
                        }
                        self.paid = true;
                    }

                    let appended = items
                        .iter()
                        .try_for_each(|item| list.append(self.item(&Kept::Node(item))?));
                    self.paid = paid_before;
                    appended?;
                }
                _ => list.append(self.item(kept)?)?,
            },
            Kept::List(items) => {
                for item in items.iter() {
                    list.append(self.item(item)?)?;
                }
            }
            Kept::Joined(parts) => {
                for part in parts.iter() {
                    self.append_items(list, part)?;
                }
            }
        }
        Ok(())
    }

    /// One item of a list, already paid for (see [`Kept::to_python`]). Lists
    /// nest as deep as merge lists do, which the input controls.
    fn item(&mut self, kept: &Kept<'a, YamlNode>) -> PyResult<Py<PyAny>> {
        crate::stack::guard(|| self.value(kept))
    }

    /// The node `node` as plain Python.
    fn node(&mut self, node: &'a YamlNode) -> PyResult<Py<PyAny>> {
        let address = std::ptr::from_ref(node);
        if let Some(object) = self.nodes.get(&address) {
            // The same node comes up again only where aliases repeat it. The
            // object is shared, but the data holds it once more, so each
            // repeat is charged what the node expands to, as an alias is.
            if !self.paid
                && !self
                    .anchors
                    .charge_expansion(self.anchors.expanded_size(node))
            {
                return Err(alias_bomb_error(self.py, node.span, self.anchors.files()));
            }

            return Ok(object.clone_ref(self.py));
        }

        // A definition another kept node converted already is charged by the
        // read below, which finds it converted (see `NodeReader::read_node`).
        let object = node_to_python_cached(
            self.py,
            node,
            self.reading.schema,
            self.reading.resolve_timestamps,
            self.anchors,
            &mut self.cache,
            self.paid,
        )?;
        self.nodes.insert(address, object.clone_ref(self.py));
        Ok(object)
    }
}

/// Where a lookup by the string `"<<"` leads in a mapping.
enum MergeString<'a> {
    /// The entry `items()` and `to_dict()` give under `"<<"`: a literal
    /// `"<<"`, or what a merge key keeps because it did not merge. Its own, or
    /// one a merge brings in.
    Entry(RankedEntry<'a, YamlNode>),
    /// Without such an entry, the last merge key of the mapping, at this
    /// position, so `doc["<<"]` keeps reaching `<<: *base`.
    MergeKey(usize),
    Absent,
}

impl<'a> MergeString<'a> {
    /// Where `"<<"` leads in the mapping `pairs`.
    fn of(pairs: &'a [(YamlNode, YamlNode)], reading: Reading, anchors: &AnchorMap<'a>) -> Self {
        let entries = merge_walk(pairs, reading, anchors, |entry| {
            is_merge_string_entry(entry, reading, anchors)
        });
        if let Some(entry) = entries.winner() {
            return Self::Entry(entry);
        }

        pairs
            .iter()
            .rposition(|(key_node, _)| is_ast_merge_key(key_node, anchors))
            .map_or(Self::Absent, Self::MergeKey)
    }

    /// The position of the pair of the mapping `pairs` itself that holds the
    /// value found, if one does.
    fn own_position(&self, pairs: &[(YamlNode, YamlNode)]) -> Option<usize> {
        match self {
            Self::Entry(entry) if entry.kept.is_none() => pairs
                .iter()
                .position(|(key_node, _)| std::ptr::eq(key_node, entry.key)),
            Self::MergeKey(position) => Some(*position),
            _ => None,
        }
    }

    /// Every pair of `pairs` a delete by `"<<"` removes: each literal `"<<"`
    /// when the lookup reaches one, and each merge directive when it reaches
    /// what this mapping's own directives hold. A delete removes the key from
    /// the mapping, so a value collected from several directives goes with
    /// all of them, as one held by a single directive goes with it. An entry
    /// a merge brings in has no pair here.
    fn removes(
        &self,
        pairs: &[(YamlNode, YamlNode)],
        reading: Reading,
        anchors: &AnchorMap<'_>,
    ) -> Vec<usize> {
        let directives = match self {
            Self::Entry(entry) if !entry.merged => entry.leftover,
            Self::MergeKey(_) => true,
            _ => return Vec::new(),
        };

        pairs
            .iter()
            .enumerate()
            .filter(|(_, (key_node, _))| {
                if directives {
                    is_ast_merge_key(key_node, anchors)
                } else {
                    !is_ast_merge_key(key_node, anchors)
                        && is_merge_string(key_node, reading, anchors)
                }
            })
            .map(|(position, _)| position)
            .collect()
    }

    /// Every pair of `pairs` an insert next to `"<<"` goes by: those a
    /// delete removes, or where the lookup reaches a literal `"<<"` a merge
    /// brings in, the mapping's own merge directives. That literal has no
    /// pair here, but the directive that brings it in is the `<<` written in
    /// this mapping.
    fn neighbours(
        &self,
        pairs: &[(YamlNode, YamlNode)],
        reading: Reading,
        anchors: &AnchorMap<'_>,
    ) -> Vec<usize> {
        if !self.is_merged() {
            return self.removes(pairs, reading, anchors);
        }

        pairs
            .iter()
            .enumerate()
            .filter(|(_, (key_node, _))| is_ast_merge_key(key_node, anchors))
            .map(|(position, _)| position)
            .collect()
    }

    /// Whether the entry is only in a mapping a merge brings in.
    fn is_merged(&self) -> bool {
        matches!(self, Self::Entry(entry) if entry.merged)
    }

    /// The same place, without the nodes, to keep past the borrow.
    fn at(&self, pairs: &[(YamlNode, YamlNode)]) -> MergeStringAt {
        match self {
            Self::Absent => MergeStringAt::Absent,
            _ if self.is_merged() => MergeStringAt::Merged,
            _ => self
                .own_position(pairs)
                .map_or(MergeStringAt::Kept, MergeStringAt::Own),
        }
    }
}

/// [`MergeString`] without the nodes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MergeStringAt {
    /// A pair of the mapping's own.
    Own(usize),
    /// An entry a merge brings in.
    Merged,
    /// A value of the mapping's own directives no single node holds.
    Kept,
    Absent,
}

/// The node a view or cursor reads, found under the borrow of its document by
/// following its path the way item access took it.
///
/// A view's path is the one item access took: through an alias into its
/// definition, and into the keys a merge key (`<<`) brings in. So it is
/// followed that way again on every read, and reads whatever the document
/// holds there now. A cursor's path never passes an alias or a merge, so it
/// is followed as it is. The anchors are indexed at most once for the whole
/// read, and only when an alias or a merge needs them.
struct Contents<'d> {
    /// The path followed.
    path: Vec<PathSeg>,
    /// How many leading steps of `path` select the document.
    prefix: usize,
    /// The tree the document is in, which keeps the indexes lookups use.
    tree: &'d DocumentTree,
    /// The position in it of the document the node is in.
    document: usize,
    /// The anchors of that document.
    anchors: AnchorMap<'d>,
    /// How that document reads scalars, and so keys.
    reading: Reading,
    /// The node the path leads to, or the definition of the alias there once
    /// [`followed`](Self::followed).
    node: &'d YamlNode,
    /// The first alias or merge key the path passes through, if any: the node
    /// is then written in another part of the document than the path says.
    shared: Option<Shared>,
    /// Whether the path passes through a merge key.
    merged: bool,
}

/// A child of a node, found by [`Contents::child`] or [`Contents::step`].
struct Child<'d> {
    node: &'d YamlNode,
    /// The step from the node to the child.
    step: PathSeg,
    /// Whether a merge key brings the child in.
    merged: bool,
    /// The value, when no single node holds it (see [`RankedEntry::kept`]):
    /// it reads as a snapshot, and no cursor reaches it.
    kept: Option<Kept<'d, YamlNode>>,
}

/// Where a cursor sits: the path to where its node is written.
struct Place {
    path: Vec<PathSeg>,
    /// Whether it was reached through a merge key (see [`YAMLRocksNode`]).
    merged: bool,
}

impl<'d> Contents<'d> {
    /// The contents of the node at `path`: an alias there is read as its
    /// definition.
    fn of(
        py: Python<'_>,
        doc: &'d YAMLRocksDocument,
        path: &[PathSeg],
        stale: fn() -> PyErr,
    ) -> PyResult<Self> {
        Ok(Self::walk(py, doc, path, stale)?.followed())
    }

    /// The node at `path` itself, an alias there kept as it is written.
    fn walk(
        py: Python<'_>,
        doc: &'d YAMLRocksDocument,
        path: &[PathSeg],
        stale: fn() -> PyErr,
    ) -> PyResult<Self> {
        let split = split_document(&doc.nodes, path).ok_or_else(stale)?;
        let mut contents = Self {
            path: split.prefix.to_vec(),
            prefix: split.prefix.len(),
            tree: &doc.nodes,
            document: split.index,
            anchors: split.anchors().with_files(&doc.file_map),
            reading: doc.reading_at(path),
            node: split.document.first().ok_or_else(stale)?,
            shared: None,
            merged: false,
        };

        for step in split.inner {
            let container = contents.followed();
            let child = container.step(py, step)?.ok_or_else(stale)?;
            contents = container.descend(child);
        }
        Ok(contents)
    }

    /// These contents, with an alias read as the definition it refers to.
    fn followed(mut self) -> Self {
        let node = self.node;
        if let YamlNodeKind::Alias(name) = &node.kind {
            if let Some(definition) = self.anchors.definition(node) {
                self.shared
                    .get_or_insert_with(|| Shared::Alias(name.clone()));
                self.node = definition;
            }
        }
        self
    }

    /// The contents of `child`, a child of this node.
    fn descend(mut self, child: Child<'d>) -> Self {
        self.path.push(child.step);
        self.node = child.node;
        if child.merged {
            self.merged = true;
            self.shared.get_or_insert(Shared::Merge);
        }
        self
    }

    /// The child the path step `step` leads to, read the way item access
    /// took it: a key of the mapping's own, or one a merge key brings in.
    /// Fails only on a merged collection key that cannot be compared (see
    /// [`merged_collection_value`](Self::merged_collection_value)).
    fn step(&self, py: Python<'_>, step: &PathSeg) -> PyResult<Option<Child<'d>>> {
        let node = self.node;
        let (value, merged) = match (&node.kind, step) {
            // An entry or item an edit moved is stepped to where it is now, so
            // a cursor made from here finds it at once.
            (YamlNodeKind::Mapping(pairs), PathSeg::Key(key)) => {
                match self.step_position(key, pairs) {
                    Some(position) => {
                        let (key_node, value) = &pairs[position];
                        let holds = alias_key_holds(key, key_node, &self.anchors);
                        return Ok(holds.then(|| Child {
                            node: value,
                            step: PathSeg::Key(key.clone().at(position)),
                            merged: false,
                            kept: None,
                        }));
                    }
                    None => (self.merged_value(py, pairs, key)?, true),
                }
            }
            (YamlNodeKind::Sequence(items), PathSeg::Index(item)) => {
                return Ok(item.position(items).map(|position| Child {
                    node: &items[position],
                    step: PathSeg::Index(item.moved_to(position)),
                    merged: false,
                    kept: None,
                }));
            }
            _ => (child_ref(node, step), false),
        };

        Ok(value.map(|node| Child {
            node,
            step: step.clone(),
            merged,
            kept: None,
        }))
    }

    /// The value the entry `key` names has in the mapping `pairs` through its
    /// merge keys, when that entry is still the one `to_dict()` reads.
    fn merged_value(
        &self,
        py: Python<'_>,
        pairs: &'d [(YamlNode, YamlNode)],
        key: &KeyStep,
    ) -> PyResult<Option<&'d YamlNode>> {
        let id = match &key.key {
            // No merge brings in a merge key.
            StepKey::Id(KeyId::Merge) => return Ok(None),
            StepKey::Id(id) => id,
            StepKey::Collection(_) => return self.merged_collection_value(py, pairs, key),
        };

        // `"<<"` reads the entry `items()` gives it, which may be a value
        // kept under a merge directive of the mapping merged in. A key of the
        // mapping's own overrides every merged one.
        let known = KnownKey::of(id);
        let entry = if let KnownKey::Text("<<") = known {
            match MergeString::of(pairs, self.reading, &self.anchors) {
                MergeString::Entry(entry) if entry.merged && entry.kept.is_none() => {
                    Some((entry.key, entry.value))
                }
                _ => None,
            }
        } else if self.own_position(&known, pairs).is_some() {
            None
        } else {
            self.merged_entry(&known, pairs)
        };

        // The step was taken to one entry. Once another one wins, the value
        // the step leads to is no longer the one `to_dict()` reads.
        Ok(entry
            .filter(|(key_node, _)| made_from(key, key_node))
            .map(|(_, value)| value))
    }

    /// [`merged_value`](Self::merged_value) for a collection key: the value of
    /// the entry the step was made from, while no entry that outranks it has
    /// an equal key.
    ///
    /// Keys are equal as `to_dict()`'s `dict` has them equal, so the keys that
    /// outrank this one are converted to the built-in tuples they read as and
    /// compared in Python. That runs no code of the caller's, and is charged
    /// to the read's copy budget as `keys()` charges it.
    fn merged_collection_value(
        &self,
        py: Python<'_>,
        pairs: &'d [(YamlNode, YamlNode)],
        key: &KeyStep,
    ) -> PyResult<Option<&'d YamlNode>> {
        let entries = merge_walk(pairs, self.reading, &self.anchors, |entry| {
            key_is_collection(entry.key, &self.anchors)
        })
        .by_rank();
        let Some(at) = entries.iter().position(|entry| {
            entry.merged
                && made_from(key, entry.key)
                && key
                    .key
                    .matches(resolved(entry.key, &self.anchors), self.reading)
        }) else {
            return Ok(None);
        };

        let mut cache = ObjectCache::new();
        let mut read_key = |key_node: &YamlNode| {
            node_to_python_key(
                py,
                key_node,
                self.reading.schema,
                self.reading.resolve_timestamps,
                &self.anchors,
                &mut cache,
            )
        };
        let wanted = read_key(entries[at].key)?;
        for entry in &entries[..at] {
            if read_key(entry.key)?.bind(py).eq(&wanted)? {
                return Ok(None);
            }
        }
        Ok(Some(entries[at].value))
    }

    /// The child `matched` names, found by a lookup in this node.
    fn child(&self, matched: &Match) -> Option<Child<'d>> {
        let node = self.node;
        match (&node.kind, matched) {
            (YamlNodeKind::Sequence(items), Match::Own(index)) => Some(Child {
                node: items.get(*index)?,
                step: PathSeg::Index(ItemStep::of(*index, items.get(*index)?)),
                merged: false,
                kept: None,
            }),
            (YamlNodeKind::Mapping(pairs), Match::Own(position)) => {
                let (key_node, value) = pairs.get(*position)?;
                Some(Child {
                    node: value,
                    step: self.key_step(*position, key_node)?,
                    merged: false,
                    kept: None,
                })
            }
            (YamlNodeKind::Mapping(pairs), Match::MergeString) => self.merge_string_child(pairs),
            (YamlNodeKind::Mapping(pairs), Match::Merged(rank)) => {
                let entry = merge_walk(pairs, self.reading, &self.anchors, |entry| {
                    entry.rank == *rank
                })
                .winner()?;
                Some(Child {
                    node: entry.value,
                    step: self.entry_step(&entry)?,
                    merged: true,
                    kept: None,
                })
            }
            _ => None,
        }
    }

    /// The child `"<<"` leads to in the mapping `pairs` (see [`MergeString`]).
    fn merge_string_child(&self, pairs: &'d [(YamlNode, YamlNode)]) -> Option<Child<'d>> {
        match MergeString::of(pairs, self.reading, &self.anchors) {
            MergeString::Entry(entry) => Some(Child {
                node: entry.value,
                step: self.entry_step(&entry)?,
                merged: entry.merged,
                kept: entry.kept,
            }),
            MergeString::MergeKey(position) => self.child(&Match::Own(position)),
            MergeString::Absent => None,
        }
    }

    /// `child` of this node for Python, the way `[]` gives it: a scalar as
    /// plain Python, a mapping or sequence as a view, and a value no single
    /// node holds as a snapshot.
    fn read_child(
        &self,
        py: Python<'_>,
        root: &Bound<'_, YAMLRocksDocument>,
        resolve_timestamps: bool,
        child: Child<'d>,
    ) -> PyResult<Py<PyAny>> {
        if let Some(kept) = &child.kept {
            return kept.to_python(py, self.reading, &self.anchors);
        }

        wrap_node(
            py,
            root,
            self.child_path(child.step),
            child.node,
            &self.anchors,
            self.reading.schema,
            resolve_timestamps,
        )
    }

    /// The child under the key `known` of this node's mapping `pairs`: the last
    /// pair of its own with that key, else the first entry a merge brings in,
    /// the one `to_dict()` reads.
    fn known_child(
        &self,
        known: &KnownKey<'_>,
        pairs: &'d [(YamlNode, YamlNode)],
    ) -> Option<Child<'d>> {
        if let KnownKey::Text("<<") = known {
            return self.child(&Match::MergeString);
        }
        if let Some(position) = self.own_position(known, pairs) {
            return self.child(&Match::Own(position));
        }

        let (key_node, value) = self.merged_entry(known, pairs)?;
        Some(Child {
            node: value,
            // The mapping has no pair of its own there, so no position either.
            step: self.key_step(0, key_node)?,
            merged: true,
            kept: None,
        })
    }

    /// The index of the keys of the mapping `pairs`, once it is worth one (see
    /// [`DocumentTree::own_keys`]).
    fn own_keys(&self, pairs: &'d [(YamlNode, YamlNode)]) -> Option<Arc<OwnKeys>> {
        self.tree.own_keys(pairs, self.reading, &self.anchors)
    }

    /// The position of the last pair of the mapping `pairs` itself with the key
    /// `known`, which is not `"<<"` (see [`MergeString`]).
    fn own_position(
        &self,
        known: &KnownKey<'_>,
        pairs: &'d [(YamlNode, YamlNode)],
    ) -> Option<usize> {
        if let Some(keys) = self.own_keys(pairs) {
            let matches =
                |key_node: &YamlNode| known.matches_entry(key_node, self.reading, &self.anchors);
            match keys.find(&known.identity(), pairs, matches) {
                Indexed::Found(position) => return Some(position),
                Indexed::Absent => return None,
                Indexed::Unsure => {}
            }
        }
        known.last_in(pairs, self.reading, &self.anchors)
    }

    /// The key and value the mapping `pairs` has through its merge keys for the
    /// key `known`, which is not `"<<"` and no key of its own (see the function
    /// [`merged_entry`]).
    fn merged_entry(
        &self,
        known: &KnownKey<'_>,
        pairs: &'d [(YamlNode, YamlNode)],
    ) -> Option<MergedEntry<'d>> {
        let merges = match self.own_keys(pairs) {
            Some(keys) => keys.has_merge_key,
            None => mapping_has_merge_key(pairs, &self.anchors),
        };
        if !merges {
            return None;
        }

        let matches =
            |key_node: &YamlNode| known.matches_entry(key_node, self.reading, &self.anchors);
        let all_merged = || {
            merge_walk(pairs, self.reading, &self.anchors, |entry| {
                entry.merged && !entry.leftover
            })
            .by_rank()
            .into_iter()
            .map(|entry| (entry.key, entry.value))
            .collect()
        };
        // SAFETY: `pairs` is a mapping of `self.tree`, and a merge walk from
        // there only follows children and aliases, whose definitions are in the
        // same document.
        let index = unsafe {
            self.tree
                .merged_keys(pairs, self.reading, &self.anchors, all_merged)
        };
        if let Some(keys) = index {
            match keys.find(&known.identity(), matches) {
                Indexed::Found(entry) => return Some(entry),
                Indexed::Absent => return None,
                Indexed::Unsure => {}
            }
        }
        merged_entry(pairs, self.reading, &self.anchors, matches)
            .map(|entry| (entry.key, entry.value))
    }

    /// Where the path step `step` leads in the mapping `pairs` itself:
    /// [`KeyStep::position`], without searching all of a large mapping for an
    /// entry that is not there, as a merge brings it in.
    fn step_position(&self, step: &KeyStep, pairs: &'d [(YamlNode, YamlNode)]) -> Option<usize> {
        let id = match &step.key {
            // An alias key is found by its origin alone, whatever it reads as.
            StepKey::Id(id) if !step.alias_key && !step.is_in_place(pairs) => id,
            _ => return step.position(pairs),
        };

        if let Some(keys) = self
            .own_keys(pairs)
            .filter(|_| step.reading == self.reading)
        {
            match keys.find(id, pairs, |key_node| id.matches(key_node, self.reading)) {
                Indexed::Absent => return None,
                // Another repeat of the key can be the last one.
                Indexed::Found(position) if step.origin == Some(pairs[position].0.origin()) => {
                    return Some(position)
                }
                _ => {}
            }
        }
        step.position(pairs)
    }

    /// The step to the value of the pair at `position` of its mapping, keyed by
    /// `key_node`. An alias key (`*k : v`) is stepped to by the definition it
    /// reads as. `None` when that alias refers to nothing.
    fn key_step(&self, position: usize, key_node: &YamlNode) -> Option<PathSeg> {
        let step = match key_node.kind {
            YamlNodeKind::Alias(_) => {
                KeyStep::of_alias_key(key_node, self.anchors.definition(key_node)?, self.reading)
            }
            _ => KeyStep::of(key_node, self.reading),
        };
        step.map(|step| PathSeg::Key(step.at(position)))
    }

    /// The step to the value of `entry`, an entry of this mapping. What a merge
    /// key of a mapping merged in keeps is the `"<<"` entry here, and is
    /// stepped to as that.
    fn entry_step(&self, entry: &RankedEntry<'_, YamlNode>) -> Option<PathSeg> {
        if entry.merged && entry.leftover {
            return Some(PathSeg::Key(KeyStep::merge_string(entry.key, self.reading)));
        }
        self.key_step(entry.position, entry.key)
    }

    /// The path one `step` below this node.
    fn child_path(&self, step: PathSeg) -> Vec<PathSeg> {
        let mut path = self.path.clone();
        path.push(step);
        path
    }

    /// The entries of this node's mapping `pairs` as `to_dict()` reads them, in
    /// its order, each with its key as `to_dict()` keys its `dict` by it.
    ///
    /// Keys are told apart by Python equality (`1`, `1.0` and `true` are one
    /// key), and the key of an entry is the one first met, as a `dict` keeps
    /// the key it was first given. A collection key is a tuple. Only keys are
    /// converted; the values are the document's own nodes.
    fn entries(
        &self,
        py: Python<'_>,
        pairs: &'d [(YamlNode, YamlNode)],
    ) -> PyResult<Vec<(Py<PyAny>, RankedEntry<'d, YamlNode>)>> {
        let mut cache = ObjectCache::new();
        let mut keys = Vec::new();
        let places = PyDict::new(py);
        let walk = merge_walk(pairs, self.reading, &self.anchors, |_| true);
        let entries = walk.merged(|key_node, next_place| {
            let key = node_to_python_entry_key(
                py,
                key_node,
                self.reading.schema,
                self.reading.resolve_timestamps,
                &self.anchors,
                &mut cache,
            )?;
            if let Some(place) = places.get_item(&key)? {
                return place.extract();
            }

            places.set_item(&key, next_place)?;
            keys.push(key);
            Ok::<_, PyErr>(next_place)
        })?;
        Ok(keys.into_iter().zip(entries).collect())
    }

    fn is_sequence(&self) -> bool {
        matches!(self.node.kind, YamlNodeKind::Sequence(_))
    }

    /// The place of a cursor on this node, as [`walk`](Self::walk) found it.
    fn place(self) -> PyResult<Place> {
        if self.shared.is_none() {
            return Ok(Place {
                path: self.path,
                merged: false,
            });
        }

        Ok(Place {
            path: self.path_of(self.node)?,
            merged: self.merged,
        })
    }

    /// The place of a cursor on `child`, a child of this node.
    fn place_of(&self, child: Child<'d>) -> PyResult<Place> {
        if self.shared.is_none() && !child.merged {
            return Ok(Place {
                path: self.child_path(child.step),
                merged: false,
            });
        }

        Ok(Place {
            path: self.path_of(child.node)?,
            merged: self.merged || child.merged,
        })
    }

    /// The path to where `node` is written, for a node a path through an
    /// alias or a merge reached. Only a cursor needs it. Searches the document,
    /// until cursors asked often enough for an index of it.
    fn path_of(&self, node: &YamlNode) -> PyResult<Vec<PathSeg>> {
        let root = &self.tree[self.document];
        let inner = self
            .indexed_path_of(node)
            .or_else(|| node_path(root, node, self.reading))
            .ok_or_else(|| {
                pyo3::exceptions::PyValueError::new_err(
                    "this node is in a place no cursor can reach",
                )
            })?;

        let mut path = self.path[..self.prefix].to_vec();
        path.extend(inner);
        Ok(path)
    }

    /// The path [`node_path`] finds for `node`, by the index of where each node
    /// hangs. `None` without an index, or when no path is found.
    fn indexed_path_of(&self, node: &YamlNode) -> Option<Vec<PathSeg>> {
        let positions = self.tree.parents(self.document)?.positions_to(node)?;
        let mut path = Vec::with_capacity(positions.len());
        let mut at = &self.tree[self.document];
        for position in positions {
            match &at.kind {
                YamlNodeKind::Mapping(pairs) => {
                    let (key_node, value) = pairs.get(position)?;
                    path.push(self.key_step(position, key_node)?);
                    at = value;
                }
                YamlNodeKind::Sequence(items) => {
                    at = items.get(position)?;
                    path.push(PathSeg::Index(ItemStep::of(position, at)));
                }
                _ => return None,
            }
        }
        Some(path)
    }
}

/// Whether the step `step` was made from the key node `key_node`. A key turned
/// into an alias keeps its origin, so a step made from the key it was is stale,
/// as [`KeyStep::position`] has it for a key of the mapping's own.
fn made_from(step: &KeyStep, key_node: &YamlNode) -> bool {
    let same_kind = matches!(key_node.kind, YamlNodeKind::Alias(_)) == step.alias_key;
    same_kind && step.origin == Some(key_node.origin())
}

/// The error for a mapping-only call on something else.
fn not_a_mapping() -> PyErr {
    pyo3::exceptions::PyTypeError::new_err("node is not a mapping")
}

/// `len()` of the container at `path`: the keys `to_dict()` gives a mapping,
/// the items of a sequence.
fn container_len(
    py: Python<'_>,
    doc: &YAMLRocksDocument,
    path: &[PathSeg],
    stale: fn() -> PyErr,
) -> PyResult<usize> {
    let contents = Contents::of(py, doc, path, stale)?;
    Ok(match &contents.node.kind {
        YamlNodeKind::Mapping(pairs) => contents.entries(py, pairs)?.len(),
        YamlNodeKind::Sequence(items) => items.len(),
        _ => 1,
    })
}

/// `keys()` of the mapping at `path`, in `to_dict()` order, the keys its merge
/// keys bring in included.
fn container_keys<'py>(
    py: Python<'py>,
    doc: &YAMLRocksDocument,
    path: &[PathSeg],
    stale: fn() -> PyErr,
) -> PyResult<Bound<'py, PyList>> {
    let contents = Contents::of(py, doc, path, stale)?;
    let YamlNodeKind::Mapping(pairs) = &contents.node.kind else {
        return Err(not_a_mapping());
    };

    let entries = contents.entries(py, pairs)?;
    PyList::new(py, entries.into_iter().map(|(key, _)| key))
}

/// One entry of a container: a mapping's key (`None` for a sequence item) and
/// its value.
type ContainerItem = (Option<Py<PyAny>>, Py<PyAny>);

/// The keys and values of the container at `path` of `root`, each value as
/// `[]` reads it: `(key, value)` for a mapping, `(None, item)` for a
/// sequence.
fn container_items(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    stale: fn() -> PyErr,
) -> PyResult<Vec<ContainerItem>> {
    let doc = read_document(root)?;
    let contents = Contents::of(py, &doc, path, stale)?;
    let wrap = |step: Option<PathSeg>, value: &YamlNode| match step {
        Some(step) => wrap_node(
            py,
            root,
            contents.child_path(step),
            value,
            &contents.anchors,
            contents.reading.schema,
            doc.resolve_timestamps,
        ),
        // A value no step leads to, its key an alias that refers to nothing,
        // can still be read, as a snapshot.
        None => node_to_python_with(
            py,
            value,
            contents.reading.schema,
            doc.resolve_timestamps,
            &contents.anchors,
        ),
    };

    match &contents.node.kind {
        YamlNodeKind::Mapping(pairs) => contents
            .entries(py, pairs)?
            .into_iter()
            .map(|(key, entry)| {
                let value = match &entry.kept {
                    Some(kept) => kept.to_python(py, contents.reading, &contents.anchors)?,
                    None => wrap(contents.entry_step(&entry), entry.value)?,
                };
                Ok((Some(key), value))
            })
            .collect(),
        YamlNodeKind::Sequence(items) => items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let step = PathSeg::Index(ItemStep::of(index, item));
                Ok((None, wrap(Some(step), item)?))
            })
            .collect(),
        _ => Err(not_a_container()),
    }
}

/// An iterator over the container at `path` of `root`: a mapping's keys as
/// `keys()` lists them, a sequence's items as `[]` reads them.
fn iterate(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    stale: fn() -> PyErr,
) -> PyResult<Py<PyAny>> {
    let doc = read_document(root)?;
    let is_mapping = matches!(
        Contents::of(py, &doc, path, stale)?.node.kind,
        YamlNodeKind::Mapping(_)
    );

    let list = if is_mapping {
        container_keys(py, &doc, path, stale)?
    } else {
        drop(doc);
        let items = container_items(py, root, path, stale)?;
        PyList::new(py, items.into_iter().map(|(_, item)| item))?
    };
    Ok(list.try_iter()?.into_any().unbind())
}

/// `values()` of the mapping at `path` of `root`, in `keys()` order, each as
/// `[]` reads it.
fn container_values(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    stale: fn() -> PyErr,
) -> PyResult<Py<PyAny>> {
    let items = mapping_items(py, root, path, stale)?;
    Ok(PyList::new(py, items.into_iter().map(|(_, value)| value))?
        .into_any()
        .unbind())
}

/// `items()` of the mapping at `path` of `root`: `(key, value)` tuples in
/// `keys()` order, each value as `[]` reads it.
fn container_pairs(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    stale: fn() -> PyErr,
) -> PyResult<Py<PyAny>> {
    let items = mapping_items(py, root, path, stale)?;
    let tuples = items
        .into_iter()
        .map(|(key, value)| PyTuple::new(py, [key, value]))
        .collect::<PyResult<Vec<_>>>()?;
    Ok(PyList::new(py, tuples)?.into_any().unbind())
}

/// The `(key, value)` pairs of the mapping at `path` of `root`; anything else
/// raises the `TypeError` `keys()` raises.
fn mapping_items(
    py: Python<'_>,
    root: &Bound<'_, YAMLRocksDocument>,
    path: &[PathSeg],
    stale: fn() -> PyErr,
) -> PyResult<Vec<(Py<PyAny>, Py<PyAny>)>> {
    {
        let doc = read_document(root)?;
        if !matches!(
            Contents::of(py, &doc, path, stale)?.node.kind,
            YamlNodeKind::Mapping(_)
        ) {
            return Err(not_a_mapping());
        }
    }

    container_items(py, root, path, stale)?
        .into_iter()
        .map(|(key, value)| key.map(|key| (key, value)).ok_or_else(not_a_mapping))
        .collect()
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
    let (revision, documents) = {
        let this = read_document(slf)?;
        if this.nodes.len() == 1 {
            drop(this);
            return get_child(py, slf, &[], key, stale_view);
        }
        (this.revision, this.nodes.len())
    };

    // The index is converted with no borrow held: an `__index__` method is
    // free to read this document. One that changes it fails the read, since
    // the index may now name a different document.
    let not_an_index = || {
        LookupFailure::Missing(pyo3::exceptions::PyKeyError::new_err(
            "multi-document access requires an integer index",
        ))
    };
    let index = index_of(key)?.ok_or_else(not_an_index)?;
    let this = read_unchanged(slf, revision)?;

    // A negative index counts from the last document, as in a `list`, and
    // one too large for an `i64` is past either end.
    let idx = index
        .extract::<i64>()
        .ok()
        .and_then(|index| position_of(index, documents))
        .ok_or_else(|| LookupFailure::Missing(index_out_of_range()))?;
    let node = this
        .nodes
        .get(idx)
        .ok_or_else(|| LookupFailure::Missing(index_out_of_range()))?;
    // Anchors do not cross document boundaries, so a document's
    // aliases resolve against its own anchors only.
    let anchors = build_anchor_map(std::slice::from_ref(node)).with_files(&this.file_map);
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
/// Uses an atomic write that replaces a symlink at `path` instead of following
/// it. The directories above `path` are followed: for an included file,
/// [`YAMLRocksDocument::confine_write_back`] checks where they lead.
fn write_file(path: &std::path::Path, bytes: &[u8]) -> PyResult<()> {
    crate::safe_io::atomic_write(path, bytes).map_err(|error| cannot_write(path, &error))
}

/// The `OSError` for a file `save` cannot write.
fn cannot_write(path: &Path, error: &std::io::Error) -> PyErr {
    pyo3::exceptions::PyOSError::new_err(format!("cannot write {}: {error}", shown_path(path)))
}

/// The 1-based `(start_line, start_column, end_line, end_column)` source range
/// of a node, as a Python tuple.
///
/// The end position is the node's exact source end (`end_line`/`end_column`,
/// derived by the composer from the true end byte offset), so it is correct for
/// quoted and escaped scalars, not just plain ones, and lands past the closing
/// bracket of a flow collection.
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
        if node.modified {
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

/// Recursively collect `(path, value)` for every leaf under `node`, as
/// `to_dict()` has them.
///
/// A leaf is a scalar, or a value written somewhere else: an alias, or what a
/// merge key brings in, whole. Stepping into those would list the leaves of
/// one definition again at every place that uses it, which nested aliases and
/// merges repeat exponentially, under paths an edit is refused at.
fn collect_leaves<'py>(
    py: Python<'py>,
    node: &YamlNode,
    path: &mut Vec<Bound<'py, PyAny>>,
    out: &Bound<'py, PyList>,
    reader: &mut NodeReader<'_, '_, 'py, Plain>,
) -> PyResult<()> {
    // Grow the native stack on demand so walking a deeply nested document cannot
    // overflow a small thread stack. See [`crate::stack`].
    crate::stack::guard(|| collect_leaves_inner(py, node, path, out, reader))
}

fn collect_leaves_inner<'py>(
    py: Python<'py>,
    node: &YamlNode,
    path: &mut Vec<Bound<'py, PyAny>>,
    out: &Bound<'py, PyList>,
    reader: &mut NodeReader<'_, '_, 'py, Plain>,
) -> PyResult<()> {
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            for (key, entry) in reader.entries(pairs)? {
                path.push(key);
                match entry {
                    Entry::Own(value) => collect_leaves(py, value, path, out, reader)?,
                    Entry::Merged(value) => {
                        reader.charge_path(node, path.len())?;
                        out.append((PyTuple::new(py, &*path)?, value))?;
                    }
                }
                path.pop();
            }
        }
        YamlNodeKind::Sequence(items) => {
            for (i, item) in items.iter().enumerate() {
                path.push(i.into_pyobject(py)?.into_any());
                collect_leaves(py, item, path, out, reader)?;
                path.pop();
            }
        }
        _ => out.append((PyTuple::new(py, &*path)?, reader.read(node)?))?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        document_index, document_prefix, keep_empty_documents, resolve_head, resolve_head_mut,
        resolve_path, resolve_path_mut, stamp_yaml_1_2, HeadScope, ItemStep, KnownKey, PathSeg,
        YAMLRocksDocument,
    };
    use crate::encode::NullStyle;
    use crate::key_text::Reading;
    use crate::parser::ParseOptions;
    use crate::resolver::Schema;
    use crate::roundtrip::anchors::AnchorMap;
    use crate::roundtrip::ast::{YamlNode, YamlNodeKind};
    use crate::roundtrip::composer::{compose, compose_stream_with};
    use crate::roundtrip::emit::emit_roundtrip_all_with;
    use crate::roundtrip::key::{KeyId, KeyStep, StepKey};
    use crate::roundtrip::source_text::SourceText;

    /// Remove root `idx` the way `del doc[idx]` does and re-emit the stream.
    fn delete_root(input: &str, idx: usize) -> String {
        let mut nodes = compose(input).unwrap();
        let mut removed = nodes.remove(idx);
        if let Some(empty_documents) = removed.take_empty_documents() {
            keep_empty_documents(&mut nodes, idx, *empty_documents);
        }
        String::from_utf8(emit_roundtrip_all_with(&nodes, NullStyle::Null).unwrap()).unwrap()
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
    fn stamps_in_the_line_break_of_the_text() {
        assert_eq!(stamp(b"a: 1\r\n"), b"%YAML 1.2\r\n---\r\na: 1\r\n");
        assert_eq!(stamp(b"a: 1\rb: 2\r"), b"%YAML 1.2\r---\ra: 1\rb: 2\r");
        assert_eq!(stamp(b"---\r\na: 1"), b"%YAML 1.2\r\n---\r\na: 1");
        assert_eq!(stamp(b"a: 1"), b"%YAML 1.2\n---\na: 1");
        assert_eq!(stamp(b"%YAML 1.1\r\n--- 1"), b"%YAML 1.2\r\n--- 1");
        assert_eq!(stamp(b"%YAML 1.1\r--- 1"), b"%YAML 1.2\r--- 1");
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
            b"%YAML 1.2\r\n# head\r\n---\r\na: 1\r\n"
        );
    }

    #[test]
    fn does_not_skip_past_a_lone_carriage_return() {
        // A lone `\r` ends the comment line; the `---` after it is the marker.
        assert_eq!(
            stamp(b"# head\r---\ra: 1\r"),
            b"%YAML 1.2\r# head\r---\ra: 1\r"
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
            .with_source(SourceText::new(input.to_owned()), 0..input.len())
            .unwrap()
            .with_rootless_stream(
                stream.empty_documents,
                stream.text_without_documents,
                stream.leading_bom,
            )
            .with_upgraded(upgraded)
    }

    #[test]
    fn leaves_a_stream_without_documents_unstamped() {
        for input in ["", "\u{FEFF}", "# note\n", "\n  \n\n", "\u{FEFF}# note\n"] {
            let upgraded = load_round_trip(input, true);
            let plain = load_round_trip(input, false);

            assert_eq!(
                upgraded.root_bytes().unwrap(),
                input.as_bytes(),
                "{input:?}"
            );
            assert_eq!(
                upgraded.root_bytes_from_tree().unwrap(),
                plain.root_bytes_from_tree().unwrap(),
                "{input:?}"
            );
        }
    }

    #[test]
    fn stamps_a_stream_of_only_empty_documents() {
        let upgraded = load_round_trip("# head\n---\n", true);

        assert_eq!(upgraded.root_bytes().unwrap(), b"%YAML 1.2\n# head\n---\n");
        assert_eq!(
            upgraded.root_bytes_from_tree().unwrap(),
            b"%YAML 1.2\n# head\n---\n"
        );
    }

    fn key(name: &str) -> PathSeg {
        PathSeg::Key(KeyStep {
            key: StepKey::Id(KeyId::text(name)),
            reading: Reading::default(),
            origin: None,
            alias_key: false,
            last_seen: 0,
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
        assert_eq!(
            document_index(1, &[PathSeg::Index(ItemStep::bare(3))]),
            Some((0, 0))
        );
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
        assert_eq!(
            document_index(2, &[PathSeg::Index(ItemStep::bare(1))]),
            None
        );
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
        path.extend([key("b"), PathSeg::Index(ItemStep::bare(1))]);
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

    /// The items of the sequence at the root of `roots`.
    fn items_of(roots: &mut [YamlNode]) -> &mut Vec<YamlNode> {
        match &mut roots[0].kind {
            YamlNodeKind::Sequence(items) => items,
            _ => panic!("expected a sequence"),
        }
    }

    #[test]
    fn an_item_step_follows_its_item_and_goes_stale_once_it_is_deleted() {
        let mut roots = compose("- a\n- b\n- c\n").unwrap();
        let items = items_of(&mut roots);
        let step = ItemStep::of(1, &items[1]);
        assert_eq!(step.position(items), Some(1));

        items.remove(0);
        assert_eq!(step.position(items), Some(0));
        let path = [PathSeg::Index(step)];
        assert_eq!(scalar_at(&roots, &path).as_deref(), Some("b"));

        // `c` now sits at the index the step was taken at; it is not `b`.
        items_of(&mut roots).remove(0);
        assert_eq!(step.position(items_of(&mut roots)), None);
        assert!(resolve_path(&roots, &path).is_none());
    }

    #[test]
    fn a_bare_item_step_lands_on_its_index() {
        let roots = compose("- a\n- b\n").unwrap();
        let path = [PathSeg::Index(ItemStep::bare(1))];
        assert_eq!(scalar_at(&roots, &path).as_deref(), Some("b"));
        assert!(resolve_path(&roots, &[PathSeg::Index(ItemStep::bare(2))]).is_none());
    }

    #[test]
    fn a_stream_path_goes_stale_once_a_document_is_deleted() {
        let mut roots = compose("- a\n- b\n---\n- p\n- q\n").unwrap();
        let mut path = document_prefix(roots.len(), 1);
        path.push(PathSeg::Index(ItemStep::bare(1)));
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

    /// Where `doc["<<"]`-style lookup by the string `text` lands in the
    /// mapping `src`.
    fn last_str_in(src: &str, text: &str) -> Option<usize> {
        let roots = compose(src).unwrap();
        let YamlNodeKind::Mapping(pairs) = &roots[0].kind else {
            panic!("not a mapping");
        };
        let reading = Reading {
            schema: Schema::Yaml12,
            resolve_timestamps: false,
        };
        KnownKey::Text(text).last_in(pairs, reading, &AnchorMap::empty())
    }

    #[test]
    fn a_lookup_by_the_merge_string_prefers_the_literal_key() {
        // A quoted `"<<"` is the string itself, so it wins over the directive.
        assert_eq!(last_str_in("\"<<\": a\n<<: {x: 1}\n", "<<"), Some(0));

        // Without one, `"<<"` reaches the merge directive, and a key the
        // merge brings in is no pair of the mapping's own.
        assert_eq!(last_str_in("<<: {x: 1}\ny: 2\n", "<<"), Some(0));
        assert_eq!(last_str_in("<<: {x: 1}\ny: 2\n", "x"), None);
    }
}
