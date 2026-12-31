//! Immutable, bulk snapshots of parsed nodes for host-side transformations.

use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::{PyString, PyTuple};

use super::anchors::{build_anchor_map, AnchorMap};
use super::ast::{YamlNode, YamlNodeKind};
use super::document::{
    head_comment_text, head_scope_of_first_key, head_scope_of_item, join_foot_comments,
    node_style_name, HeadScope,
};
use super::emit::written_comments;
use super::read::node_to_python_with;
use super::source_text::SourceText;
use super::value::{is_ast_merge_key, is_written_merge_key};
use crate::resolver::Schema;

/// An owned node snapshot. Collections contain child snapshots rather than
/// live cursors, so walking a wide mapping never repeats root/path searches.
/// Scalar values are resolved by the same schema as `to_dict()`. Aliases and
/// merge keys remain explicit, allowing the host to choose whether to expand.
#[pyclass(name = "YAMLRocksTreeNode", module = "yamlrocks", frozen)]
pub struct YAMLRocksTreeNode {
    #[pyo3(get)]
    kind: &'static str,
    #[pyo3(get)]
    value: Py<PyAny>,
    #[pyo3(get)]
    style: &'static str,
    #[pyo3(get)]
    tag: Option<String>,
    #[pyo3(get)]
    anchor: Option<String>,
    #[pyo3(get)]
    comment: Option<String>,
    #[pyo3(get)]
    comment_before: Option<String>,
    #[pyo3(get)]
    comment_after: Option<String>,
    #[pyo3(get)]
    is_merge_key: bool,
    /// The file the node came from, shared by all its nodes.
    source_file: Option<Arc<SnapshotFile>>,
    /// The 1-based source line.
    #[pyo3(get)]
    line: u32,
    /// The 1-based source column.
    #[pyo3(get)]
    column: u32,
    /// The 1-based source line of the end, see [`YamlNode::end_line`].
    end_line: u32,
    /// The 1-based source column just past the end.
    end_column: u32,
    /// The 0-based byte offset of the first source character.
    #[pyo3(get)]
    offset: usize,
    /// The 0-based byte offset just past the last source character.
    #[pyo3(get)]
    end_offset: usize,
}

/// What the nodes of one file share.
pub struct SnapshotFile {
    /// The name, as the cursor's `file` has it. `None` for what is no file.
    pub name: Option<Py<PyString>>,
    /// The text the nodes count their offsets from. Kept to turn an offset into
    /// one in characters, only when that is asked for.
    pub text: Option<Arc<SourceText>>,
}

impl YAMLRocksTreeNode {
    /// The character offset of the byte at `offset` in the node's file.
    fn in_characters(&self, offset: usize) -> PyResult<usize> {
        let file = self.source_file.as_ref();
        match file.and_then(|file| file.text.as_ref()) {
            Some(text) => Ok(text.char_offset(offset)?),
            None => Ok(0),
        }
    }
}

#[pymethods]
impl YAMLRocksTreeNode {
    /// The name of the file the node came from, as the cursor's `file` has it.
    #[getter]
    fn file(&self, py: Python<'_>) -> Option<Py<PyString>> {
        let name = self.source_file.as_ref()?.name.as_ref()?;
        Some(name.clone_ref(py))
    }

    /// The 0-based character offset of the first source character.
    #[getter]
    fn char_offset(&self) -> PyResult<usize> {
        self.in_characters(self.offset)
    }

    /// The 0-based character offset just past the last source character.
    #[getter]
    fn end_char_offset(&self) -> PyResult<usize> {
        self.in_characters(self.end_offset)
    }

    /// The 1-based `(start_line, start_col, end_line, end_col)` source range,
    /// as [`YAMLRocksNode`] gives it.
    ///
    /// [`YAMLRocksNode`]: super::document::YAMLRocksNode
    fn range(&self) -> (u32, u32, u32, u32) {
        (self.line, self.column, self.end_line, self.end_column)
    }
}

/// Copy a parsed tree to Python in one visit per node. Container values are
/// tuples of child nodes (sequence) or `(key_node, value_node)` pairs (mapping).
///
/// Every node reports the same metadata a [`YAMLRocksNode`] cursor at that
/// position does. The cursor finds `comment_before` from context (the first
/// key's comments live on its mapping, a sequence item's are split at its dash),
/// so this walk passes that context down instead of re-resolving a path per
/// node, which keeps the export linear. `files` holds each file by `file_id`.
///
/// [`YAMLRocksNode`]: super::document::YAMLRocksNode
pub fn snapshot(
    py: Python<'_>,
    root: &YamlNode,
    schema: Schema,
    resolve_timestamps: bool,
    files: Vec<Arc<SnapshotFile>>,
) -> PyResult<Py<YAMLRocksTreeNode>> {
    let walk = Walk {
        py,
        schema,
        resolve_timestamps,
        anchors: build_anchor_map(std::slice::from_ref(root)),
        files,
    };
    walk.node(
        root,
        head_comment_text(written_comments(root), HeadScope::All),
        false,
        false,
    )
}

/// The fixed inputs of one snapshot walk.
struct Walk<'py, 'doc> {
    py: Python<'py>,
    schema: Schema,
    resolve_timestamps: bool,
    /// The document's anchors, so an alias key to `<<` reports as the merge
    /// key `to_dict()` merges it as. Indexed only if such a key turns up.
    anchors: AnchorMap<'doc>,
    /// Each file by `file_id`.
    files: Vec<Arc<SnapshotFile>>,
}

impl Walk<'_, '_> {
    /// Snapshot `node`, whose `comment_before` the caller has already resolved
    /// from its position. `is_sequence_item` decides where the first key of a
    /// mapping item finds its comments, and `is_key` whether the node is a
    /// mapping key, the one place an alias can stand for a merge key.
    fn node(
        &self,
        node: &YamlNode,
        comment_before: Option<String>,
        is_sequence_item: bool,
        is_key: bool,
    ) -> PyResult<Py<YAMLRocksTreeNode>> {
        crate::stack::guard(|| {
            let py = self.py;
            let (kind, value) = match &node.kind {
                YamlNodeKind::Sequence(items) => {
                    let children = items
                        .iter()
                        .map(|item| {
                            let before =
                                head_comment_text(written_comments(item), head_scope_of_item(item));
                            self.node(item, before, true, false)
                        })
                        .collect::<PyResult<Vec<_>>>()?;
                    ("sequence", PyTuple::new(py, children)?.into_any().unbind())
                }
                YamlNodeKind::Mapping(pairs) => {
                    let children = pairs
                        .iter()
                        .enumerate()
                        .map(|(index, (key, value))| {
                            // Nothing sits above a mapping's first key: its
                            // comments are stored on the mapping itself.
                            let entry_before = if index == 0 {
                                head_comment_text(
                                    node.comments(),
                                    head_scope_of_first_key(node, is_sequence_item),
                                )
                            } else {
                                head_comment_text(key.comments(), HeadScope::All)
                            };
                            let key_before = head_comment_text(key.comments(), HeadScope::All);
                            Ok((
                                self.node(key, key_before, false, true)?,
                                self.node(value, entry_before, false, false)?,
                            ))
                        })
                        .collect::<PyResult<Vec<_>>>()?;
                    ("mapping", PyTuple::new(py, children)?.into_any().unbind())
                }
                YamlNodeKind::Alias(name) => ("alias", name.into_pyobject(py)?.into_any().unbind()),
                YamlNodeKind::Scalar(..) | YamlNodeKind::Null => (
                    "scalar",
                    node_to_python_with(
                        py,
                        node,
                        self.schema,
                        self.resolve_timestamps,
                        &AnchorMap::empty(),
                    )?,
                ),
            };
            Py::new(
                py,
                YAMLRocksTreeNode {
                    kind,
                    value,
                    style: node_style_name(node),
                    tag: node.written_tag().map(str::to_owned),
                    anchor: node.anchor().map(str::to_owned),
                    comment: written_comments(node).inline.map(str::to_owned),
                    comment_before,
                    comment_after: join_foot_comments(written_comments(node).foot),
                    is_merge_key: if is_key {
                        is_ast_merge_key(node, &self.anchors)
                    } else {
                        is_written_merge_key(node)
                    },
                    source_file: self.files.get(node.span.file_id as usize).cloned(),
                    line: node.span.line + 1,
                    column: node.span.column + 1,
                    end_line: node.end_line + 1,
                    end_column: node.end_column + 1,
                    offset: node.span.offset,
                    end_offset: node.end_offset,
                },
            )
        })
    }
}
