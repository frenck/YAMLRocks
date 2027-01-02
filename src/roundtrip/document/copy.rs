//! Assigning a parsed node: the copy that goes in its new place.
//!
//! `doc["new"] = doc["script"]` writes an independent copy of the node, with
//! its comments, tags, quotes and number text. What does not mean the same in
//! the new place is written so that it does, or refused:
//!
//! - An alias stays `*name` where that name stands for the same definition
//!   there. Everywhere else its value is written out. An anchor inside the
//!   copied part is dropped, and the aliases to it are written out too.
//! - An include, a `!secret` and an `!env_var` stay the directive they are, or
//!   the assignment is refused. None is ever written out, so a secret does not
//!   land in a file as plain text.
//! - A scalar the new place would read as another value is written the way an
//!   assigned value is.
//!
//! The copy is laid out as any value an edit adds: indented for its place,
//! and in flow style inside a flow collection.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pyo3::prelude::*;

use super::{
    change_place_comments, child_ref, read_document, read_unchanged, settle_header_comment,
    split_document, stale_node, stale_view, step_position, Contents, PathSeg, YAMLRocksDocument,
    YAMLRocksDocumentView, YAMLRocksNode,
};
use crate::display::{shown, shown_path};
use crate::include::{
    finds_same_secret, IncludeError, IncludeErrorKind, ResolveTags, ROOT_FILE_ID,
};
use crate::limits::{MAX_ALIAS_NODES, MAX_INCLUDE_DEPTH};
use crate::resolver::Schema;
use crate::roundtrip::anchors::{
    collect_edited_nodes, definitions_before, entry_file, AnchorMap, DefinitionPlace,
};
use crate::roundtrip::ast::{
    same_foot_lines, same_head_lines, BlankRun, Comments, DocumentLayout, FootPlace, HeadComment,
    IncludeSource, Included, IncludedDirectory, IncludedStream, NodeStyle, NodeTag, SecretOrigin,
    SecretsText, SourcePlace, YamlNode, YamlNodeKind,
};
use crate::roundtrip::emit::{collect_secret_uses, written_comments};
use crate::roundtrip::key::is_collection;
use crate::roundtrip::read_files::{address, LoadCost, ReadFiles};
use crate::roundtrip::restyle::{self, StyleContext};
use crate::roundtrip::source_text::SourceText;
use crate::roundtrip::value::{
    alias_bomb_error, assigned_null, assigned_scalar, Place, ScalarTarget, ValueTarget,
};
use crate::scanner::Span;

/// The slot of a document an assigned value goes in.
#[derive(Clone, Copy)]
pub(crate) enum Slot {
    /// In place of the node at the path itself.
    Itself,
    /// In place of the value or item at this position of the collection there.
    Entry(usize),
    /// As a new entry of that collection, in front of the one at this
    /// position. Any position past the last one is the end.
    New(usize),
}

/// Where a value that holds parsed nodes goes, and what the copies of them
/// made so far leave for the write to do.
///
/// It is made before the value is converted, for the document as it was at
/// `revision`. The write checks that nothing changed since.
pub(crate) struct Landing {
    root: Py<YAMLRocksDocument>,
    path: Vec<PathSeg>,
    slot: Slot,
    revision: u64,
    site: OnceCell<Site>,
    /// The definition each anchor name stands for in front of the slot, by its
    /// address. Only looked up once a copied part has an alias.
    names: OnceCell<HashMap<String, usize>>,
    /// The nodes the copies of this one assignment may still hold.
    nodes_left: Cell<usize>,
    /// What a load of the document will take, the copies included. Only counted to copy an include.
    load_cost: Cell<Option<LoadCost>>,
    /// The copies made, by their serial, each with the comments that stood
    /// above the key or the dash of its original.
    copied: RefCell<HashMap<u64, Vec<HeadComment>>>,
    /// The files the copied includes read, which the document registers once
    /// the value is written.
    new_files: RefCell<Vec<(PathBuf, Option<Arc<SourceText>>)>>,
    /// Each `secrets.yaml` the document holds secrets of, the copied ones
    /// included. Only looked up to copy a secret of another document.
    secrets: RefCell<Option<SecretsFiles>>,
    /// Whether the assigned value is the very node it would replace.
    own_place: Cell<bool>,
    /// Whether the assigned value as a whole is a copy of a parsed node.
    is_whole_copy: Cell<bool>,
    /// Whether the value that is replaced is copied into what replaces it.
    wraps_replaced: Cell<bool>,
    /// Whether the value of the pair that is replaced, a pair without braces
    /// in a flow sequence, is copied into what replaces it.
    wraps_pair_value: Cell<bool>,
    /// Whether the copy is written as a directive.
    is_directive: Cell<bool>,
}

/// Each `secrets.yaml` of a document, by its path.
type SecretsFiles = Vec<(PathBuf, Arc<SecretsText>)>;

/// What the document holds at the slot of a [`Landing`].
struct Site {
    /// The file the value is written in.
    file_id: u32,
    /// The position of the entry to go into at each level, down to the node
    /// that is replaced or the collection a new entry goes in.
    trail: Vec<usize>,
    /// The address of the node that is replaced.
    replaced: Option<usize>,
    /// The address of its value, when it is a pair without braces in a flow
    /// sequence (`[a: 1]`).
    replaced_pair_value: Option<usize>,
    /// Whether that node has an anchor, which stays on its place.
    has_anchor: bool,
    /// The files written around the slot. An include of one of them there
    /// would include itself.
    around: Vec<PathBuf>,
    /// The number of includes that lead to the slot.
    include_depth: usize,
    /// Whether the slot is in the content of a `!secret`, so in a
    /// `secrets.yaml`.
    in_secret: bool,
}

impl Landing {
    pub(super) fn new(
        root: &Bound<'_, YAMLRocksDocument>,
        path: &[PathSeg],
        slot: Slot,
        revision: u64,
    ) -> Self {
        Self {
            root: root.clone().unbind(),
            path: path.to_vec(),
            slot,
            revision,
            site: OnceCell::new(),
            names: OnceCell::new(),
            nodes_left: Cell::new(MAX_ALIAS_NODES),
            load_cost: Cell::new(None),
            copied: RefCell::default(),
            new_files: RefCell::default(),
            secrets: RefCell::default(),
            own_place: Cell::new(false),
            is_whole_copy: Cell::new(false),
            wraps_replaced: Cell::new(false),
            wraps_pair_value: Cell::new(false),
            is_directive: Cell::new(false),
        }
    }

    /// Whether the assigned value is the very node it would replace, so the
    /// assignment changes nothing.
    pub(super) fn is_own_place(&self) -> bool {
        self.own_place.get()
    }

    /// Whether `node` is a copy of a parsed node, as it was made. It brings
    /// its own tag, style and spelling, so nothing of what it replaces is
    /// kept on it.
    pub(super) fn is_copy(&self, node: &YamlNode) -> bool {
        self.copied.borrow().contains_key(&node.serial())
    }

    /// Whether the assigned value as a whole is a copy of a parsed node.
    pub(super) fn is_whole_copy(&self) -> bool {
        self.is_whole_copy.get()
    }

    /// Whether the value that is replaced is copied into what replaces it, so
    /// the comments inside it are there already.
    pub(super) fn wraps_replaced(&self) -> bool {
        self.wraps_replaced.get()
    }

    /// Whether the value of the pair that is replaced is copied into what
    /// replaces it, so the comment behind that pair is there already.
    pub(super) fn wraps_pair_value(&self) -> bool {
        self.wraps_pair_value.get()
    }

    /// Whether `node` or anything in it is a copy of a parsed node.
    pub(super) fn holds_copy(&self, node: &YamlNode) -> bool {
        // Grow the native stack on demand. See [`crate::stack`].
        self.is_copy(node)
            || crate::stack::guard(|| match &node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    pairs.iter().any(|(_, value)| self.holds_copy(value))
                }
                YamlNodeKind::Sequence(items) => items.iter().any(|item| self.holds_copy(item)),
                _ => false,
            })
    }

    /// Put the comments that stood above the original of `value` above `key`,
    /// the new key it goes under. Nothing changes for a value that is no copy.
    pub(crate) fn settle_pair(&self, key: &mut YamlNode, value: &YamlNode) {
        let outer = self.copied.borrow().get(&value.serial()).cloned();
        if let Some(outer) = outer.filter(|outer| !outer.is_empty()) {
            key.head_comments_mut().extend(outer);
        }
    }

    /// Put the comments that stood above the original of `item` above the dash
    /// of the new item it becomes, and the ones inside it below that dash.
    pub(crate) fn settle_item(&self, item: &mut YamlNode) {
        let Some(outer) = self.copied.borrow().get(&item.serial()).cloned() else {
            return;
        };
        self.settle_inside_item(item);
        if !outer.is_empty() {
            change_place_comments(item, |comments| comments.head.splice(0..0, outer).count());
        }
    }

    /// Put the comments inside the copy `item` below the dash of the item it
    /// replaces.
    pub(super) fn settle_inside_item(&self, item: &mut YamlNode) {
        if !self.is_copy(item) || written_comments(item).head.is_empty() {
            return;
        }
        change_place_comments(item, |comments| {
            for comment in &mut comments.head {
                comment.below_introducer = true;
            }
        });
    }

    /// Record in `doc` what the copies bring along, once they are written.
    pub(super) fn finish(&self, doc: &mut YAMLRocksDocument) {
        for (path, source) in self.new_files.take() {
            doc.file_map.push(path);
            doc.file_sources.push(source);
        }

        let in_root = self
            .site
            .get()
            .is_some_and(|site| site.file_id == ROOT_FILE_ID);
        doc.directive_edited |= in_root && self.is_directive.get();
    }

    /// Refuse the value when a load of the document would read or list more
    /// than it may, with what `kept` took over from the value it replaces.
    /// [`stays_loadable`](Copier::stays_loadable) left that whole value out.
    pub(super) fn refuse_too_many_files(&self, py: Python<'_>, kept: LoadCost) -> PyResult<()> {
        let Some(mut cost) = self.load_cost.get() else {
            // No include was copied, so there are no more than there were.
            return Ok(());
        };
        cost += kept;
        if cost.is_allowed() {
            return Ok(());
        }
        Err(copy_error(
            py,
            format!("cannot copy an include here: {TOO_MANY_FILES}"),
        ))
    }

    /// What `doc`, the document the value goes in, holds at the slot.
    fn site(&self, doc: &YAMLRocksDocument) -> PyResult<&Site> {
        if let Some(site) = self.site.get() {
            return Ok(site);
        }
        let site = self.find_site(doc).ok_or_else(stale_view)?;
        Ok(self.site.get_or_init(|| site))
    }

    fn find_site(&self, doc: &YAMLRocksDocument) -> Option<Site> {
        let split = split_document(&doc.nodes, &self.path)?;
        let mut node = split.document.first()?;
        let mut file_id = ROOT_FILE_ID;
        let mut trail = Vec::with_capacity(split.inner.len() + 1);
        let mut file_ids = vec![ROOT_FILE_ID];
        let mut in_secret = false;
        let mut enter = |node: &YamlNode, position: Option<usize>, file_ids: &mut Vec<u32>| {
            let in_file = |directory: &IncludedDirectory| directory.file_position(node, position?);
            in_secret |= node.source().is_some_and(|source| {
                secret_holding(source, ROOT_FILE_ID, &in_file, file_ids).is_some()
            });
        };

        for step in split.inner {
            let position = step_position(node, step)?;
            enter(node, Some(position), &mut file_ids);
            file_id = entry_file(node, position);
            file_ids.push(file_id);
            trail.push(position);
            node = child_ref(node, step)?;
        }

        let replaced = match self.slot {
            Slot::Itself => Some(node),
            Slot::New(_) => {
                enter(node, None, &mut file_ids);
                file_id = node.content_file_id();
                None
            }
            Slot::Entry(position) => {
                enter(node, Some(position), &mut file_ids);
                file_id = entry_file(node, position);
                trail.push(position);
                Some(match &node.kind {
                    YamlNodeKind::Mapping(pairs) => &pairs.get(position)?.1,
                    YamlNodeKind::Sequence(items) => items.get(position)?,
                    _ => return None,
                })
            }
        };
        file_ids.push(file_id);
        file_ids.sort_unstable();
        file_ids.dedup();

        let in_memory = |file_id: u32| file_id == ROOT_FILE_ID && !doc.root_is_a_file;
        // Every file but the root's was entered through an include.
        let include_depth = file_ids.len() - 1;
        let around = file_ids
            .into_iter()
            .filter(|&file_id| !in_memory(file_id))
            .filter_map(|file_id| doc.file_map.get(file_id as usize).cloned())
            .collect();
        Some(Site {
            file_id,
            trail,
            replaced: replaced.map(address),
            replaced_pair_value: replaced
                .and_then(super::value_of_pair_without_braces)
                .map(address),
            has_anchor: replaced.is_some_and(|node| node.anchor().is_some()),
            around,
            include_depth,
            in_secret,
        })
    }

    /// Whether the name `name` stands for `definition` in front of the slot in
    /// `doc`, so an alias written there refers to it.
    fn names(&self, doc: &YAMLRocksDocument, name: &str, definition: &YamlNode) -> PyResult<bool> {
        let site = self.site(doc)?;
        let names = self.names.get_or_init(|| {
            let Some(split) = split_document(&doc.nodes, &self.path) else {
                return HashMap::new();
            };
            let before = match self.slot {
                Slot::New(position) => Some(position),
                Slot::Itself | Slot::Entry(_) => None,
            };
            definitions_before(&split.document[0], &site.trail, before)
                .into_iter()
                .map(|(name, node)| (name.to_owned(), address(node)))
                .collect()
        });
        Ok(names.get(name) == Some(&address(definition)))
    }

    /// Pay for one node of a copy. `None` when the assignment holds too many.
    fn spend(&self) -> Option<()> {
        self.nodes_left.set(self.nodes_left.get().checked_sub(1)?);
        Some(())
    }
}

/// How a node hangs in what holds it, which says where its comments are.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Root,
    Key,
    Value,
    Item,
}

/// The parsed node an assignment copies.
struct Original<'d> {
    doc: &'d YAMLRocksDocument,
    /// The position of the document it is in.
    document: usize,
    node: &'d YamlNode,
    /// The collections it is in, outermost first, each with the position of
    /// the entry that leads to it.
    holders: Vec<(&'d YamlNode, usize)>,
    role: Role,
    anchors: AnchorMap<'d>,
    /// The schema its document reads under.
    schema: Schema,
}

impl<'d> Original<'d> {
    /// The node `obj`, a view, a cursor or a document, stands for in `doc`,
    /// its document.
    fn of(
        py: Python<'_>,
        obj: &Bound<'_, PyAny>,
        doc: &'d YAMLRocksDocument,
    ) -> PyResult<Original<'d>> {
        if let Ok(view) = obj.cast::<YAMLRocksDocumentView>() {
            // A view's path can pass an alias or a merge key, into a node that
            // is written elsewhere.
            let path = &view.get().path;
            let contents = Contents::walk(py, doc, path, stale_view)?;
            if contents.shared.is_none() {
                return Self::at(doc, path).ok_or_else(stale_view);
            }
            let root = &doc.nodes[contents.document];
            // Copying many of them does not search the document for each.
            let hangs_at = doc
                .nodes
                .parents(contents.document)
                .and_then(|parents| parents.positions_to(contents.node));
            let (holders, role) = match hangs_at {
                Some(positions) => holders_at(root, &positions),
                None => {
                    let mut holders = Vec::new();
                    find(root, contents.node, &mut holders).map(|role| (holders, role))
                }
            }
            .ok_or_else(stale_view)?;
            return Ok(Self {
                doc,
                document: contents.document,
                node: contents.node,
                holders,
                role,
                schema: contents.reading.schema,
                anchors: contents.anchors,
            });
        }
        if let Ok(cursor) = obj.cast::<YAMLRocksNode>() {
            return Self::at(doc, &cursor.get().path).ok_or_else(stale_node);
        }

        // An object that holds several documents is no one node.
        let documents = doc.nodes.len();
        Self::at(doc, &[]).ok_or_else(|| {
            pyo3::exceptions::PyTypeError::new_err(format!(
                "cannot assign a YAMLRocksDocument that holds {documents} documents; \
                 assign one of them"
            ))
        })
    }

    /// The node written at `path` of `doc`.
    fn at(doc: &'d YAMLRocksDocument, path: &[PathSeg]) -> Option<Self> {
        let split = split_document(&doc.nodes, path)?;
        let mut node = split.document.first()?;
        let mut holders = Vec::with_capacity(split.inner.len());
        for step in split.inner {
            holders.push((node, step_position(node, step)?));
            node = child_ref(node, step)?;
        }

        let role = match split.inner.last() {
            None => Role::Root,
            Some(PathSeg::Index(_)) => Role::Item,
            Some(PathSeg::KeyNode(_)) => Role::Key,
            Some(_) => Role::Value,
        };
        Some(Self {
            doc,
            document: split.index,
            node,
            holders,
            role,
            anchors: split.anchors(),
            schema: doc.schema_at(path),
        })
    }

    /// The file the node is written in, or the directive it is the value of.
    fn file_id(&self) -> u32 {
        self.holders
            .last()
            .map_or(ROOT_FILE_ID, |(holder, position)| {
                entry_file(holder, *position)
            })
    }

    /// The comments above the node's key or dash, which stay behind when it is
    /// copied over an existing key. `with_holder` is whether those of the
    /// collection it is the first entry of are among them.
    fn outer_head(&self, with_holder: bool) -> Vec<HeadComment> {
        let mut outer = match with_holder {
            true => self.head_of_holder().to_vec(),
            false => Vec::new(),
        };
        match (self.role, self.holders.last()) {
            (Role::Item, _) => {
                let own = written_comments(self.node).head;
                outer.extend(own.iter().filter(|line| !is_inside_item(line)).cloned());
            }
            (Role::Value | Role::Key, Some((holder, position))) => {
                // An explicit key (`? a`) can have comments of its own, also
                // as the first one.
                if let YamlNodeKind::Mapping(pairs) = &holder.kind {
                    outer.extend_from_slice(pairs[*position].0.comments().head);
                }
            }
            _ => {}
        }
        for comment in &mut outer {
            comment.below_introducer = false;
            // Further in than the new entry, a line can be read as part of the
            // block scalar or the collection above it.
            comment.column_offset = 0;
        }
        outer
    }

    /// Whether the collection the node is an entry of is written between
    /// brackets (see [`super::enters_flow`]).
    fn holder_is_in_flow(&self) -> bool {
        self.holders.iter().fold(false, |in_flow, (holder, _)| {
            super::enters_flow(holder, in_flow)
        })
    }

    /// The comments above the node that are those of the collection it is the
    /// first entry of.
    ///
    /// They can be about all of it, like the header of a file. A blank line
    /// sets those apart: only the lines right above the entry are its own.
    fn head_of_holder(&self) -> &'d [HeadComment] {
        let Some((holder, 0)) = self.holders.last() else {
            return &[];
        };
        // The lines above a collection in brackets are above its `[` or `{`,
        // not above its first entry. A pair without braces (`[a: 1]`) has no
        // `{`: the lines above it are right above its key.
        let has_brackets = super::value_of_pair_without_braces(holder).is_none();
        if has_brackets && self.holder_is_in_flow() {
            return &[];
        }
        let first = match &holder.kind {
            YamlNodeKind::Mapping(pairs) => pairs.first().map(|(key, _)| key),
            YamlNodeKind::Sequence(items) => items.first(),
            _ => None,
        };
        // Without a blank line below the last one, the entry can still have
        // one above it.
        if first.is_none_or(|first| first.blank_before > 0) {
            return &[];
        }

        let head = written_comments(holder).head;
        let is_item = self
            .holders
            .iter()
            .rev()
            .nth(1)
            .is_some_and(|(around, _)| matches!(around.kind, YamlNodeKind::Sequence(_)));
        let below_dash = is_item && holder.inline_before_value;
        let start = head
            .iter()
            .rposition(|comment| {
                comment.blank_after > 0 || (below_dash && !comment.below_introducer)
            })
            .map_or(0, |last| last + 1);
        &head[start..]
    }

    /// The `!secret` the node is a part of, with the file that holds its
    /// value and the one it is written in, when the node is inside the value
    /// of one.
    fn secret_around(&self) -> Option<(&'d str, u32, u32)> {
        self.holders
            .iter()
            .enumerate()
            .find_map(|(depth, (holder, position))| {
                let written_in = match depth.checked_sub(1).map(|above| &self.holders[above]) {
                    Some((above, position)) => entry_file(above, *position),
                    None => ROOT_FILE_ID,
                };
                let in_file =
                    |directory: &IncludedDirectory| directory.file_position(holder, *position);
                secret_holding(holder.source()?, written_in, &in_file, &mut Vec::new())
            })
    }
}

/// The `!secret` that holds an entry of the content `source` read, with the
/// file of its value and the file it is written in. `position` gives where the
/// entry is among those of a directory include's files: such a file can be a
/// secret, of which no node is left. The files that lead to the entry are
/// added to `file_ids`.
fn secret_holding<'a>(
    source: &'a IncludeSource,
    written_in: u32,
    position: &dyn Fn(&IncludedDirectory) -> Option<usize>,
    file_ids: &mut Vec<u32>,
) -> Option<(&'a str, u32, u32)> {
    let mut written_in = written_in;
    let mut directive = source;
    file_ids.extend(directive.target_file());
    while let Some(inner) = directive.root_directive() {
        written_in = directive.target_file().unwrap_or(written_in);
        directive = inner;
        file_ids.extend(directive.target_file());
    }
    if let Some(origin) = directive.secret() {
        return Some((&directive.target, origin.file.file_id, written_in));
    }

    let directory = directive.directory()?;
    let mut position = position(directory)?;
    for member in &directory.members {
        for document in &member.documents {
            let entries = document.layout.entry_count();
            if position >= entries {
                position -= entries;
                continue;
            }
            file_ids.push(member.file_id);
            let DocumentLayout::Merged { shell, .. } = &document.layout else {
                return None;
            };
            let source = shell.source()?;
            return crate::stack::guard(|| {
                secret_holding(source, member.file_id, &|_| Some(position), file_ids)
            });
        }
    }
    None
}

/// Whether a comment line of a sequence item stands below its dash, or behind
/// the header of its block scalar: with the item, not above it.
fn is_inside_item(comment: &HeadComment) -> bool {
    comment.below_introducer || comment.behind_header
}

/// The collections on the way from `root` down through the value or item at each
/// of `positions`, each with that position, and what the node there is.
fn holders_at<'d>(
    root: &'d YamlNode,
    positions: &[usize],
) -> Option<(Vec<(&'d YamlNode, usize)>, Role)> {
    let mut holders = Vec::with_capacity(positions.len());
    let (mut node, mut role) = (root, Role::Root);
    for &position in positions {
        holders.push((node, position));
        (node, role) = match &node.kind {
            YamlNodeKind::Mapping(pairs) => (&pairs.get(position)?.1, Role::Value),
            YamlNodeKind::Sequence(items) => (items.get(position)?, Role::Item),
            _ => return None,
        };
    }
    Some((holders, role))
}

/// Find `wanted` in `node`, by its address. Its holders are left in `holders`,
/// outermost first, each with the position of the entry that leads to it.
fn find<'d>(
    node: &'d YamlNode,
    wanted: &YamlNode,
    holders: &mut Vec<(&'d YamlNode, usize)>,
) -> Option<Role> {
    let mut search = |position: usize, child: &'d YamlNode, role: Role| {
        holders.push((node, position));
        if std::ptr::eq(child, wanted) {
            return Some(role);
        }
        // Grow the native stack on demand. See [`crate::stack`].
        let found = crate::stack::guard(|| find(child, wanted, holders));
        if found.is_none() {
            holders.pop();
        }
        found
    };

    match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            pairs
                .iter()
                .enumerate()
                .find_map(|(position, (key, value))| {
                    search(position, key, Role::Key)
                        .or_else(|| search(position, value, Role::Value))
                })
        }
        YamlNodeKind::Sequence(items) => items
            .iter()
            .enumerate()
            .find_map(|(position, item)| search(position, item, Role::Item)),
        _ => std::ptr::eq(node, wanted).then_some(Role::Root),
    }
    .or_else(|| (holders.is_empty() && std::ptr::eq(node, wanted)).then_some(Role::Root))
}

/// A copy of the parsed node `obj`, a view, a cursor or a whole document, for
/// `place` in the value that goes where `landing` says. `target` is how that
/// value is written.
///
/// The comments around the original, above its key and behind it, come along:
/// the one behind it is on the copy, and `landing` keeps the ones above for
/// the key or the dash it gets.
#[inline(never)]
pub(crate) fn copied_node(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    target: &ValueTarget,
    landing: &Landing,
    place: Place,
) -> PyResult<YamlNode> {
    let from = if let Ok(view) = obj.cast::<YAMLRocksDocumentView>() {
        view.get().root.bind(py).clone()
    } else if let Ok(cursor) = obj.cast::<YAMLRocksNode>() {
        cursor.get().root.bind(py).clone()
    } else {
        obj.cast::<YAMLRocksDocument>()?.clone()
    };
    let from = read_document(&from)?;
    let to = read_unchanged(landing.root.bind(py), landing.revision)?;
    let original = Original::of(py, obj, &from)?;
    let site = landing.site(&to)?;

    let stays_in_place = site.replaced == Some(address(original.node));
    // Under a tag it does change: it gets that tag.
    if stays_in_place && place.depth == 0 {
        landing.own_place.set(true);
        return Ok(assigned_null());
    }

    // The copy keeps the comment behind it, which is the one behind the pair.
    if place.depth > 0 && site.replaced_pair_value == Some(address(original.node)) {
        landing.wraps_pair_value.set(true);
    }

    let copier = Copier {
        py,
        original: &original,
        to: &to,
        target,
        landing,
        site,
        dropped: OnceCell::new(),
    };
    copier.refuse_part_of_secret()?;

    // An anchor stays on its place, and an alias cannot carry one.
    let write_out = site.has_anchor && place.is_whole;
    let mut copy = copier.copy_whole(place.in_flow, write_out)?;
    if place.is_whole {
        landing.is_whole_copy.set(true);
        landing.is_directive.set(copy.source().is_some());
    }

    // The key of the original stays with its comments when only its value is
    // wrapped in something else (`doc["a"] = [doc["a"]]`).
    let mut outer = if stays_in_place {
        landing.wraps_replaced.set(true);
        change_place_comments(&mut copy, |comments| {
            comments.inline = None;
            comments.inline_spaces = 0;
            comments.inline_unspaced = false;
            comments.inline_before_value = false;
            comments.blanks_behind_inline = Box::default();
            comments.blanks_before_inline = Box::default();
        });
        Vec::new()
    } else {
        // The lines above the first entry of the value that is replaced are
        // that value's, and stay on its place as its other comments do. A
        // copy of that entry does not bring them a second time.
        let holder_is_replaced = original
            .holders
            .last()
            .is_some_and(|(holder, _)| site.replaced == Some(address(holder)));
        original.outer_head(!holder_is_replaced)
    };

    // The comments a copy brings along are its own where it lands, and none
    // that open a flow collection it becomes the first entry of.
    copy.own_head_comments();
    for comment in &mut outer {
        comment.set_by_edit = true;
    }

    landing.copied.borrow_mut().insert(copy.serial(), outer);
    Ok(copy)
}

/// Copies one parsed node, see [`copied_node`].
struct Copier<'a, 'd, 'py> {
    py: Python<'py>,
    original: &'a Original<'d>,
    /// The document the copy goes in.
    to: &'a YAMLRocksDocument,
    /// How a value is written there.
    target: &'a ValueTarget,
    landing: &'a Landing,
    site: &'a Site,
    /// The nodes whose anchors the copy does not have: those inside the
    /// original, and inside each definition being written out. Only looked up
    /// once it has an alias.
    dropped: OnceCell<RefCell<HashSet<*const YamlNode>>>,
}

impl Copier<'_, '_, '_> {
    /// The copy of the original as it stands in its new place, without the
    /// comments above its key or dash. An alias is written out when
    /// `write_out` says so.
    fn copy_whole(&self, in_flow: bool, write_out: bool) -> PyResult<YamlNode> {
        let Original { node, role, .. } = *self.original;
        let written_in = self.original.file_id();
        let mut copy = match self.definition_to_write_out(node, write_out)? {
            Some(definition) => self.written_out(node, definition, role, in_flow)?,
            None => self.copy(node, written_in, role, in_flow)?,
        };

        let is_filled = is_collection(node);
        let starts_with_entry = copy.is_filled_block_collection();
        change_place_comments(&mut copy, |comments| {
            // The blank lines and the padding are those of the place it was in.
            comments.set_blank_before(BlankRun::default());
            comments.value_pad = 0;
            comments.blanks_behind_value = Box::default();
            comments.blanks_before_inline = Box::default();
            match role {
                Role::Key => comments.head.clear(),
                Role::Item => comments.head.retain(is_inside_item),
                Role::Root | Role::Value => {}
            }
            // Below `key: # note`, the lines above a value on a line of its own
            // are marked. Those above a first entry are not.
            let is_marked = comments.inline_before_value && !starts_with_entry;
            for comment in &mut comments.head {
                comment.below_introducer = is_marked && !comment.behind_header;
            }
            // Below a root that is one scalar, the lines are the document's.
            if role == Role::Root && !is_filled {
                comments.foot.clear();
            }
        });
        copy.set_blanks_behind_introducer(Box::default());
        copy.take_flow_place_of(&YamlNode::new(YamlNodeKind::Null, Span::default()));
        copy.set_colon_left_out(false);
        copy.explicit_key = false;
        if copy.style == NodeStyle::Flow {
            copy.compact = false;
        }
        Ok(copy)
    }

    /// A copy of `node`, which is written in the file `written_in`.
    fn copy(
        &self,
        node: &YamlNode,
        written_in: u32,
        role: Role,
        in_flow: bool,
    ) -> PyResult<YamlNode> {
        // Grow the native stack on demand: this recurses once per level the
        // input nests. See [`crate::stack`].
        crate::stack::guard(|| self.copy_inner(node, written_in, role, in_flow))
    }

    fn copy_inner(
        &self,
        node: &YamlNode,
        written_in: u32,
        role: Role,
        in_flow: bool,
    ) -> PyResult<YamlNode> {
        if let Some(source) = node.source() {
            return self.copy_directive(node, source, written_in, in_flow);
        }
        if let Some(definition) = self.definition_to_write_out(node, false)? {
            return self.written_out(node, definition, role, in_flow);
        }

        self.spend()?;
        let file_id = node.span.file_id;
        let entries_in_flow = in_flow || node.style == NodeStyle::Flow;
        let kind = match &node.kind {
            YamlNodeKind::Mapping(pairs) => YamlNodeKind::Mapping(
                pairs
                    .iter()
                    .map(|(key, value)| {
                        let mut new_key = self.copy(key, file_id, Role::Key, entries_in_flow)?;
                        // A collection an alias brings in as a key starts at
                        // its `?`, not below a key or a dash.
                        if matches!(key.kind, YamlNodeKind::Alias(_)) {
                            super::set_blank_above_first_entry(&mut new_key, BlankRun::default());
                        }
                        let mut value = self.copy(value, file_id, Role::Value, entries_in_flow)?;
                        // A flow collection writes the entry of a block mapping
                        // (`? key`) with its `:`, which parts an empty key and a
                        // comment behind it.
                        if entries_in_flow && node.style == NodeStyle::Block {
                            value.set_colon_left_out(false);
                        }
                        Ok((new_key, value))
                    })
                    .collect::<PyResult<_>>()?,
            ),
            YamlNodeKind::Sequence(items) => YamlNodeKind::Sequence(
                items
                    .iter()
                    .map(|item| self.copy(item, file_id, Role::Item, entries_in_flow))
                    .collect::<PyResult<_>>()?,
            ),
            other => other.clone(),
        };

        let mut copy = YamlNode::new(kind, self.span()).with_fresh_serial();
        copy.style = node.style;
        copy.synthetic = node.synthetic;
        copy.explicit_key = node.explicit_key;
        copy.set_colon_left_out(node.colon_left_out());
        copy.set_comments(node.to_comments_of_copy());
        copy.set_starts_below_introducer(node.starts_below_introducer());
        copy.set_properties_below_introducer(node.properties_below_introducer());
        copy.set_blank_below_introducer(node.blank_run_below_introducer());
        copy.set_blanks_behind_introducer(node.blanks_behind_introducer().into());
        copy.set_blanks_behind_properties(node.blanks_behind_properties().into());
        copy.copy_flow_layout_of(node);
        if let Some(tag) = node.tag() {
            copy.set_tag(Some(self.tag(tag)?));
        }
        self.settle_text(&mut copy, node, in_flow)?;
        if in_flow {
            write_in_flow(&mut copy);
        }
        Ok(copy)
    }

    /// Where the copy starts, as far as anything can say: in the file it goes
    /// in, with no line of its own yet.
    fn span(&self) -> Span {
        Span {
            file_id: self.site.file_id,
            ..Span::default()
        }
    }

    /// Pay for one node of the copy.
    fn spend(&self) -> PyResult<()> {
        self.landing.spend().ok_or_else(|| {
            alias_bomb_error(
                self.py,
                self.original.node.span,
                &self.original.doc.file_map,
            )
        })
    }

    /// The definition of the alias `node`, when its value has to be written
    /// out: `*name` does not refer to it where the copy goes, or an alias
    /// cannot stand there (`write_out`). `None` for any other node.
    fn definition_to_write_out(
        &self,
        node: &YamlNode,
        write_out: bool,
    ) -> PyResult<Option<&YamlNode>> {
        let YamlNodeKind::Alias(name) = &node.kind else {
            return Ok(None);
        };
        let definition = self.original.anchors.definition(node).ok_or_else(|| {
            pyo3::exceptions::PyKeyError::new_err(format!(
                "cannot copy this node: its alias *{} has no anchor",
                shown(name)
            ))
        })?;
        let is_dropped = self
            .dropped_nodes()
            .borrow()
            .contains(&std::ptr::from_ref(definition));
        // No name in another document stands for a node of this one.
        let same_document = std::ptr::eq(self.original.doc, self.to);
        let stays = !write_out
            && same_document
            && !is_dropped
            && self.landing.names(self.to, name, definition)?;
        Ok((!stays).then_some(definition))
    }

    /// See [`dropped`](Self::dropped).
    fn dropped_nodes(&self) -> &RefCell<HashSet<*const YamlNode>> {
        self.dropped.get_or_init(|| {
            let mut dropped = HashSet::new();
            collect_edited_nodes(self.original.node, &mut dropped);
            RefCell::new(dropped)
        })
    }

    /// A copy of `definition` in the place of `alias`, which is a `role`
    /// there. The comments inside the definition come along. The ones around
    /// it stay behind, and those around the alias are kept.
    fn written_out(
        &self,
        alias: &YamlNode,
        definition: &YamlNode,
        role: Role,
        in_flow: bool,
    ) -> PyResult<YamlNode> {
        // An alias costs a node as well, so a copy that only follows aliases
        // comes to an end too.
        self.spend()?;
        let place = self
            .original
            .doc
            .nodes
            .definition_places(self.original.document)
            .get(&address(definition))
            .copied()
            .unwrap_or(DefinitionPlace {
                file_id: definition.span.file_id,
                is_item: false,
            });

        // The anchors inside the definition are dropped as well, so an alias
        // in it to one of those is written out too. Any other alias to them
        // still names what it did.
        let mut inside = HashSet::new();
        collect_edited_nodes(definition, &mut inside);
        inside.retain(|node| self.dropped_nodes().borrow_mut().insert(*node));
        let mut copy = self.copy(definition, place.file_id, role, in_flow)?;
        let mut dropped = self.dropped_nodes().borrow_mut();
        for node in &inside {
            dropped.remove(node);
        }
        drop(dropped);

        let mut around = alias.to_comments_of_copy();
        let is_filled = copy.is_filled_block_collection();
        change_place_comments(&mut copy, |comments| {
            let mut inside = std::mem::take(&mut comments.head);
            if place.is_item {
                inside.retain(is_inside_item);
            }
            for comment in &mut inside {
                comment.below_introducer = role == Role::Item;
            }

            around.head.extend(inside);
            around.foot = std::mem::take(&mut comments.foot);
            around.raw = comments.raw.take();
            // A block collection starts on the line below the comment that
            // was behind the alias.
            around.inline_before_value |= around.inline.is_some() && is_filled;
            *comments = around;
        });
        // The comment behind the header of a block scalar is around it as well.
        if !settle_header_comment(&mut copy) {
            copy.set_raw(None);
        }
        copy.start_in_place_of(alias);
        copy.explicit_key = alias.explicit_key;
        Ok(copy)
    }

    /// `tag` spelled as the document the copy goes in reads it. Refused when
    /// nothing there spells it, and when that document resolves the tag, which
    /// the original's did not.
    fn tag(&self, tag: &NodeTag) -> PyResult<NodeTag> {
        let resolved = tag.resolved();
        if restyle::is_resolved_by(resolved, self.to.resolve_tags) {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "cannot copy this node here: it has the tag '{}', which the document it was \
                 loaded in did not resolve, and this one does",
                shown(resolved)
            )));
        }
        restyle::tag_naming(tag, &self.target.tag_handles).ok_or_else(|| {
            pyo3::exceptions::PyValueError::new_err(format!(
                "cannot copy this node here: the %TAG directives of this document leave no \
                 way to write its tag '{}'",
                shown(resolved)
            ))
        })
    }

    /// Write the scalar `copy`, made of `node`, so that it reads as the same
    /// value where it goes. It keeps its text and style wherever they do.
    fn settle_text(&self, copy: &mut YamlNode, node: &YamlNode, in_flow: bool) -> PyResult<()> {
        if is_collection(node) || matches!(node.kind, YamlNodeKind::Alias(_)) {
            return Ok(());
        }

        let context = StyleContext {
            schemas: &self.target.reading_schemas,
            resolve_timestamps: self.target.resolve_timestamps,
            in_flow,
        };
        let reading = crate::key_text::Reading {
            schema: self.original.schema,
            resolve_timestamps: self.original.doc.resolve_timestamps,
        };
        if restyle::is_date_unread(node, reading, context) {
            return Err(pyo3::exceptions::PyTypeError::new_err(
                "cannot copy this node here: it holds a date, which this document reads as a \
                 string; load it with OPT_TIMESTAMPS",
            ));
        }
        if let Some(value) = restyle::reads_otherwise(copy, reading, context) {
            let target = ScalarTarget {
                in_flow,
                ..self.target.scalars.clone()
            };
            let written = assigned_scalar(value, &target);
            copy.kind = written.kind;
            copy.synthetic = written.synthetic;
            copy.set_raw(None);
            if restyle::reads_as_original(copy, node, reading, context) {
                return Ok(());
            }
            return Err(pyo3::exceptions::PyValueError::new_err(
                "cannot copy this node here: this document reads a scalar in it as another \
                 value, under another YAML version, and its tag leaves no other way to write it",
            ));
        }

        // The source of a scalar over more lines is written as it is, with
        // the line breaks of the document it goes in. After an edit, like to
        // another style, it is no longer the text of the original.
        if let Some(raw) = copy.comments().raw {
            // In a flow collection its further lines may not be deep
            // enough; a source on one line has none. One with a YAML 1.1
            // line break is written anew there, with that escaped.
            let on_one_line =
                !raw.contains(['\n', '\r']) && !crate::emit_util::contains_yaml_11_line_break(raw);
            let fits = !in_flow || on_one_line || self.original.node.style == NodeStyle::Flow;
            // Another comment, anchor or tag leaves the text itself as it was.
            let is_retouched = matches!(node.source_place(), Some(SourcePlace::Retouched { .. }));
            let is_current = node.replays_raw() || is_retouched;
            let keeps = fits && is_current;
            let raw = keeps.then(|| raw.replace("\r\n", "\n").replace('\r', "\n"));
            copy.set_raw(raw);
            copy.copy_text_floor_of(node);
            if is_retouched && !settle_header_comment(copy) {
                copy.set_raw(None);
            }
            copy.set_raw_was_copied(copy.comments().raw.is_some());
        }

        let YamlNodeKind::Scalar(text, style) = &copy.kind else {
            return Ok(());
        };
        // Its own lines hold what its style cannot from the text alone, like
        // the line break in a single-quoted one.
        let has_lines = copy.raw_was_copied();
        if !has_lines && restyle::unwritable_in(text, *style, in_flow).is_some() {
            let fitting =
                restyle::auto_style(copy, self.target.double_quotes, self.target.schema, context);
            if let Some(fitting) = fitting {
                copy.set_raw(None);
                if let YamlNodeKind::Scalar(_, style) = &mut copy.kind {
                    *style = fitting;
                }
            }
        }
        Ok(())
    }

    /// Refuse to copy a part of what a `!secret` holds out of the file the
    /// secret is in: no directive stands for a part, so it would be written
    /// there as plain text.
    fn refuse_part_of_secret(&self) -> PyResult<()> {
        let Some((name, secrets_file, written_in)) = self.original.secret_around() else {
            return Ok(());
        };
        let same_document = std::ptr::eq(self.original.doc, self.to);
        if same_document && self.site.file_id == secrets_file {
            return Ok(());
        }
        Err(self.refusal(
            "!secret",
            name,
            written_in,
            "it is only a part of that secret, which would be written here as plain text",
        ))
    }

    /// The error for a copy that cannot hold the directive `tag target`, which
    /// is written in the file `written_in` of the original's document.
    fn refusal(&self, tag: &str, target: &str, written_in: u32, reason: &str) -> PyErr {
        let from = self.original.doc;
        let in_memory = written_in == ROOT_FILE_ID && !from.root_is_a_file;
        let file = from
            .file_map
            .get(written_in as usize)
            .filter(|_| !in_memory)
            .map_or_else(String::new, |path| format!(" of '{}'", shown_path(path)));
        copy_error(
            self.py,
            format!(
                "cannot copy this node here: it holds the '{tag} {}'{file}, and {reason}",
                shown(target)
            ),
        )
    }

    /// A copy of `node`, the value of the directive `source` written in the
    /// file `written_in`, as that directive. Its content is copied as it is,
    /// since it stays in its own file.
    fn copy_directive(
        &self,
        node: &YamlNode,
        source: &IncludeSource,
        written_in: u32,
        in_flow: bool,
    ) -> PyResult<YamlNode> {
        let name = source.tag.resolved();
        let refuse = |reason: &str| Err(self.refusal(name, &source.target, written_in, reason));
        if let Some(reason) = self.directive_refusal(node, source, written_in) {
            return refuse(reason);
        }
        let handles = &self.target.tag_handles;
        let Some(tag) = crate::roundtrip::anchors::tag_written_under(&source.tag, handles) else {
            return refuse("the %TAG directives of this document leave no way to write that tag");
        };
        if !self.stays_loadable(node) {
            return refuse(TOO_MANY_FILES);
        }
        self.spend_on_all(node)?;

        let (from, to) = (self.original.doc, self.to);
        let mut known_here = self.landing.secrets.borrow_mut();
        let mut not_needed = SecretsFiles::new();
        let secrets = if std::ptr::eq(from, to) {
            &mut not_needed
        } else {
            known_here.get_or_insert_with(|| known_secrets(to))
        };

        let mut copy = node.clone().with_fresh_serial();
        copy.set_anchor(None);
        copy.set_source_place(None);
        // A copy has spaces in front of its comment, as any other has. That
        // comment is the one of its place, not one inside the included file.
        change_place_comments(&mut copy, |comments| {
            comments.blanks_before_inline = Box::default();
        });
        copy.set_document_text(None);
        copy.set_directives(Box::default());
        copy.set_empty_documents(None);
        copy.set_document_spacing(None);
        copy.explicit_start = false;
        copy.set_leading_bom(false);

        Rebase {
            from,
            to,
            written_in,
            lands_in: self.site.file_id,
            new_files: &mut self.landing.new_files.borrow_mut(),
            file_ids: HashMap::new(),
            secrets,
        }
        .node(&mut copy);
        if let Some(source) = copy.source_mut() {
            source.tag = tag;
        }
        if in_flow {
            copy.set_starts_below_introducer(false);
            copy.set_blank_below_introducer(BlankRun::default());
        }
        Ok(copy)
    }

    /// Why the directive `source`, which `node` is the value of, would not
    /// surely read the same where the copy goes. `None` when it does.
    fn directive_refusal(
        &self,
        node: &YamlNode,
        source: &IncludeSource,
        written_in: u32,
    ) -> Option<&'static str> {
        let (from, to) = (self.original.doc, self.to);
        let same_document = std::ptr::eq(from, to);
        let name = source.tag.resolved();
        if !restyle::is_resolved_by(name, to.resolve_tags) {
            return Some("this document was loaded without the option that reads it");
        }
        if self.site.in_secret {
            return Some("a secrets.yaml is plain data, in which no directive is read");
        }

        let target_schema = to.schema_at(&self.landing.path);
        let read_alike = self.original.schema == target_schema
            && from.options_schema == to.options_schema
            && from.resolve_timestamps == to.resolve_timestamps
            && same_tags(from.resolve_tags, to.resolve_tags);
        if name != "!env_var" && !read_alike {
            return Some(OTHER_OPTIONS);
        }
        if !same_document {
            if holds_edit(node) {
                return Some("what it reads was edited since it was loaded");
            }
            let mut read = ReadFiles::default();
            read.add_node(node, &from.file_map, 0);
            if (read.misses_secret && !to.keeps_missing_secrets)
                || (read.misses_env_var && !to.keeps_missing_env_vars)
            {
                return Some("what it names is missing, which a load of this document refuses");
            }
        }

        match name {
            "!env_var" => None,
            "!secret" => {
                let same = self.reads_same_secret(source.secret(), written_in);
                (!same).then_some("written here, the directive could read another secret")
            }
            _ => self.include_refusal(node, source, written_in),
        }
    }

    /// Whether a `!secret` written in the file `written_in` of the original's
    /// document, which read `origin`, surely reads the same one in the file
    /// the copy goes in. See [`YAMLRocksDocument::reads_same_secret`].
    fn reads_same_secret(&self, origin: Option<&SecretOrigin>, written_in: u32) -> bool {
        let (from, to) = (self.original.doc, self.to);
        if std::ptr::eq(from, to) {
            return from.reads_same_secret(origin, written_in, self.site.file_id);
        }

        let Some((from_dir, to_dir)) = from
            .secret_lookup_directory(written_in)
            .zip(to.secret_lookup_directory(self.site.file_id))
        else {
            return false;
        };
        let Some(origin) = origin else {
            // Missing where it was looked up, and the lookup ends at the base.
            return from.include_base == to.include_base && from_dir.starts_with(&to_dir);
        };
        let Some(secrets) = from.file_map.get(origin.file.file_id as usize) else {
            return false;
        };
        finds_same_secret(secrets, &from_dir, &to_dir) && is_inside_base(secrets, to)
    }

    /// Why the include `source`, which `node` is the value of and which is
    /// written in the file `written_in`, would not read the same files where
    /// the copy goes. `None` when it does.
    fn include_refusal(
        &self,
        node: &YamlNode,
        source: &IncludeSource,
        written_in: u32,
    ) -> Option<&'static str> {
        let (from, to) = (self.original.doc, self.to);
        let same_document = std::ptr::eq(from, to);
        if same_document && written_in == self.site.file_id {
            return None;
        }

        let from_dir = from.secret_lookup_directory(written_in);
        let to_dir = to.secret_lookup_directory(self.site.file_id);
        let same_target = from_dir.zip(to_dir).is_some_and(|(from_dir, to_dir)| {
            let target = Path::new(&*source.target);
            from_dir == to_dir
                || dunce::canonicalize(from_dir.join(target))
                    .ok()
                    .zip(dunce::canonicalize(to_dir.join(target)).ok())
                    .is_some_and(|(one, other)| one == other)
        });
        if !same_target {
            return Some("written here, the directive would read another file");
        }

        // The files it reads can hold directives themselves, which are read
        // from the new place too.
        let mut read = ReadFiles::default();
        read.add_node(node, &from.file_map, 0);
        if read.reads_directory && from.include_dir_recursive != to.include_dir_recursive {
            return Some(OTHER_OPTIONS);
        }
        if self.site.include_depth + read.longest_chain > MAX_INCLUDE_DEPTH {
            return Some("the chain of includes would be longer than a load follows");
        }
        let is_all_inside = read.paths.iter().all(|path| is_inside_base(path, to))
            && read
                .missing_directories
                .iter()
                .all(|path| is_missing_inside_base(path, to));
        if !same_document && !is_all_inside {
            return Some("what it reads is outside the include base of this document");
        }
        if read.misses_secret && from.include_base != to.include_base {
            return Some("a secret that is missing in it could be found from this document");
        }
        let around = self
            .site
            .around
            .iter()
            .any(|path| read.paths.contains(path));
        around.then_some("it would be written in a file that it reads")
    }

    /// Whether a load of the document still reads no more than it may (see
    /// [`LoadCost`]) with one more copy of the directive
    /// value `node` in it.
    fn stays_loadable(&self, node: &YamlNode) -> bool {
        let mut read = ReadFiles::default();
        read.add_node(node, &self.original.doc.file_map, 0);
        if read.cost.expansions == 0 {
            return true;
        }

        let mut cost = self.landing.load_cost.get().unwrap_or_else(|| {
            let mut held = ReadFiles {
                left_out: self.site.replaced,
                ..ReadFiles::default()
            };
            for document in self.to.nodes.iter() {
                held.add_node(document, &self.to.file_map, 0);
            }
            held.cost
        });
        cost += read.cost;
        self.landing.load_cost.set(Some(cost));
        cost.is_allowed()
    }

    /// Pay for `node` and every node in it.
    fn spend_on_all(&self, node: &YamlNode) -> PyResult<()> {
        // Grow the native stack on demand. See [`crate::stack`].
        crate::stack::guard(|| {
            self.spend()?;
            if let Some(source) = node.source() {
                self.spend_on_source(source)?;
            }
            // What was deleted from it is still held, to write the rest as it
            // was, and is copied along.
            if let Some(SourcePlace::WithoutEntries { removed, .. }) = node.source_place() {
                for entry in removed.iter() {
                    entry
                        .key
                        .iter()
                        .try_for_each(|key| self.spend_on_all(key))?;
                    self.spend_on_all(&entry.node)?;
                }
            }
            match &node.kind {
                YamlNodeKind::Mapping(pairs) => pairs.iter().try_for_each(|(key, value)| {
                    self.spend_on_all(key)?;
                    self.spend_on_all(value)
                }),
                YamlNodeKind::Sequence(items) => {
                    items.iter().try_for_each(|item| self.spend_on_all(item))
                }
                _ => Ok(()),
            }
        })
    }

    /// Pay for what the directive `source` holds next to its content: the
    /// other documents of its files, and the roots of merged ones.
    fn spend_on_source(&self, source: &IncludeSource) -> PyResult<()> {
        match source.included.as_deref() {
            Some(Included::File(stream)) => self.spend_on_stream(stream),
            Some(Included::Directory(directory)) => directory
                .members
                .iter()
                .flat_map(|member| &member.documents)
                .try_for_each(|document| {
                    self.spend_on_stream(&document.stream)?;
                    match &document.layout {
                        DocumentLayout::Merged { shell, .. } => self.spend_on_all(shell),
                        DocumentLayout::Whole | DocumentLayout::Removed => self.spend(),
                    }
                }),
            Some(Included::Secret(_)) | None => Ok(()),
        }
    }

    fn spend_on_stream(&self, stream: &IncludedStream) -> PyResult<()> {
        if let Some(inner) = &stream.root_directive {
            self.spend()?;
            crate::stack::guard(|| self.spend_on_source(inner))?;
        }
        stream
            .later_documents
            .iter()
            .try_for_each(|document| self.spend_on_all(document))
    }
}

/// Whether two loads resolve the same tags.
fn same_tags(one: ResolveTags, other: ResolveTags) -> bool {
    one.includes == other.includes && one.secrets == other.secrets && one.env_var == other.env_var
}

/// Whether the file or directory at `path` is inside the include base of
/// `doc`, so a load of it reads that.
fn is_inside_base(path: &Path, doc: &YAMLRocksDocument) -> bool {
    let Some(base) = &doc.include_base else {
        return false;
    };
    dunce::canonicalize(path).is_ok_and(|path| path.starts_with(base))
}

/// Whether a load of `doc` still reads the directory at `path`, which did not
/// exist, as an empty one, or as the one it is by now: its path has to stay
/// inside the include base, and a link that leads nowhere is refused.
fn is_missing_inside_base(path: &Path, doc: &YAMLRocksDocument) -> bool {
    if path.symlink_metadata().is_ok() {
        return is_inside_base(path, doc);
    }
    doc.include_base
        .as_ref()
        .is_some_and(|base| path.starts_with(base))
}

/// Write `copy`, which goes inside a flow collection, in flow style. What it
/// had only for its place on lines of its own goes.
fn write_in_flow(copy: &mut YamlNode) {
    copy.set_starts_below_introducer(false);
    copy.set_properties_below_introducer(false);
    copy.set_blank_below_introducer(BlankRun::default());
    copy.set_blanks_behind_introducer(Box::default());
    copy.set_blanks_behind_properties(Box::default());
    if !is_collection(copy) || copy.style == NodeStyle::Flow {
        return;
    }

    copy.style = NodeStyle::Flow;
    copy.compact = false;
    if !copy.comments().foot.is_empty() {
        for comment in copy.foot_comments_mut() {
            comment.place = FootPlace::InBrackets;
        }
    }
}

/// Why an include is refused in a document that holds too many.
const TOO_MANY_FILES: &str = "this document would read or list more files than a load allows";

/// The error for a directive that cannot be copied, with `message`.
fn copy_error(py: Python<'_>, message: String) -> PyErr {
    let error = IncludeError {
        kind: IncludeErrorKind::Invalid,
        message,
        path: None,
        include_stack: Vec::new(),
        span: None,
    };
    crate::ffi::errors::include_error(py, &error)
}

/// Why a directive is refused in a document that could read it differently.
const OTHER_OPTIONS: &str =
    "this document was loaded with other options, or reads another YAML version";

/// Whether an edit changed `node`, the value of a directive, or anything in it.
fn holds_edit(node: &YamlNode) -> bool {
    if node.modified
        || node.source().is_some_and(|source| {
            source
                .content_source()
                .directory()
                .is_some_and(|directory| directory.change().is_some())
        })
    {
        return true;
    }

    // The comments around the outermost directive are not part of what it
    // reads, those around one inside are.
    let edited = |child: &YamlNode| holds_edit(child) || written_comments(child).modified;
    crate::stack::guard(|| match &node.kind {
        YamlNodeKind::Mapping(pairs) => pairs
            .iter()
            .any(|(key, value)| edited(key) || edited(value)),
        YamlNodeKind::Sequence(items) => items.iter().any(edited),
        _ => false,
    })
}

/// Makes the copy of a directive's value one of the document it goes in.
///
/// Every file it read gets a new id there: the copy is one more include of
/// that file, and two uses that are edited differently are only told apart by
/// their ids. A `secrets.yaml` has one id for all its uses in a document, so it
/// keeps that one. And every directive in the copy gets a number
/// of its own, which tells the uses of one secret apart (see
/// [`IncludeSource::copy_id`]).
struct Rebase<'a> {
    from: &'a YAMLRocksDocument,
    to: &'a YAMLRocksDocument,
    /// The file the directive is written in, in the document it is from.
    written_in: u32,
    /// The file the copy is written in.
    lands_in: u32,
    new_files: &'a mut Vec<(PathBuf, Option<Arc<SourceText>>)>,
    /// The ids given to the files so far.
    file_ids: HashMap<u32, u32>,
    /// See [`Landing::secrets`]. Not used within one document, where a secret
    /// keeps the file it has.
    secrets: &'a mut SecretsFiles,
}

/// Each `secrets.yaml` that `doc` holds secrets of.
fn known_secrets(doc: &YAMLRocksDocument) -> SecretsFiles {
    let mut known = SecretsFiles::new();
    // A tree no write-back can store holds no secrets it could mix up.
    for secret in collect_secret_uses(&doc.nodes).unwrap_or_default() {
        let file = &secret.origin.file;
        if known.iter().any(|(_, one)| one.file_id == file.file_id) {
            continue;
        }
        if let Some(path) = doc.file_map.get(file.file_id as usize) {
            known.push((path.clone(), Arc::clone(file)));
        }
    }
    known
}

impl Rebase<'_> {
    /// The id the file `file_id` has in the document the copy goes in.
    fn file_id(&mut self, file_id: u32) -> u32 {
        if file_id == self.written_in {
            return self.lands_in;
        }

        let Self {
            from,
            to,
            new_files,
            ..
        } = self;
        *self.file_ids.entry(file_id).or_insert_with(|| {
            let new_id = to.file_map.len() + new_files.len();
            let path = from.file_map.get(file_id as usize).cloned();
            let source = from.file_sources.get(file_id as usize).cloned();
            new_files.push((path.unwrap_or_default(), source.flatten()));
            new_id as u32
        })
    }

    fn node(&mut self, node: &mut YamlNode) {
        // Grow the native stack on demand. See [`crate::stack`].
        crate::stack::guard(|| {
            // The directive first: it says which file is a `secrets.yaml`.
            if let Some(source) = node.source_mut() {
                self.source(source);
            }
            // What a directive reads from an empty file stands where the
            // directive does, and the copy of that is in no loaded text.
            if node.span.file_id == self.written_in {
                node.lose_position();
            }
            node.span.file_id = self.file_id(node.span.file_id);
            if let Some(mut start) = node.tagged_start() {
                start.file_id = self.file_id(start.file_id);
                node.set_tagged_at(start);
            }
            match &mut node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    for (key, value) in pairs {
                        self.node(key);
                        self.node(value);
                    }
                }
                YamlNodeKind::Sequence(items) => {
                    for item in items {
                        self.node(item);
                    }
                }
                _ => {}
            }
        });
    }

    fn source(&mut self, source: &mut IncludeSource) {
        source.copy_id = assigned_null().serial();
        source.target_file_id = source
            .target_file()
            .and_then(|file_id| NonZeroU32::new(self.file_id(file_id)));

        match source.included.as_deref_mut() {
            Some(Included::File(stream)) => self.stream(stream),
            Some(Included::Directory(directory)) => {
                for member in &mut directory.members {
                    member.file_id = self.file_id(member.file_id);
                    for document in &mut member.documents {
                        self.stream(&mut document.stream);
                        if let DocumentLayout::Merged { shell, .. } = &mut document.layout {
                            self.node(shell);
                        }
                    }
                }
            }
            Some(Included::Secret(origin)) => self.secret(origin),
            None => {}
        }
    }

    fn stream(&mut self, stream: &mut IncludedStream) {
        if let Some(inner) = &mut stream.root_directive {
            crate::stack::guard(|| self.source(inner));
        }
        for document in &mut stream.later_documents {
            self.node(document);
        }
    }

    fn secret(&mut self, origin: &mut SecretOrigin) {
        if std::ptr::eq(self.from, self.to) {
            let file_id = origin.file.file_id;
            self.file_ids.insert(file_id, file_id);
            return;
        }

        // Edits to the secrets of one file are put together by its id, so the
        // copy takes the one the file has here, when both read the same text.
        let path = self.from.file_map.get(origin.file.file_id as usize);
        let known = self
            .secrets
            .iter()
            .find(|(known_path, known)| Some(known_path) == path && known.text == origin.file.text);
        let file = match known {
            Some((_, known)) => {
                self.file_ids.insert(origin.file.file_id, known.file_id);
                Arc::clone(known)
            }
            None => {
                let file = Arc::new(SecretsText {
                    file_id: self.file_id(origin.file.file_id),
                    text: origin.file.text.clone(),
                    options: origin.file.options,
                    directives: origin.file.directives.clone(),
                });
                self.secrets
                    .push((path.cloned().unwrap_or_default(), Arc::clone(&file)));
                file
            }
        };
        origin.file = file;
    }
}

/// Take the comments inside a value out of `comments`, those of its place: the
/// ones around it stay. `is_item` is whether it is an item of a sequence,
/// which has the ones above its dash among them.
pub(super) fn drop_inside_comments(comments: &mut Comments, is_item: bool) {
    comments
        .head
        .retain(|comment| is_item && !is_inside_item(comment));
    comments.foot.clear();
}

/// Give `copy`, a copy of a parsed node, the comments of `replaced`, the node
/// it takes the place of: the ones around the key stay, and the ones inside
/// the copy come along.
///
/// A line the copy brings that stands there already, from an earlier
/// assignment of the same node, is not written twice.
pub(super) fn adopt_place_comments(copy: &mut YamlNode, replaced: Comments) {
    let starts_with_entry = copy.is_filled_block_collection();
    change_place_comments(copy, |comments| {
        let mut head = std::mem::take(&mut comments.head);
        let foot = std::mem::take(&mut comments.foot);
        comments.adopt_position_from(replaced);

        // Below the `key: # note` that stays, the lines above a value on a
        // line of its own are marked.
        if comments.inline_before_value && !starts_with_entry {
            for comment in &mut head {
                comment.below_introducer = !comment.behind_header;
            }
        }

        let kept = comments.head.len();
        let has_head =
            kept >= head.len() && same_head_lines(&comments.head[kept - head.len()..], &head);
        if !has_head {
            comments.head.extend(head);
        }
        let has_foot = comments.foot.len() >= foot.len()
            && same_foot_lines(&comments.foot[..foot.len()], &foot);
        if !has_foot {
            comments.foot.splice(0..0, foot);
        }
    });
}
