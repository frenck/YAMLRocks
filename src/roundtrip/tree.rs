//! Immutable, bulk snapshots of parsed nodes for host-side transformations.

use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::{PyString, PyTuple};

use super::anchors::{build_anchor_map, AnchorMap};
use super::ast::{YamlNode, YamlNodeKind};
use super::document::{
    enters_flow, first_key_holds_its_head, head_comment_lines, head_scope_of_first_key,
    head_scope_of_item, join_comment_lines, join_foot_comments, node_style_name,
    own_head_of_first_entry, own_lines_below, passes_lines_above_its_dash, root_shares_its_head,
    shares_its_head, HeadScope,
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
    /// One string for all the nodes that read the same lines.
    comment_before: Option<Py<PyString>>,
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
        walk.text_of(&head_comment_lines(written_comments(root), HeadScope::All)),
        &lines_below_root(root),
        None,
        Place::Root,
        enters_flow(root, false),
    )
}

/// Where a node stands in its parent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// The root of the document.
    Root,
    /// A mapping value.
    Value,
    /// A mapping key.
    Key,
    /// A sequence item, and whether it is the first of a block sequence.
    Item { first_of_block: bool },
}

impl Place {
    fn is_item(self) -> bool {
        matches!(self, Self::Item { .. })
    }

    /// Whether the first entry of `node`, which stands here, reads the lines
    /// above the node as the node itself does.
    fn shares_head(self, node: &YamlNode) -> bool {
        match self {
            Self::Root => root_shares_its_head(node),
            Self::Item { .. } => shares_its_head(node),
            Self::Value | Self::Key => false,
        }
    }
}

/// The lines the first entries below `root`, the root of a document, hold
/// above themselves on the line of the root.
fn lines_below_root(root: &YamlNode) -> Vec<String> {
    if root_shares_its_head(root) {
        own_lines_below(root)
    } else {
        Vec::new()
    }
}

/// The lines the first entries below `item`, a sequence item, hold above
/// themselves on the line of the item. None between brackets (`in_flow`).
fn lines_below_item(item: &YamlNode, in_flow: bool) -> Vec<String> {
    if shares_its_head(item) && !in_flow {
        own_lines_below(item)
    } else {
        Vec::new()
    }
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
    /// The text of comment `lines`, as `comment_before` reports it.
    fn text_of(&self, lines: &[String]) -> Option<Py<PyString>> {
        join_comment_lines(lines).map(|text| PyString::new(self.py, &text).unbind())
    }

    /// The text `above` with `more` lines behind it. Without more it is the
    /// same string, not a copy: a comment above `- - - 1` reads from every
    /// node on that line, and a copy for each would multiply its size by the
    /// depth.
    fn with_lines(
        &self,
        above: Option<&Py<PyString>>,
        more: &[String],
    ) -> PyResult<Option<Py<PyString>>> {
        let (Some(above), false) = (above, more.is_empty()) else {
            return Ok(above
                .map(|text| text.clone_ref(self.py))
                .or_else(|| self.text_of(more)));
        };

        let mut text = above.bind(self.py).to_cow()?.into_owned();
        for line in more {
            text.push('\n');
            text.push_str(line);
        }
        Ok(Some(PyString::new(self.py, &text).unbind()))
    }

    /// The text above the first entry of `collection`, a block collection:
    /// the lines the collection holds above it, then the entry's `own`, as
    /// the cursor reads them. `above_collection` is the text above the
    /// collection itself, which its first entry shares when nothing divides
    /// the two.
    fn above_first_entry(
        &self,
        collection: &YamlNode,
        place: Place,
        above_collection: Option<&Py<PyString>>,
        (entry, entry_scope): (&YamlNode, HeadScope),
    ) -> PyResult<Option<Py<PyString>>> {
        let own = head_comment_lines(written_comments(entry), entry_scope);
        let shared = place
            == Place::Item {
                first_of_block: true,
            }
            && shares_its_head(collection);
        if shared {
            return self.with_lines(above_collection, &own);
        }

        let mut lines = head_comment_lines(
            collection.comments(),
            head_scope_of_first_key(collection, place.is_item()),
        );
        lines.extend(own);
        Ok(self.text_of(&lines))
    }

    /// Snapshot `node`, whose `comment_before` the caller has already
    /// resolved from its position: the text `above` it, and the lines its
    /// first entries hold `below` it on the same line (see
    /// [`own_lines_below`]). `whole` is the text of both when the caller has
    /// it: the node around a first item that adds no lines of its own reads
    /// the same ones, and shares the string. `place` decides where the first
    /// entry of the node finds its comments, and whether the node is a
    /// mapping key, the one place an alias can stand for a merge key.
    /// `in_flow` is whether the node is written between brackets, where the
    /// first entry of a collection holds the lines above it itself.
    fn node(
        &self,
        node: &YamlNode,
        above: Option<Py<PyString>>,
        below: &[String],
        whole: Option<Py<PyString>>,
        place: Place,
        in_flow: bool,
    ) -> PyResult<Py<YAMLRocksTreeNode>> {
        crate::stack::guard(|| {
            let py = self.py;
            let comment_before = match whole {
                Some(whole) => Some(whole),
                None => self.with_lines(above.as_ref(), below)?,
            };
            let (kind, value) = match &node.kind {
                YamlNodeKind::Sequence(items) => {
                    let children = items
                        .iter()
                        .enumerate()
                        .map(|(index, item)| {
                            // Above the first item of a block sequence the
                            // comments are stored on the sequence itself.
                            let item_in_flow = enters_flow(item, in_flow);
                            let first = (!in_flow)
                                .then(|| own_head_of_first_entry(node, index))
                                .flatten();
                            let Some(own) = first else {
                                let above_item = self.text_of(&head_comment_lines(
                                    written_comments(item),
                                    head_scope_of_item(item),
                                ));
                                let below_item = lines_below_item(item, item_in_flow);
                                let place = Place::Item {
                                    first_of_block: false,
                                };
                                return self.node(
                                    item,
                                    above_item,
                                    &below_item,
                                    None,
                                    place,
                                    item_in_flow,
                                );
                            };

                            let above_item =
                                self.above_first_entry(node, place, above.as_ref(), own)?;
                            let place_of_item = Place::Item {
                                first_of_block: true,
                            };
                            // What stands below this node on its line starts
                            // with the item's own lines, and goes on below it.
                            if place.shares_head(node) && passes_lines_above_its_dash(item) {
                                let own_lines = head_comment_lines(
                                    written_comments(item),
                                    HeadScope::AboveDash,
                                );
                                let below_item = below.get(own_lines.len()..).unwrap_or_default();
                                // Nothing of its own: the item reads what
                                // this node reads.
                                let whole = match &comment_before {
                                    Some(whole) if own_lines.is_empty() && place.is_item() => {
                                        Some(whole.clone_ref(py))
                                    }
                                    _ => None,
                                };
                                self.node(
                                    item,
                                    above_item,
                                    below_item,
                                    whole,
                                    place_of_item,
                                    item_in_flow,
                                )
                            } else {
                                let below_item = lines_below_item(item, item_in_flow);
                                self.node(
                                    item,
                                    above_item,
                                    &below_item,
                                    None,
                                    place_of_item,
                                    item_in_flow,
                                )
                            }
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
                            let first = (!in_flow)
                                .then(|| own_head_of_first_entry(node, index))
                                .flatten();
                            let above_entry = match first {
                                Some(own) => {
                                    self.above_first_entry(node, place, above.as_ref(), own)?
                                }
                                None if index == 0 && !first_key_holds_its_head(node, in_flow) => {
                                    self.text_of(&head_comment_lines(
                                        node.comments(),
                                        head_scope_of_first_key(node, place.is_item()),
                                    ))
                                }
                                None => self
                                    .text_of(&head_comment_lines(key.comments(), HeadScope::All)),
                            };
                            let above_key =
                                self.text_of(&head_comment_lines(key.comments(), HeadScope::All));
                            Ok((
                                self.node(
                                    key,
                                    above_key,
                                    &[],
                                    None,
                                    Place::Key,
                                    enters_flow(key, in_flow),
                                )?,
                                self.node(
                                    value,
                                    above_entry,
                                    &[],
                                    None,
                                    Place::Value,
                                    enters_flow(value, in_flow),
                                )?,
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
                    is_merge_key: if place == Place::Key {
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
