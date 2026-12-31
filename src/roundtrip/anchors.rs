//! Anchor and alias resolution over the round-trip AST.
//!
//! Pure logic (no Python) used by `YAMLRocksDocument`/`YAMLRocksNode`: locating a `&anchor`'s
//! defining path, ordering paths in document order so an alias can only point
//! back at an earlier anchor, detaching an alias into an independent deep copy,
//! and building the anchor map that the AST-to-Python conversion resolves aliases
//! against.
//!
//! YAML lets a document define the same anchor name more than once. An alias
//! then means the nearest definition *before* it in document order, so a name
//! alone cannot say which node an alias refers to. [`AnchorIndex`] answers that
//! per alias, and every read path resolves aliases through it.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use crate::encode::has_flow_indicator;
use crate::key_text::Reading;
use crate::limits::MAX_ALIAS_NODES;
use crate::parser::{expand_tag, named_tag_handle, TagHandles};
use crate::roundtrip::ast::{
    BlankRun, DocumentLayout, IncludeSource, IncludedDirectory, NodeTag, SecretOrigin, YamlNode,
    YamlNodeKind,
};
use crate::roundtrip::key::KeyStep;
use crate::scanner::Span;

use super::document::{child_ref, resolve_path, set_blank_above_first_entry, ItemStep, PathSeg};
use super::indexed::DocumentTree;

/// The path of the definition the alias at `path` refers to: the nearest
/// `&name` before it in document order. `None` when `path` is not an alias,
/// its anchor is undefined, or the definition sits below an alias key that
/// refers to nothing, where no path leads.
///
/// The path leads to that very node, also when it is the value of a key
/// repeated later in its mapping, which a lookup by that key would not reach.
pub(crate) fn alias_target_path(
    roots: &[YamlNode],
    path: &[PathSeg],
    reading: Reading,
) -> Option<Vec<PathSeg>> {
    let alias = resolve_path(roots, path)?;
    if !matches!(alias.kind, YamlNodeKind::Alias(_)) {
        return None;
    }
    let root = roots.first()?;
    let target = AnchorIndex::build(std::slice::from_ref(root)).target(alias)?;
    node_path(root, target, reading)
}

/// The path from `root` to the node `target` (compared by identity), or `None`
/// when no path leads there (below an alias key that refers to nothing).
///
/// An entry keyed by an alias (`*k : v`) is stepped into by the key its
/// definition reads as, so the anchors are indexed the first time the walk
/// meets one.
pub(crate) fn node_path(
    root: &YamlNode,
    target: &YamlNode,
    reading: Reading,
) -> Option<Vec<PathSeg>> {
    let mut walk = NodePathWalk {
        target,
        steps: EntrySteps::new(root, reading),
        found: None,
    };
    walk.visit(root, &mut Vec::new());
    walk.found
}

/// The state of one [`node_path`] search.
struct NodePathWalk<'a> {
    target: &'a YamlNode,
    steps: EntrySteps<'a>,
    found: Option<Vec<PathSeg>>,
}

impl<'a> NodePathWalk<'a> {
    fn visit(&mut self, node: &'a YamlNode, prefix: &mut Vec<PathSeg>) {
        // Recurses once per nesting level over attacker-controlled depth.
        crate::stack::guard(|| {
            if self.found.is_some() {
                return;
            }
            if std::ptr::eq(node, self.target) {
                self.found = Some(prefix.clone());
                return;
            }

            match &node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    for (position, (key, value)) in pairs.iter().enumerate() {
                        let Some(step) = self.steps.key_step(position, key) else {
                            continue;
                        };

                        // The key node first: an anchor may sit on it.
                        prefix.push(PathSeg::KeyNode(step.clone()));
                        self.visit(key, prefix);
                        prefix.pop();
                        prefix.push(PathSeg::Key(step));
                        self.visit(value, prefix);
                        prefix.pop();
                    }
                }
                YamlNodeKind::Sequence(items) => {
                    for (index, item) in items.iter().enumerate() {
                        prefix.push(PathSeg::Index(ItemStep::of(index, item)));
                        self.visit(item, prefix);
                        prefix.pop();
                    }
                }
                _ => {}
            }
        })
    }
}

/// Makes the path step into each entry of the mappings of one document.
pub(crate) struct EntrySteps<'a> {
    /// The root of the document.
    root: &'a YamlNode,
    reading: Reading,
    /// The anchors of `root`, indexed the first time an alias key needs them.
    anchors: OnceCell<AnchorIndex<'a>>,
}

impl<'a> EntrySteps<'a> {
    /// The steps into the mappings of the document `root`, read under
    /// `reading`.
    pub(crate) fn new(root: &'a YamlNode, reading: Reading) -> Self {
        Self {
            root,
            reading,
            anchors: OnceCell::new(),
        }
    }

    /// The step to the entry at `position` of its mapping, keyed by `key`, an
    /// alias key (`*k : v`) by the definition it reads as. `None` for an alias
    /// that refers to nothing.
    pub(crate) fn key_step(&self, position: usize, key: &YamlNode) -> Option<KeyStep> {
        if !matches!(key.kind, YamlNodeKind::Alias(_)) {
            return Some(KeyStep::of(key, self.reading)?.at(position));
        }

        let anchors = self
            .anchors
            .get_or_init(|| AnchorIndex::build(std::slice::from_ref(self.root)));
        Some(KeyStep::of_alias_key(key, anchors.target(key)?, self.reading)?.at(position))
    }
}

/// Whether path `a` strictly precedes path `b` in document (emission) order.
///
/// Walks both paths from the root: an ancestor precedes its descendants, and at
/// the first diverging step the order is decided by position within the shared
/// container (key order for a mapping, index for a sequence). Used to enforce
/// that an alias's anchor is defined before the alias.
pub(crate) fn path_precedes(roots: &[YamlNode], a: &[PathSeg], b: &[PathSeg]) -> bool {
    let mut node = roots.first();
    let mut i = 0;
    loop {
        match (a.get(i), b.get(i)) {
            (None, None) => return false,    // same node: not strictly before
            (None, Some(_)) => return true,  // `a` is an ancestor of `b`
            (Some(_), None) => return false, // `b` is an ancestor of `a`
            (Some(sa), Some(sb)) => {
                if same_step(node, sa, sb) {
                    node = node.and_then(|n| child_ref(n, sa));
                    i += 1;
                    continue;
                }
                return seg_order(node, sa) < seg_order(node, sb);
            }
        }
    }
}

/// Whether `path` leads to the node `prefix` leads to, or into it: the
/// steps of `prefix` are the first steps of `path`, as each step finds its
/// child in `roots` now.
pub(crate) fn path_within(roots: &[YamlNode], path: &[PathSeg], prefix: &[PathSeg]) -> bool {
    if prefix.len() > path.len() {
        return false;
    }

    let mut node = roots.first();
    for (a, b) in path.iter().zip(prefix) {
        if !same_step(node, a, b) {
            return false;
        }
        node = node.and_then(|n| child_ref(n, a));
    }
    true
}

/// Whether `a` and `b` step from `node` to the same child. Two steps to one
/// sequence item can differ in the position they were taken at, when an
/// earlier item was deleted in between (see [`ItemStep`]).
fn same_step(node: Option<&YamlNode>, a: &PathSeg, b: &PathSeg) -> bool {
    match (node.map(|n| &n.kind), a, b) {
        (Some(YamlNodeKind::Sequence(items)), PathSeg::Index(a), PathSeg::Index(b)) => {
            a.position(items).is_some() && a.position(items) == b.position(items)
        }
        _ => a == b,
    }
}

/// Position of `seg` within its container `node` (key index for a mapping,
/// element index for a sequence). Missing entries sort last.
pub(crate) fn seg_order(node: Option<&YamlNode>, seg: &PathSeg) -> usize {
    match (node.map(|n| &n.kind), seg) {
        // A key node and its value share the entry's position. Comparing the two
        // (only reachable for a same-entry self-reference like `&a k: *a`) yields
        // "neither precedes", which is acceptable: the order matters only when
        // creating a new alias via the edit API, never on load.
        (Some(YamlNodeKind::Mapping(pairs)), PathSeg::Key(step) | PathSeg::KeyNode(step)) => {
            step.position(pairs).unwrap_or(usize::MAX)
        }
        (Some(YamlNodeKind::Sequence(items)), PathSeg::Index(step)) => {
            step.position(items).unwrap_or(usize::MAX)
        }
        _ => usize::MAX,
    }
}

/// The path to the node carrying `&name` in the first document, by document
/// order (the first match wins; well-formed documents have unique anchors). A
/// collection used as a key is searched too, as `node.key` leads there.
pub(crate) fn find_anchor_path(
    roots: &[YamlNode],
    name: &str,
    reading: Reading,
) -> Option<Vec<PathSeg>> {
    let root = roots.first()?;
    let steps = EntrySteps::new(root, reading);
    let mut found = None;
    walk_anchor(root, name, &steps, &mut Vec::new(), &mut found);
    found
}

fn walk_anchor(
    node: &YamlNode,
    name: &str,
    steps: &EntrySteps<'_>,
    prefix: &mut Vec<PathSeg>,
    found: &mut Option<Vec<PathSeg>>,
) {
    // Grow the native stack on demand: this recurses once per nesting level over
    // attacker-controlled AST depth. See [`crate::stack`].
    crate::stack::guard(|| walk_anchor_inner(node, name, steps, prefix, found))
}

fn walk_anchor_inner(
    node: &YamlNode,
    name: &str,
    steps: &EntrySteps<'_>,
    prefix: &mut Vec<PathSeg>,
    found: &mut Option<Vec<PathSeg>>,
) {
    if found.is_some() {
        return;
    }
    if node.anchor() == Some(name) {
        *found = Some(prefix.clone());
        return;
    }
    visit_children(node, steps, prefix, true, &mut |child, p| {
        walk_anchor(child, name, steps, p, found)
    });
}

/// Collect `(anchor_name, path)` for every `&name` definition in `node`.
pub(crate) fn collect_anchor_paths(
    node: &YamlNode,
    steps: &EntrySteps<'_>,
    prefix: &mut Vec<PathSeg>,
    out: &mut Vec<(String, Vec<PathSeg>)>,
) {
    // Grow the native stack on demand: this recurses once per nesting level over
    // attacker-controlled AST depth. See [`crate::stack`].
    crate::stack::guard(|| {
        if let Some(name) = node.anchor() {
            out.push((name.to_owned(), prefix.clone()));
        }
        for_each_child(node, steps, prefix, &mut |child, p| {
            collect_anchor_paths(child, steps, p, out)
        });
    });
}

/// The path of every alias in `root` that refers to the definition `anchored`,
/// in document order. A later redefinition of the same name takes over from
/// there on, so its aliases are not counted here.
pub(crate) fn alias_paths_of(
    root: &YamlNode,
    anchored: &YamlNode,
    reading: Reading,
) -> Vec<Vec<PathSeg>> {
    if anchored.anchor().is_none() {
        return Vec::new();
    }
    let mut aliases = Vec::new();

    // Even a name defined once is not enough to go by: an alias of that name
    // written in another file does not refer to it. So each alias is judged.
    let index = AnchorIndex::build(std::slice::from_ref(root));
    collect_alias_paths_to(
        root,
        anchored,
        &index,
        &EntrySteps::new(root, reading),
        &mut Vec::new(),
        &mut aliases,
    );
    aliases
}

/// Collect the path of every alias in `node` that `index` resolves to the
/// definition `anchored`. Each alias is judged as the walk meets it, so a path
/// is never looked up again.
fn collect_alias_paths_to(
    node: &YamlNode,
    anchored: &YamlNode,
    index: &AnchorIndex<'_>,
    steps: &EntrySteps<'_>,
    prefix: &mut Vec<PathSeg>,
    out: &mut Vec<Vec<PathSeg>>,
) {
    if let YamlNodeKind::Alias(_) = &node.kind {
        if index
            .target(node)
            .is_some_and(|target| std::ptr::eq(target, anchored))
        {
            out.push(prefix.clone());
        }
        return;
    }

    // Grow the native stack on demand: this recurses once per nesting level over
    // attacker-controlled AST depth. See [`crate::stack`].
    crate::stack::guard(|| {
        for_each_child(node, steps, prefix, &mut |child, p| {
            collect_alias_paths_to(child, anchored, index, steps, p, out)
        });
    });
}

/// Visit each child of `node` that `anchors` and `aliases` list: a mapping
/// key node (`PathSeg::KeyNode`), its value (`PathSeg::Key`), and a sequence
/// element (`PathSeg::Index`), pushing the segment onto `prefix` for the call.
/// The key is visited before its value, matching document order. Scalar, null
/// and alias keys are listed (an alias key by the key its definition reads
/// as). Of an entry keyed by a collection, or by an alias of one, only the
/// value is: the key node itself, and what is inside it, is skipped.
///
/// Every entry is visited, a key repeated later in its mapping too: its step
/// names its own key node (see [`KeyStep`]), so an anchor on a shadowed entry
/// has a path that leads to it.
pub(crate) fn for_each_child(
    node: &YamlNode,
    steps: &EntrySteps<'_>,
    prefix: &mut Vec<PathSeg>,
    visit: &mut dyn FnMut(&YamlNode, &mut Vec<PathSeg>),
) {
    visit_children(node, steps, prefix, false, visit);
}

/// The walk of [`for_each_child`], which visits a collection key as well when
/// `collection_keys` is set.
fn visit_children(
    node: &YamlNode,
    steps: &EntrySteps<'_>,
    prefix: &mut Vec<PathSeg>,
    collection_keys: bool,
    visit: &mut dyn FnMut(&YamlNode, &mut Vec<PathSeg>),
) {
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            for (position, (key, val)) in pairs.iter().enumerate() {
                let Some(step) = steps.key_step(position, key) else {
                    continue;
                };

                // The key node first: an anchor may sit on it (`&a foo: bar`).
                if collection_keys || !step.is_collection() {
                    prefix.push(PathSeg::KeyNode(step.clone()));
                    visit(key, prefix);
                    prefix.pop();
                }
                prefix.push(PathSeg::Key(step));
                visit(val, prefix);
                prefix.pop();
            }
        }
        YamlNodeKind::Sequence(items) => {
            for (i, item) in items.iter().enumerate() {
                prefix.push(PathSeg::Index(ItemStep::of(i, item)));
                visit(item, prefix);
                prefix.pop();
            }
        }
        _ => {}
    }
}

/// Why [`detached_clone`] made no copy.
#[derive(Debug)]
pub(crate) enum DetachRefusal {
    /// It would hold more than [`MAX_ALIAS_NODES`] nodes.
    TooManyNodes,
    /// It holds the `!secret` named `name`, written in the file `file_id`,
    /// which cannot be written as that directive in the file of the copy.
    Secret {
        name: Box<str>,
        file_id: u32,
        /// Whether a directory include merged the entries of the secret with
        /// others, so no node stands for the directive.
        merged: bool,
    },
    /// It holds a directive written in the file `file_id` whose tag, `tag`,
    /// the `%TAG` directives of the copy's document leave no way to write.
    Tag { tag: Box<str>, file_id: u32 },
}

/// Where a detached copy is written, which decides the directives it can hold.
pub(crate) struct DetachedPlace<'a> {
    /// The `%TAG` handles of the document the copy is written in.
    pub handles: TagHandles,
    /// Whether a `!secret` written in the file with the given `file_id` still
    /// reads the same secret when it is written in the file of the copy. The
    /// origin is where the secret was found, or `None` for one that was
    /// missing at the load.
    pub reads_same_secret: &'a dyn Fn(u32, Option<&SecretOrigin>) -> bool,
}

/// Deep-clone `node` into an independent subtree: anchors stripped and inner
/// aliases expanded to copies of their targets, but styles and comments kept.
/// Used by `YAMLRocksNode.detach`. `refs` resolves each alias to its (real)
/// definition node.
///
/// An include is written out in full, but a `!secret` or `!env_var` stays the
/// directive it is: its value never goes into the file of the copy.
///
/// Refused when the copy would hold more than [`MAX_ALIAS_NODES`] nodes, or a
/// secret that cannot stay a directive: the caller refuses the edit instead of
/// writing a copy with holes in it, or one that gives a secret away.
pub(crate) fn detached_clone(
    node: &YamlNode,
    refs: &AnchorIndex<'_>,
    place: &DetachedPlace<'_>,
) -> Result<YamlNode, DetachRefusal> {
    let mut nodes_left = MAX_ALIAS_NODES;
    detached_clone_budgeted(node, refs, place, &mut nodes_left)
}

fn detached_clone_budgeted(
    node: &YamlNode,
    refs: &AnchorIndex<'_>,
    place: &DetachedPlace<'_>,
    nodes_left: &mut usize,
) -> Result<YamlNode, DetachRefusal> {
    crate::stack::guard(|| detached_clone_budgeted_inner(node, refs, place, nodes_left))
}

fn detached_clone_budgeted_inner(
    node: &YamlNode,
    refs: &AnchorIndex<'_>,
    place: &DetachedPlace<'_>,
    nodes_left: &mut usize,
) -> Result<YamlNode, DetachRefusal> {
    if let Some(source) = node.source() {
        if source.is_secret_or_env_var() {
            return detached_directive(node, source, place, nodes_left);
        }
        if let Some((name, file_id)) = merged_secret(source) {
            return Err(DetachRefusal::Secret {
                name: name.into(),
                file_id,
                merged: true,
            });
        }
    }

    // Every node copied, an alias hop included, is paid for. That bounds an
    // alias bomb, and a cycle (which the composer refuses) as well.
    spend(nodes_left)?;
    let mut copy = |node| detached_clone_budgeted(node, refs, place, nodes_left);
    let kind = match &node.kind {
        YamlNodeKind::Alias(_) => match refs.target(node) {
            Some(target) => {
                let mut copy = copy(target)?;
                copy.start_in_place_of(node);
                return Ok(copy);
            }
            None => YamlNodeKind::Null,
        },
        YamlNodeKind::Mapping(pairs) => YamlNodeKind::Mapping(
            pairs
                .iter()
                .map(|(k, v)| {
                    let mut key = copy(k)?;
                    // A collection copied in as a key starts at its `?`. The
                    // blank lines above its first entry stood below a key or
                    // a dash.
                    set_blank_above_first_entry(&mut key, BlankRun::default());
                    Ok((key, copy(v)?))
                })
                .collect::<Result<_, _>>()?,
        ),
        YamlNodeKind::Sequence(items) => {
            YamlNodeKind::Sequence(items.iter().map(copy).collect::<Result<_, _>>()?)
        }
        other => other.clone(),
    };
    let mut out = YamlNode::new(kind, node.span).with_tag_of(node);
    out.style = node.style;
    out.set_comments(node.to_comments());
    out.set_starts_below_introducer(node.starts_below_introducer());
    out.set_properties_below_introducer(node.properties_below_introducer());
    out.set_blank_below_introducer(node.blank_run_below_introducer());
    out.set_blanks_behind_introducer(node.blanks_behind_introducer().into());
    out.set_blanks_behind_properties(node.blanks_behind_properties().into());
    out.copy_flow_layout_of(node);
    // The copy is moved into the alias's file, so keys an edit created (all
    // at the default span) and keys merged from several included files (each
    // at its own file's offsets) can end up with the same span. A serial of
    // its own keeps every key of the copy apart.
    Ok(out.with_fresh_serial())
}

/// Pay for one node of a copy.
fn spend(nodes_left: &mut usize) -> Result<(), DetachRefusal> {
    *nodes_left = nodes_left
        .checked_sub(1)
        .ok_or(DetachRefusal::TooManyNodes)?;
    Ok(())
}

/// A copy of `node`, the value of the `!secret` or `!env_var` at the end of
/// `source`, that is written as that directive: one more use of it. The
/// content is copied as it is, edits included, since it stays in its own file.
fn detached_directive(
    node: &YamlNode,
    source: &IncludeSource,
    place: &DetachedPlace<'_>,
    nodes_left: &mut usize,
) -> Result<YamlNode, DetachRefusal> {
    let (directive, file_id) = last_directive(source, node.span.file_id);
    // Without an origin, the secret was missing at the load.
    let is_secret = directive.tag.resolved() == "!secret";
    if is_secret && !(place.reads_same_secret)(file_id, directive.secret()) {
        return Err(DetachRefusal::Secret {
            name: directive.target.clone(),
            file_id,
            merged: false,
        });
    }
    // A tag is read under the `%TAG` directives of the document it is
    // written in, so the copy spells it as its own document reads it.
    let Some(tag) = tag_written_under(&directive.tag, &place.handles) else {
        return Err(DetachRefusal::Tag {
            tag: directive.tag.resolved().into(),
            file_id,
        });
    };
    spend_on_all(node, nodes_left)?;

    let mut out = node.clone().with_fresh_serial();
    // The anchor is the one of the definition.
    out.set_anchor(None);

    let mut directive = directive.clone();
    directive.tag = tag;
    // The position is the one of the definition, so the copy is told from
    // the other uses of a secret by a number no other node has (see
    // `SecretUse::place`). The serial the node has now is one.
    directive.copy_id = out.serial();
    out.set_source(Some(Box::new(directive)));

    Ok(out)
}

/// `tag` as a document whose `%TAG` directives define `handles` writes it, so
/// it names there what it names where it was read: as it is written, where
/// that still reads the same, else in full (`!secret`), else through a handle
/// of that document (`!e!secret`). `None` where none of them does, as under
/// a `%TAG !` that gives `!` another meaning and no handle to write it with.
pub(crate) fn tag_written_under(tag: &NodeTag, handles: &TagHandles) -> Option<NodeTag> {
    let resolved = tag.resolved();
    // A tag under a handle that is not defined expands to itself, and cannot be
    // read at all.
    let is_defined =
        |written: &str| named_tag_handle(written).is_none_or(|handle| handles.contains_key(handle));
    let names_it = |written: &str| is_defined(written) && expand_tag(written, handles) == resolved;

    if names_it(tag.written()) {
        return Some(NodeTag::resolving(tag.written().to_owned(), handles));
    }
    // What a handle expands to can hold anything a tag ends at: a `,` or a
    // bracket, and for one in `!<...>` the first `>`.
    let is_read_whole = |written: &str| match written.strip_prefix("!<") {
        Some(rest) => rest
            .strip_suffix('>')
            .is_some_and(|uri| !uri.is_empty() && !uri.contains('>')),
        None => !has_flow_indicator(written),
    };

    // And it is no tag by itself.
    if resolved.starts_with('!') && is_read_whole(resolved) && names_it(resolved) {
        return Some(NodeTag::resolving(resolved.to_owned(), handles));
    }

    // The shortest spelling, and the first of those, so the pick does not
    // depend on the order of a hash map.
    handles
        .iter()
        .filter(|(handle, _)| handle.as_str() != "!")
        .filter_map(|(handle, prefix)| {
            let suffix = resolved.strip_prefix(prefix.as_str())?;
            let writable = !suffix.is_empty() && !suffix.contains('!');
            writable.then(|| format!("{handle}{suffix}"))
        })
        .filter(|written| is_read_whole(written) && names_it(written))
        .min_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
        .map(|written| NodeTag::resolving(written, handles))
}

/// The directive at the end of the include chain that starts at `source`,
/// written in the file `file_id`, and the file that last one is written in.
fn last_directive(source: &IncludeSource, file_id: u32) -> (&IncludeSource, u32) {
    let mut last = (source, file_id);
    while let Some(inner) = last.0.root_directive() {
        last = (inner, last.0.target_file().unwrap_or(last.1));
    }
    last
}

/// Pay for `node` and every node in it, as they are written.
fn spend_on_all(node: &YamlNode, nodes_left: &mut usize) -> Result<(), DetachRefusal> {
    // Grow the native stack on demand. See [`crate::stack`].
    crate::stack::guard(|| {
        spend(nodes_left)?;
        match &node.kind {
            YamlNodeKind::Mapping(pairs) => pairs.iter().try_for_each(|(key, value)| {
                spend_on_all(key, nodes_left)?;
                spend_on_all(value, nodes_left)
            }),
            YamlNodeKind::Sequence(items) => items
                .iter()
                .try_for_each(|item| spend_on_all(item, nodes_left)),
            _ => Ok(()),
        }
    })
}

/// The name and the file of the first `!secret` whose entries `source`, a
/// directory include, merged into its content: a file it read is only that
/// directive. The entries no longer show that they are a secret's.
fn merged_secret(source: &IncludeSource) -> Option<(&str, u32)> {
    let directory = source.content_source().directory()?;
    let mut documents = directory.members.iter().flat_map(|member| {
        member
            .documents
            .iter()
            .map(move |document| (member, document))
    });

    documents.find_map(|(member, document)| {
        let DocumentLayout::Merged { shell, entries } = &document.layout else {
            return None;
        };
        let source = shell.source().filter(|_| *entries > 0)?;
        let (directive, file_id) = last_directive(source, member.file_id);
        match directive.secret() {
            Some(_) => Some((&*directive.target, file_id)),
            None => crate::stack::guard(|| merged_secret(directive)),
        }
    })
}

/// One anchor definition's position among all definitions an [`AnchorIndex`]
/// found, in the order their content completes. Only meaningful for the index
/// (or [`AnchorMap`]) that handed it out.
pub(crate) type DefinitionId = usize;

/// The address a node is told apart by. Two live nodes never share one.
fn node_address(node: &YamlNode) -> *const YamlNode {
    node
}

/// Where an anchor name is in effect: one document of one file. A file a
/// directory include read can hold several documents, and anchors never reach
/// from one into the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AnchorScope {
    /// The `file_id` of the file.
    file_id: u32,
    /// The document's position among those the file holds.
    document: u32,
}

impl AnchorScope {
    /// The scope of the node written in the file `file_id`, inside a node in
    /// `outer`. Content stays in the document it is in, unless it comes from
    /// another file, whose own (first) document it is in.
    fn of_file(file_id: u32, outer: AnchorScope) -> Self {
        if file_id == outer.file_id {
            return outer;
        }
        Self {
            file_id,
            document: 0,
        }
    }

    /// The scope of a document root, or of content with nothing around it.
    fn root(node: &YamlNode) -> Self {
        Self {
            file_id: node.span.file_id,
            document: 0,
        }
    }
}

/// One step of a document-order walk over anchors and aliases. Each carries
/// the [`AnchorScope`] the node is written in.
enum AnchorEvent<'a> {
    /// An alias node, `*name`.
    Alias(&'a YamlNode, &'a str, AnchorScope),
    /// A node carrying `&name`, reported once all of its content has been
    /// walked. An alias inside the node therefore still means an earlier
    /// definition, as it does for the composer and the fast path
    /// (`a: &x 1` then `b: &x [*x]` makes `b` a list holding `1`).
    ///
    /// The scope is that of the `&name`, see [`anchor_file`].
    Defined(&'a YamlNode, &'a str, AnchorScope),
}

/// How many nesting levels the anchor walks descend between two stack checks.
/// One level is a small frame, so this many stay far inside the headroom a
/// check guarantees, while a walk (one runs on every `doc[key]`) skips the
/// check on almost every node.
const LEVELS_PER_STACK_CHECK: usize = 16;

/// Walk `node` in document order, a mapping key before its value, reporting
/// every alias and every completed anchor definition to `visit`. Complex keys
/// are walked too: an anchor defined inside one is still a definition.
///
/// `written_in` is the scope `node` is written in.
fn walk_anchor_events<'a, F>(
    node: &'a YamlNode,
    written_in: AnchorScope,
    visit: &mut F,
    depth: usize,
) where
    F: FnMut(AnchorEvent<'a>),
{
    match &node.kind {
        YamlNodeKind::Alias(name) => visit(AnchorEvent::Alias(
            node,
            name,
            AnchorScope::of_file(node.span.file_id, written_in),
        )),
        YamlNodeKind::Mapping(pairs) => with_stack_check(depth, || {
            let entry_scopes = EntryScopes::of(node, pairs.len(), written_in);
            for (position, (key, value)) in pairs.iter().enumerate() {
                let written_in = entry_scopes.get(position);
                walk_anchor_events(key, written_in, visit, depth + 1);
                walk_anchor_events(value, written_in, visit, depth + 1);
            }
        }),
        YamlNodeKind::Sequence(items) => with_stack_check(depth, || {
            let entry_scopes = EntryScopes::of(node, items.len(), written_in);
            for (position, item) in items.iter().enumerate() {
                walk_anchor_events(item, entry_scopes.get(position), visit, depth + 1);
            }
        }),
        _ => {}
    }
    if let Some(name) = node.anchor() {
        let scope = AnchorScope::of_file(anchor_file(node, written_in.file_id), written_in);
        visit(AnchorEvent::Defined(node, name, scope));
    }
}

/// The `file_id` of the file the anchor on `node` is written in, when `node`
/// is written in the file `written_in`.
///
/// That is the file of the node's span, except for a node an include
/// directive resolved to. Its span is that of its content, in the file the
/// directive read, but its anchor is the directive's (`a: &a !include
/// x.yaml`), in the file that holds the directive.
fn anchor_file(node: &YamlNode, written_in: u32) -> u32 {
    match node.source() {
        Some(_) => written_in,
        None => node.span.file_id,
    }
}

/// The definition each anchor name stands for at one place of the document
/// `root`, by the name: what an alias written there would refer to.
///
/// `trail` leads to that place, as the position of the entry to go into at
/// each level. `before` is where a new entry goes among those of the
/// collection the trail ends at, in front of the entry at that position.
/// Without it, the place is that of the last node of the trail itself.
///
/// The names are those defined before the place and in its scope, as for any
/// alias (see [`walk_bindings`]). So one on a node around the place is not
/// among them: it only stands for that node once all of it is written.
pub(crate) fn definitions_before<'a>(
    root: &'a YamlNode,
    trail: &[usize],
    before: Option<usize>,
) -> HashMap<&'a str, &'a YamlNode> {
    let mut defined: HashMap<(AnchorScope, &str), &YamlNode> = HashMap::new();
    let mut visit = |event: AnchorEvent<'a>| {
        if let AnchorEvent::Defined(node, name, scope) = event {
            defined.insert((scope, name), node);
        }
    };

    let mut holder = root;
    let mut scope = AnchorScope::root(root);
    let levels = trail
        .iter()
        .map(|&position| (position, true))
        .chain(before.map(|position| (position, false)));
    for (position, goes_in) in levels {
        let entries = match &holder.kind {
            YamlNodeKind::Mapping(pairs) => pairs.len(),
            YamlNodeKind::Sequence(items) => items.len(),
            _ => break,
        };
        let entry_scopes = EntryScopes::of(holder, entries, scope);
        let around = AnchorScope::of_file(holder.content_file_id(), scope);

        match &holder.kind {
            YamlNodeKind::Mapping(pairs) => {
                for (index, (key, value)) in pairs.iter().enumerate().take(position) {
                    walk_anchor_events(key, entry_scopes.get(index), &mut visit, 0);
                    walk_anchor_events(value, entry_scopes.get(index), &mut visit, 0);
                }
                if let Some((key, value)) = pairs.get(position).filter(|_| goes_in) {
                    walk_anchor_events(key, entry_scopes.get(position), &mut visit, 0);
                    holder = value;
                }
            }
            YamlNodeKind::Sequence(items) => {
                for (index, item) in items.iter().enumerate().take(position) {
                    walk_anchor_events(item, entry_scopes.get(index), &mut visit, 0);
                }
                if let Some(item) = items.get(position).filter(|_| goes_in) {
                    holder = item;
                }
            }
            _ => {}
        }

        // A new entry is written where the collection is, also between the
        // ones a directory include read from files of their own.
        scope = if goes_in && position < entries {
            entry_scopes.get(position)
        } else {
            around
        };
    }

    defined
        .into_iter()
        .filter(|((defined_in, _), _)| *defined_in == scope)
        .map(|((_, name), node)| (name, node))
        .collect()
}

/// Where a node with an anchor is written.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DefinitionPlace {
    /// The file its anchor is written in. For the content of an include
    /// directive, that is the file that holds the directive.
    pub file_id: u32,
    /// Whether it is an item of a sequence.
    pub is_item: bool,
}

/// Where each node with an anchor in the document `root` is written, by the
/// address of the node.
pub(crate) fn definition_places(root: &YamlNode) -> HashMap<usize, DefinitionPlace> {
    fn anchored_items(node: &YamlNode, places: &mut HashMap<usize, DefinitionPlace>) {
        // Grow the native stack on demand. See [`crate::stack`].
        crate::stack::guard(|| match &node.kind {
            YamlNodeKind::Mapping(pairs) => {
                for (key, value) in pairs {
                    anchored_items(key, places);
                    anchored_items(value, places);
                }
            }
            YamlNodeKind::Sequence(items) => {
                for item in items {
                    if let Some(place) = places.get_mut(&node_address(item).addr()) {
                        place.is_item = true;
                    }
                    anchored_items(item, places);
                }
            }
            _ => {}
        });
    }

    let mut places = HashMap::new();
    walk_anchor_events(
        root,
        AnchorScope::root(root),
        &mut |event| {
            if let AnchorEvent::Defined(node, _, scope) = event {
                let place = DefinitionPlace {
                    file_id: scope.file_id,
                    is_item: false,
                };
                places.insert(node_address(node).addr(), place);
            }
        },
        0,
    );
    if !places.is_empty() {
        anchored_items(root, &mut places);
    }
    places
}

/// Which definition an alias refers to, in terms that hold across an edit.
///
/// A guard walks the tree before an edit and again after it, and the delete
/// guard walks a clone for the first, so a definition cannot be told apart by
/// its address. It is told apart by its place among the definitions the edit
/// leaves alone instead: that place is the same on both sides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Binding {
    /// No definition of the alias's name comes before it in its scope.
    Dangling,
    /// A definition the edit touches: one it removes, or the node whose
    /// anchor it changes.
    Edited,
    /// The definition at this position, in the order the walk completes
    /// them, among those the edit leaves alone.
    Kept(usize),
}

/// An alias an edit would make refer to another definition than it does now,
/// as [`first_rebound_alias`] reports it.
#[derive(Debug)]
pub(crate) struct ReboundAlias {
    /// The anchor name the alias uses.
    pub(crate) name: String,
    /// Where the alias is written.
    pub(crate) span: Span,
    /// What the alias refers to before the edit.
    pub(crate) before: Binding,
    /// What it would refer to after it.
    pub(crate) after: Binding,
}

/// Walk the document `root` in document order and report every alias with
/// what it refers to. The nodes in `edited` are the part of the tree an edit
/// touches: an alias among them is not reported (it goes, or it is new), and
/// a definition among them is [`Binding::Edited`].
///
/// An alias resolves only to an anchor written before it, so the walk goes in
/// document order. An anchor only names its node once the node's content is
/// complete, so an alias inside it (`&v [*v]`) needs an earlier `&v`. And an
/// alias resolves only to an anchor in its own scope: a same-named anchor in
/// another file, or in another document of its file, is not what it means.
fn walk_bindings<'a>(
    root: &'a YamlNode,
    edited: &HashSet<*const YamlNode>,
    visit: &mut impl FnMut(&'a YamlNode, &'a str, Binding),
) {
    let mut kept = 0;
    let mut in_effect: HashMap<(AnchorScope, &str), Binding> = HashMap::new();
    walk_anchor_events(
        root,
        AnchorScope::root(root),
        &mut |event| match event {
            AnchorEvent::Defined(node, name, scope) => {
                let binding = if edited.contains(&node_address(node)) {
                    Binding::Edited
                } else {
                    kept += 1;
                    Binding::Kept(kept - 1)
                };
                in_effect.insert((scope, name), binding);
            }
            AnchorEvent::Alias(node, name, scope) => {
                if edited.contains(&node_address(node)) {
                    return;
                }

                let binding = in_effect
                    .get(&(scope, name))
                    .copied()
                    .unwrap_or(Binding::Dangling);
                visit(node, name, binding);
            }
        },
        0,
    );
}

/// What each alias of the document `root` refers to, in document order,
/// leaving out the aliases in `edited` (see [`walk_bindings`]). A guard takes
/// this before an edit and hands it to [`first_rebound_alias`] after it.
pub(crate) fn alias_bindings(root: &YamlNode, edited: &HashSet<*const YamlNode>) -> Vec<Binding> {
    let mut bindings = Vec::new();
    walk_bindings(root, edited, &mut |_, _, binding| bindings.push(binding));
    bindings
}

/// [`alias_bindings`], and whether some alias in it is written `*name`. The
/// anchor setter takes both in one walk: a new name can only take over the
/// aliases written with it, so without any it has nothing more to check.
pub(crate) fn alias_bindings_and_use_of(
    root: &YamlNode,
    edited: &HashSet<*const YamlNode>,
    name: &str,
) -> (Vec<Binding>, bool) {
    let mut bindings = Vec::new();
    let mut used = false;
    walk_bindings(root, edited, &mut |_, alias_name, binding| {
        used |= alias_name == name;
        bindings.push(binding);
    });
    (bindings, used)
}

/// The first alias of the document `root`, in document order, that refers to
/// another definition than it did in `before`, which [`alias_bindings`] took
/// before the edit. `edited` is what the edit touched, as the tree now is.
///
/// An alias means the nearest definition of its name before it. So an edit
/// that removes or renames a definition does not only orphan an alias: when
/// an earlier definition of that name exists, the alias silently falls back
/// to it and reads another value. And a new definition placed between an
/// alias and the one it means takes the alias over. Both count here.
///
/// An alias that already dangled is left alone, whatever it does now: an
/// unrelated edit must not be blamed for it, and one that gives it an anchor
/// mends it. Loading rejects an unknown alias, so only content that arrived
/// some other way can hold one.
///
/// The first one in document order, so a refusal names the same alias every
/// time, whatever order a hash map would visit them in.
pub(crate) fn first_rebound_alias(
    root: &YamlNode,
    edited: &HashSet<*const YamlNode>,
    before: &[Binding],
) -> Option<ReboundAlias> {
    // The edit leaves every other alias where it was, so the aliases of the
    // two walks pair up one to one, in order.
    let mut position = 0;
    let mut rebound = None;
    walk_bindings(root, edited, &mut |node, name, after| {
        let was = before.get(position).copied();
        position += 1;
        if rebound.is_some() {
            return;
        }

        match was {
            None | Some(Binding::Dangling) => {}
            Some(was) if was == after => {}
            Some(was) => {
                rebound = Some(ReboundAlias {
                    name: name.to_owned(),
                    span: node.span,
                    before: was,
                    after,
                });
            }
        }
    });
    debug_assert_eq!(
        position,
        before.len(),
        "an edit must leave the other aliases"
    );
    rebound
}

/// Whether the alias node `alias` in the document `root` resolves: an anchor
/// of its name is defined before it, in its own scope. Unlike the
/// [`AnchorIndex`] shortcut for a name defined once, this goes by document
/// order, so an alias inside the very node it names does not resolve.
pub(crate) fn alias_resolves(root: &YamlNode, alias: &YamlNode) -> bool {
    let target = node_address(alias);
    let mut defined: HashSet<(AnchorScope, &str)> = HashSet::new();
    let mut resolves = false;
    walk_anchor_events(
        root,
        AnchorScope::root(root),
        &mut |event| match event {
            AnchorEvent::Defined(_, name, scope) => {
                defined.insert((scope, name));
            }
            AnchorEvent::Alias(node, name, scope) => {
                if node_address(node) == target {
                    resolves = defined.contains(&(scope, name));
                }
            }
        },
        0,
    );
    resolves
}

/// Add every alias node in `node`, and every node in it carrying an anchor,
/// itself included, to `nodes`: the part of the tree an edit touches when it
/// removes or replaces `node` (see [`walk_bindings`]).
pub(crate) fn collect_edited_nodes(node: &YamlNode, nodes: &mut HashSet<*const YamlNode>) {
    crate::stack::guard(|| {
        if node.anchor().is_some() || matches!(node.kind, YamlNodeKind::Alias(_)) {
            nodes.insert(node_address(node));
        }

        match &node.kind {
            YamlNodeKind::Mapping(pairs) => {
                for (key, value) in pairs {
                    collect_edited_nodes(key, nodes);
                    collect_edited_nodes(value, nodes);
                }
            }
            YamlNodeKind::Sequence(items) => {
                for item in items {
                    collect_edited_nodes(item, nodes);
                }
            }
            _ => {}
        }
    });
}

/// The `file_id` of the file the entry at `position` of the collection
/// `container` is written in. An entry not (or no longer) lining up with the
/// files a directory include read is written where the collection is.
pub(crate) fn entry_file(container: &YamlNode, position: usize) -> u32 {
    let entries = match &container.kind {
        YamlNodeKind::Mapping(pairs) => pairs.len(),
        YamlNodeKind::Sequence(items) => items.len(),
        _ => return container.content_file_id(),
    };
    if position >= entries {
        return container.content_file_id();
    }
    EntryScopes::of(container, entries, AnchorScope::root(container))
        .get(position)
        .file_id
}

/// Which scope each entry of a collection is written in.
enum EntryScopes {
    /// All of them are written where the collection's content is.
    One(AnchorScope),
    /// The collection is the content of a directory include, so its entries
    /// come from the files, and the documents of those, the directory read:
    /// by position, the scope each one is written in.
    Each(Vec<AnchorScope>),
}

impl EntryScopes {
    /// The scopes the `entries` entries of the collection `node`, written in
    /// `written_in`, are written in.
    ///
    /// Content an edit left no longer lining up with a directory's files
    /// (the whole replaced) cannot be written back to them anyway. Its
    /// entries then read as written where the directive is, which is all the
    /// content's own span says. So does an entry an edit added to the
    /// content: the entries the files hold keep their own scopes around it.
    fn of(node: &YamlNode, entries: usize, written_in: AnchorScope) -> Self {
        let around_scope = AnchorScope::of_file(node.content_file_id(), written_in);
        let around = Self::One(around_scope);
        let directory = node
            .source()
            .and_then(|source| source.content_source().directory())
            .filter(|directory| directory.lines_up_with(node));
        let Some(directory) = directory else {
            return around;
        };

        let mut in_files = Vec::with_capacity(entries);
        directory_entry_scopes(directory, &mut in_files);
        if in_files.len() != directory.entry_count() {
            return around;
        }
        let added: Vec<bool> = match &node.kind {
            YamlNodeKind::Mapping(pairs) => pairs.iter().map(|(key, _)| key.is_added()).collect(),
            YamlNodeKind::Sequence(items) => items.iter().map(YamlNode::is_added).collect(),
            _ => return around,
        };
        let mut in_files = in_files.into_iter();
        let scopes = added.into_iter().map(|added| {
            if added {
                Some(around_scope)
            } else {
                in_files.next()
            }
        });
        let scopes: Vec<AnchorScope> = scopes.collect::<Option<_>>().unwrap_or_default();
        if scopes.len() != entries {
            return around;
        }
        Self::Each(scopes)
    }

    /// The scope the entry at `position` is written in.
    fn get(&self, position: usize) -> AnchorScope {
        match self {
            Self::One(scope) => *scope,
            Self::Each(scopes) => scopes[position],
        }
    }
}

/// Push the scope each entry of `directory`'s content is written in, in entry
/// order. A member's entries are written in the member file, in the document
/// they come from, unless that document's root is a directive whose entries
/// were merged in: they are then written in the file at the end of that
/// directive's chain, or, when that is a directory, in its members in turn.
fn directory_entry_scopes(directory: &IncludedDirectory, scopes: &mut Vec<AnchorScope>) {
    for member in &directory.members {
        for (document, member_document) in (0..).zip(&member.documents) {
            let count = member_document.layout.entry_count();
            let directive = match &member_document.layout {
                DocumentLayout::Merged { shell, .. } => shell.source(),
                DocumentLayout::Whole | DocumentLayout::Removed => None,
            };
            let content = directive.map(IncludeSource::content_source);

            if let Some(nested) = content.and_then(|source| source.directory()) {
                directory_entry_scopes(nested, scopes);
                continue;
            }
            let scope = match content.and_then(IncludeSource::target_file) {
                Some(file_id) => AnchorScope {
                    file_id,
                    document: 0,
                },
                None => AnchorScope {
                    file_id: member.file_id,
                    document,
                },
            };
            scopes.extend(std::iter::repeat_n(scope, count));
        }
    }
}

/// Whether `node`, a collection, is the content of a directory include that
/// read more than one document from a file. Its entries then share a file but
/// not a scope, which a node's span alone cannot tell apart.
fn reads_documents_sharing_a_file(node: &YamlNode) -> bool {
    node.source()
        .and_then(|source| source.content_source().directory())
        .is_some_and(directory_reads_documents_sharing_a_file)
}

/// Whether `directory`, or a directory one of its members merged in through a
/// directive, read more than one document from a file. A merged directive's
/// own directory lives only in the layout shell it left behind, not on a node
/// of the tree, so it has to be looked for here.
fn directory_reads_documents_sharing_a_file(directory: &IncludedDirectory) -> bool {
    directory.members.iter().any(|member| {
        if member.documents.len() > 1 {
            return true;
        }

        member.documents.iter().any(|member_document| {
            let DocumentLayout::Merged { shell, .. } = &member_document.layout else {
                return false;
            };
            shell
                .source()
                .and_then(|source| source.content_source().directory())
                .is_some_and(directory_reads_documents_sharing_a_file)
        })
    })
}

/// Collect every anchored node under `node`, each once its content has been
/// walked: the order [`walk_anchor_events`] reports definitions in.
///
/// This is the whole cost of an [`AnchorIndex`] for a document that defines
/// every name once, and it runs again for the first read after every edit. So
/// it is a plain walk of its own, without the event callback the ordering walk needs, and it is
/// inlined so that a scalar, which is most nodes, costs no call.
#[inline]
fn collect_definitions<'a>(node: &'a YamlNode, definitions: &mut Definitions<'a>, depth: usize) {
    if matches!(
        node.kind,
        YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_)
    ) {
        collect_definitions_in(node, definitions, depth);
    }
    if node.anchor().is_some() {
        definitions.nodes.push(node);
    }
}

/// What [`collect_definitions`] finds.
#[derive(Default)]
struct Definitions<'a> {
    /// Every anchored node, in the order the walk completes them.
    nodes: Vec<&'a YamlNode>,
    /// Whether some included file put more than one document into the tree.
    /// See [`reads_documents_sharing_a_file`].
    documents_share_a_file: bool,
}

/// Collect the definitions among the children of the collection `node`.
fn collect_definitions_in<'a>(node: &'a YamlNode, definitions: &mut Definitions<'a>, depth: usize) {
    // Only a collection can be what a directory include read, so a scalar,
    // which is most nodes, never pays for this look.
    if node.source().is_some() && reads_documents_sharing_a_file(node) {
        definitions.documents_share_a_file = true;
    }

    with_stack_check(depth, || match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            for (key, value) in pairs {
                collect_definitions(key, definitions, depth + 1);
                collect_definitions(value, definitions, depth + 1);
            }
        }
        YamlNodeKind::Sequence(items) => {
            for item in items {
                collect_definitions(item, definitions, depth + 1);
            }
        }
        _ => {}
    });
}

/// Run `descend`, the walk into one collection's children at nesting level
/// `depth`, checking the stack on every [`LEVELS_PER_STACK_CHECK`]th level.
#[inline]
fn with_stack_check(depth: usize, descend: impl FnOnce()) {
    // Recurses once per nesting level over attacker-controlled depth.
    if depth.is_multiple_of(LEVELS_PER_STACK_CHECK) {
        crate::stack::guard(descend);
    } else {
        descend();
    }
}

/// Which anchor definition each alias in a set of document roots refers to.
///
/// An alias means the nearest definition of its name before it in document
/// order, in the [`AnchorScope`] the alias is written in: its document of its
/// file. Most documents define every name once, and then the name and the
/// file decide; a name lookup and one compare is all that common case costs.
/// Only when the file alone does not decide does the index walk the roots a
/// second time, recording for each alias of such a name the definition in
/// effect where it stands. That is a name defined again, one defined on an
/// include directive (whose anchor is written in a file only the walk knows),
/// and every name once an included file holds more than one document. Anchors
/// never reach across a document boundary, so that walk starts afresh at
/// every root.
///
/// Nodes are told apart by address. The index borrows the tree for `'a`, so
/// the tree cannot change or move while the index lives, and every recorded
/// address keeps naming the node it was taken from.
#[derive(Default)]
pub(crate) struct AnchorIndex<'a> {
    /// Every anchored node, by [`DefinitionId`].
    definitions: Vec<&'a YamlNode>,
    /// Names defined exactly once, to that definition and the `file_id` of
    /// the file it is written in.
    unique: HashMap<&'a str, (DefinitionId, u32)>,
    /// Names the ordering walk resolves: those defined more than once, those
    /// defined on an include directive, and all of them when an included file
    /// holds more than one document.
    redefined: HashSet<&'a str>,
    /// Each alias of a redefined name, by address, to the definition it refers
    /// to.
    alias_targets: HashMap<usize, DefinitionId>,
    /// Each node defining a redefined name, by address, to its own definition.
    redefinitions: HashMap<usize, DefinitionId>,
}

impl<'a> AnchorIndex<'a> {
    /// Index every anchor definition and alias in `roots`.
    pub(crate) fn build(roots: &'a [YamlNode]) -> Self {
        let mut definitions = Definitions::default();
        for root in roots {
            collect_definitions(root, &mut definitions, 0);
        }
        let mut index = AnchorIndex {
            definitions: definitions.nodes,
            ..AnchorIndex::default()
        };
        for (id, definition) in index.definitions.iter().enumerate() {
            let name = definition.anchor().unwrap_or_default();
            let file_id = definition.span.file_id;
            // The anchor on a directive is written in the file holding the
            // directive, not in the one its span is from (see
            // [`anchor_file`]). Only the walk knows which file that is.
            let defined_again = index.unique.insert(name, (id, file_id)).is_some();
            if defined_again || definition.source().is_some() || definitions.documents_share_a_file
            {
                index.redefined.insert(name);
            }
        }

        if !index.redefined.is_empty() {
            let redefined = &index.redefined;
            index.unique.retain(|name, _| !redefined.contains(name));
            index.resolve_redefined(roots);
        }
        index
    }

    /// Record, for every alias of a redefined name, the definition it refers
    /// to. Walks in the same order as [`collect_definitions`], so counting the
    /// definitions again reproduces their ids.
    ///
    /// An `!include` grafts another file's nodes into the tree, and an anchor
    /// belongs to the document of the file it is written in. So the
    /// definition in effect is kept per [`AnchorScope`]: an included file that
    /// reuses a name neither takes over the including file's aliases nor sees
    /// its definitions, and neither does a later document of a file a
    /// directory include read.
    fn resolve_redefined(&mut self, roots: &'a [YamlNode]) {
        let mut next_id: DefinitionId = 0;
        for root in roots {
            let mut in_effect: HashMap<(AnchorScope, &str), DefinitionId> = HashMap::new();
            walk_anchor_events(
                root,
                AnchorScope::root(root),
                &mut |event| match event {
                    AnchorEvent::Defined(node, name, scope) => {
                        if self.redefined.contains(name) {
                            self.redefinitions
                                .insert(node_address(node).addr(), next_id);
                            in_effect.insert((scope, name), next_id);
                        }
                        next_id += 1;
                    }
                    AnchorEvent::Alias(node, name, scope) => {
                        if let Some(&id) = in_effect.get(&(scope, name)) {
                            self.alias_targets.insert(node_address(node).addr(), id);
                        }
                    }
                },
                0,
            );
        }
    }

    /// The definition the alias node `alias` refers to, or `None` when it is
    /// not an alias or no definition of its name precedes it in its scope.
    pub(crate) fn resolve(&self, alias: &YamlNode) -> Option<DefinitionId> {
        let YamlNodeKind::Alias(name) = &alias.kind else {
            return None;
        };
        if let Some(&(id, file_id)) = self.unique.get(name.as_str()) {
            // The only definition of the name, written in another file, is
            // as good as none: anchors are scoped to the file.
            return (alias.span.file_id == file_id).then_some(id);
        }
        self.alias_targets.get(&node_address(alias).addr()).copied()
    }

    /// The definition `node` itself is, when it carries an anchor. A clone of
    /// a definition counts for a name defined once (it holds the same value),
    /// but not for a redefined one, where only the original node is known.
    pub(crate) fn definition_of(&self, node: &YamlNode) -> Option<DefinitionId> {
        let name = node.anchor()?;
        if let Some(&(id, _)) = self.unique.get(name) {
            return Some(id);
        }
        self.redefinitions.get(&node_address(node).addr()).copied()
    }

    /// The defining node the alias node `alias` refers to.
    pub(crate) fn target(&self, alias: &YamlNode) -> Option<&'a YamlNode> {
        self.resolve(alias).map(|id| self.definitions[id])
    }

    /// Whether the ordering walk resolves `name`: it is defined more than once
    /// in the indexed roots, or on an include directive, or an included file
    /// holds more than one document.
    #[cfg(test)]
    fn is_redefined(&self, name: &str) -> bool {
        self.redefined.contains(name)
    }
}

/// The anchors of a document, indexed only once a read needs them. The
/// AST-to-Python conversions resolve `*alias` nodes against it, so an alias
/// reads as the value of the nearest `&anchor` before it.
///
/// A map lives for one read (one `doc[key]`, one `to_dict`, one `.value`).
/// Most reads never meet an anchor or an alias, so the [`AnchorIndex`] is
/// built the first time one turns up. A read of a [`DocumentTree`] shares the
/// index with the reads after it, until the next edit.
///
/// An alias is never expanded into a copy of its definition. A conversion
/// converts the definition as it is written, once, and every alias of it
/// shares that object (see `node_to_python_cached`). So an alias bomb costs a
/// read one object per definition, and a read of part of a document gives
/// exactly what the same part of `to_dict()` gives.
///
/// What the read hands out is still the data with every alias written out,
/// and anything that encodes it (`dumps()`, `to_json()`) goes through all of
/// it. So the map holds the read to the fast path's own bound twice over:
/// every alias the read meets is charged what it expands to, as the decoder
/// charges it (see [`charge_alias`](Self::charge_alias)), and what a read
/// does copy out of what aliases repeat (the entries of a `<<` merge, a
/// collection key) is charged as well (see
/// [`spend_on_copies`](Self::spend_on_copies)). So a document `loads()`
/// refuses as an alias bomb is refused by every read of it as data, while the
/// document itself still loads and writes back as it is.
#[derive(Default)]
pub struct AnchorMap<'a> {
    /// The document roots the anchors are looked up in.
    roots: &'a [YamlNode],
    /// The paths of the files the roots were read from, by `file_id`, to name
    /// the one an error of this read is in.
    files: &'a [PathBuf],
    /// The tree that keeps the index of `roots`, and which of its documents
    /// `roots` is. `None` for roots outside one, which this map indexes itself.
    kept_by: Option<(&'a DocumentTree, usize)>,
    /// The index of `roots`, built on first use.
    indexed: OnceCell<Arc<AnchorIndex<'a>>>,
    /// The definitions a conversion is inside of right now. A definition
    /// that holds an alias of itself would be converted forever; the
    /// composer and `make_alias` refuse one, and this makes sure.
    converting: RefCell<HashSet<DefinitionId>>,
    /// Each definition measured so far.
    expansions: RefCell<HashMap<DefinitionId, Expansion>>,
    /// What this read may still copy of what aliases repeat. A read copies
    /// what `loads()` copies too, so it is held to the fast path's bound,
    /// and a document `loads()` takes is never refused here.
    copies_left: CopiesLeft,
    /// The nodes the aliases this read met expand to, so far. Kept apart from
    /// `copies_left`, so it counts exactly what the decoder counts.
    aliases_expanded: Cell<usize>,
}

/// What a node measures with every alias in it written out (see
/// [`AnchorMap::expanded_size`] and [`AnchorMap::expanded_height`]).
#[derive(Clone, Copy)]
struct Expansion {
    size: usize,
    height: usize,
}

impl Expansion {
    /// A definition that holds an alias of itself.
    const ENDLESS: Self = Self {
        size: usize::MAX,
        height: usize::MAX,
    };

    /// A node that holds nothing, counted as `size` nodes.
    fn leaf(size: usize) -> Self {
        Self { size, height: 1 }
    }

    /// This collection, with `child` in it as well.
    fn holding(self, child: Self) -> Self {
        Self {
            size: self.size.saturating_add(child.size),
            height: self.height.max(child.height.saturating_add(1)),
        }
    }
}

/// The nodes the copies of one read may still hold, starting at the fast
/// path's [`MAX_NODES`](crate::limits::MAX_NODES).
struct CopiesLeft(Cell<usize>);

impl Default for CopiesLeft {
    fn default() -> Self {
        Self(Cell::new(crate::limits::MAX_NODES))
    }
}

impl<'a> AnchorMap<'a> {
    /// A map with no anchors, for converting a node outside any document.
    pub fn empty() -> Self {
        Self::default()
    }

    /// This map, for nodes read from `files`, the paths by `file_id`.
    pub(crate) fn with_files(self, files: &'a [PathBuf]) -> Self {
        Self { files, ..self }
    }

    /// This map, for a read of a tree where repeated includes already used
    /// `nodes` of the budget the aliases are charged to.
    pub(crate) fn with_expanded(self, nodes: usize) -> Self {
        self.aliases_expanded.set(nodes);
        self
    }

    /// The paths of the files the nodes were read from, by `file_id`.
    pub(crate) fn files(&self) -> &'a [PathBuf] {
        self.files
    }

    /// The anchors of the document at `document` of `tree`, with the index the
    /// tree keeps of them.
    pub(crate) fn of_document(tree: &'a DocumentTree, document: usize) -> Self {
        Self {
            roots: &tree[document..=document],
            kept_by: Some((tree, document)),
            ..Self::default()
        }
    }

    /// The index, built the first time it is needed.
    fn index(&self) -> &AnchorIndex<'a> {
        self.indexed.get_or_init(|| match self.kept_by {
            Some((tree, document)) => tree.anchor_index(document),
            None => Arc::new(AnchorIndex::build(self.roots)),
        })
    }

    /// The definition the alias node `alias` refers to.
    pub(crate) fn definition_id(&self, alias: &YamlNode) -> Option<DefinitionId> {
        if !matches!(alias.kind, YamlNodeKind::Alias(_)) {
            return None;
        }

        self.index().resolve(alias)
    }

    /// The definition `node` itself is, when it is one of the document's
    /// anchored nodes.
    pub(crate) fn definition_of(&self, node: &YamlNode) -> Option<DefinitionId> {
        // Every node of a conversion is asked, and most carry no anchor: those
        // never need the index.
        node.anchor()?;
        self.index().definition_of(node)
    }

    /// The anchored node the alias node `alias` refers to, as it is written
    /// in the document.
    pub(crate) fn definition(&self, alias: &YamlNode) -> Option<&'a YamlNode> {
        self.index().target(alias)
    }

    /// Run `convert` for `definition`, unless a conversion of it is already
    /// under way further up: `None` then, as the definition holds an alias of
    /// itself.
    pub(crate) fn converting<R>(
        &self,
        definition: DefinitionId,
        convert: impl FnOnce() -> R,
    ) -> Option<R> {
        if !self.converting.borrow_mut().insert(definition) {
            return None;
        }

        let converted = convert();
        self.converting.borrow_mut().remove(&definition);
        Some(converted)
    }

    /// The nodes a copy of `node` holds with every alias in it written out,
    /// as the fast path's decoder counts a copy: a node that value tree wraps
    /// in a tag (a custom tag, or a merge key) counts once more, as the
    /// composer's data rules count it too. Each definition is measured once,
    /// so this takes time linear in the document, however often its aliases
    /// repeat a definition. Saturates, and a definition holding an alias of
    /// itself counts as `usize::MAX`.
    pub(crate) fn expanded_size(&self, node: &YamlNode) -> usize {
        self.expansion(node).size
    }

    /// The levels `node` nests with every alias in it written out, itself
    /// included: 1 for a scalar or an empty collection. An alias and a tag are
    /// no level of their own. Measured as [`expanded_size`](Self::expanded_size)
    /// is.
    pub(crate) fn expanded_height(&self, node: &YamlNode) -> usize {
        self.expansion(node).height
    }

    fn expansion(&self, node: &YamlNode) -> Expansion {
        // A definition met in place is measured once too: an alias of an
        // outer definition walks through the inner ones, and aliases of each
        // of those would otherwise walk them all over again. Only the
        // indexed node itself counts, not a clone of it outside the tree.
        if let Some(definition) = self.definition_of(node) {
            if std::ptr::eq(self.index().definitions[definition], node) {
                return self.definition_expansion(definition);
            }
        }

        self.measure(node)
    }

    /// [`expansion`](Self::expansion) of `node` itself, with what it holds
    /// measured through the memo.
    fn measure(&self, node: &YamlNode) -> Expansion {
        // Nests as deep as the input does, or deeper through aliases.
        crate::stack::guard(|| {
            let own =
                1 + usize::from(
                    node.resolved_tag()
                        .is_some_and(crate::decode::is_custom_tag),
                ) + usize::from(crate::roundtrip::value::is_written_merge_key(node));
            match &node.kind {
                YamlNodeKind::Alias(_) => match self.definition_id(node) {
                    Some(definition) => self.definition_expansion(definition),
                    None => Expansion::leaf(1),
                },
                YamlNodeKind::Sequence(items) => {
                    items.iter().fold(Expansion::leaf(own), |expansion, item| {
                        expansion.holding(self.expansion(item))
                    })
                }
                YamlNodeKind::Mapping(pairs) => {
                    pairs
                        .iter()
                        .fold(Expansion::leaf(own), |expansion, (key, value)| {
                            expansion
                                .holding(self.expansion(key))
                                .holding(self.expansion(value))
                        })
                }
                YamlNodeKind::Scalar(..) | YamlNodeKind::Null => Expansion::leaf(own),
            }
        })
    }

    /// The [`expansion`](Self::expansion) of `definition`.
    fn definition_expansion(&self, definition: DefinitionId) -> Expansion {
        if let Some(&expansion) = self.expansions.borrow().get(&definition) {
            return expansion;
        }

        // Recorded as past every budget while it is measured, so an alias of
        // itself inside it reads that instead of measuring forever.
        self.expansions
            .borrow_mut()
            .insert(definition, Expansion::ENDLESS);
        let expansion = self.measure(self.index().definitions[definition]);
        self.expansions.borrow_mut().insert(definition, expansion);
        expansion
    }

    /// Take `nodes` from the budget the copies of this read draw from, for a
    /// read that copies out what aliases repeat (the entries of a `<<` merge,
    /// a collection key). `false` once the budget is used up.
    pub(crate) fn spend_on_copies(&self, nodes: usize) -> bool {
        let left = self.copies_left.0.get();
        match left.checked_sub(nodes) {
            Some(left) => {
                self.copies_left.0.set(left);
                true
            }
            None => {
                self.copies_left.0.set(0);
                false
            }
        }
    }

    /// Charge the alias node `alias` what it expands to, as the fast path's
    /// decoder charges each alias it reads: saturating, against one count for
    /// the whole read. `false` once the read's aliases expand past
    /// [`MAX_NODES`](crate::limits::MAX_NODES), and the read must refuse the
    /// document instead of handing out data that size. Measured, never
    /// expanded (see [`expanded_size`](Self::expanded_size)).
    pub(crate) fn charge_alias(&self, alias: &YamlNode) -> bool {
        self.charge_expansion(self.expanded_size(alias))
    }

    /// Charge `nodes` that aliases bring into the read to the count
    /// [`charge_alias`](Self::charge_alias) keeps, for a read that meets what
    /// an alias repeats without meeting the alias node itself: a collection
    /// key, measured whole before it is built, or a node a merge list holds
    /// more than once. `false` once the count is past the budget.
    pub(crate) fn charge_expansion(&self, nodes: usize) -> bool {
        let expanded = self.aliases_expanded.get().saturating_add(nodes);
        self.aliases_expanded.set(expanded);
        expanded <= crate::limits::MAX_NODES
    }

    /// Start another read with this map: it gets the whole budget again.
    pub(crate) fn start_read(&self) {
        self.copies_left.0.set(crate::limits::MAX_NODES);
        self.aliases_expanded.set(0);
    }

    /// Start this map's count where the map of an earlier document of the
    /// same read left off. Anchors end with their document, the budget does
    /// not: a read of a whole stream is one read, as the decoder counts it.
    pub(crate) fn continue_budget_of(&self, earlier: &AnchorMap<'_>) {
        self.aliases_expanded.set(earlier.aliases_expanded.get());
    }

    /// Whether the map has built its index yet.
    #[cfg(test)]
    fn is_indexed(&self) -> bool {
        self.indexed.get().is_some()
    }
}

/// The anchors of `nodes`, so `*alias` access resolves to the value it refers
/// to (instead of `None`). Nothing is indexed yet: see [`AnchorMap`].
pub fn build_anchor_map(nodes: &[YamlNode]) -> AnchorMap<'_> {
    AnchorMap {
        roots: nodes,
        ..AnchorMap::default()
    }
}

/// Clone `node` with every alias replaced by an expansion of the definition it
/// refers to, the one `target` finds for it (an alias it finds none for reads
/// as null). Every node made, an alias hop included, is taken from
/// `nodes_left`: `None` once it runs out, and the caller refuses the copy
/// instead of using one with holes in it.
pub(crate) fn expand_aliases<'r>(
    node: &YamlNode,
    target: &impl Fn(&YamlNode) -> Option<&'r YamlNode>,
    nodes_left: &mut usize,
) -> Option<YamlNode> {
    crate::stack::guard(|| expand_aliases_inner(node, target, nodes_left))
}

fn expand_aliases_inner<'r>(
    node: &YamlNode,
    target: &impl Fn(&YamlNode) -> Option<&'r YamlNode>,
    nodes_left: &mut usize,
) -> Option<YamlNode> {
    *nodes_left = nodes_left.checked_sub(1)?;
    match &node.kind {
        YamlNodeKind::Alias(_) => match target(node) {
            // Each copy of a definition is a node of its own. They all sit at
            // the definition's position, so a serial tells two of them in one
            // sequence apart (see [`YamlNode::item_id`]).
            Some(definition) => {
                expand_aliases(definition, target, nodes_left).map(YamlNode::with_fresh_serial)
            }
            None => Some(YamlNode::new(YamlNodeKind::Null, node.span)),
        },
        YamlNodeKind::Mapping(pairs) => {
            let resolved = pairs
                .iter()
                .map(|(k, v)| {
                    Some((
                        expand_aliases(k, target, nodes_left)?,
                        expand_aliases(v, target, nodes_left)?,
                    ))
                })
                .collect::<Option<_>>()?;
            let out = YamlNode::new(YamlNodeKind::Mapping(resolved), node.span);
            Some(out.with_tag_of(node))
        }
        YamlNodeKind::Sequence(items) => {
            let resolved = items
                .iter()
                .map(|item| expand_aliases(item, target, nodes_left))
                .collect::<Option<_>>()?;
            let out = YamlNode::new(YamlNodeKind::Sequence(resolved), node.span);
            Some(out.with_tag_of(node))
        }
        _ => Some(node.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        alias_bindings, alias_paths_of, alias_target_path, build_anchor_map, collect_anchor_paths,
        detached_clone as detached_clone_at, expand_aliases, find_anchor_path, first_rebound_alias,
        path_precedes, resolve_path, AnchorIndex, Binding, DetachRefusal, DetachedPlace,
        EntrySteps, ItemStep, PathSeg, MAX_ALIAS_NODES,
    };
    use crate::key_text::Reading;
    use crate::roundtrip::ast::{YamlNode, YamlNodeKind};
    use crate::roundtrip::composer::compose;
    use crate::roundtrip::key::{KeyId, KeyStep, StepKey};
    use crate::scanner::Span;
    use std::collections::HashSet;

    /// A copy of `node` for a place in its own file.
    fn detached_clone(node: &YamlNode, refs: &AnchorIndex<'_>) -> Result<YamlNode, DetachRefusal> {
        let place = DetachedPlace {
            handles: crate::parser::TagHandles::new(),
            reads_same_secret: &|_, _| true,
        };
        detached_clone_at(node, refs, &place)
    }

    fn roots(src: &str) -> Vec<YamlNode> {
        compose(src).expect("valid YAML")
    }
    fn reading() -> Reading {
        Reading::default()
    }
    fn step(name: &str) -> KeyStep {
        KeyStep {
            key: StepKey::Id(KeyId::text(name)),
            reading: reading(),
            origin: None,
            alias_key: false,
            last_seen: 0,
        }
    }
    fn key(name: &str) -> PathSeg {
        PathSeg::Key(step(name))
    }
    /// The nodes `paths` lead to. A path the traversal builds names the key
    /// nodes it passes; one written here does not, so tests compare where
    /// the two land rather than the steps themselves.
    fn landing(roots: &[YamlNode], paths: &[Vec<PathSeg>]) -> Vec<*const YamlNode> {
        paths
            .iter()
            .map(|path| std::ptr::from_ref(at(roots, path)))
            .collect()
    }
    fn at<'a>(roots: &'a [YamlNode], path: &[PathSeg]) -> &'a YamlNode {
        resolve_path(roots, path).expect("path resolves")
    }
    fn scalar_text(node: &YamlNode) -> &str {
        match &node.kind {
            YamlNodeKind::Scalar(text, _) => text,
            other => panic!("expected a scalar, got {other:?}"),
        }
    }

    #[test]
    fn an_alias_binds_to_the_nearest_definition_before_it() {
        let r = roots("a: &x 1\nb: *x\nc: &x 2\nd: *x\n");
        let bindings = alias_bindings(&r[0], &HashSet::new());

        assert_eq!(bindings, [Binding::Kept(0), Binding::Kept(1)]);
    }

    #[test]
    fn clearing_a_redefinition_hands_its_alias_to_the_earlier_one() {
        let mut r = roots("a: &x 1\nb: *x\nc: &x 2\nd: *x\n");
        let redefinition = std::ptr::from_ref(at(&r, &[key("c")]));
        let edited = HashSet::from([redefinition]);
        let before = alias_bindings(&r[0], &edited);

        let YamlNodeKind::Mapping(pairs) = &mut r[0].kind else {
            panic!("expected a mapping");
        };
        pairs[2].1.set_anchor(None);
        let rebound = first_rebound_alias(&r[0], &edited, &before).expect("an alias moves");

        assert_eq!(rebound.name, "x");
        assert_eq!((rebound.span.line, rebound.span.column), (3, 3));
        assert_eq!(rebound.before, Binding::Edited);
        assert_eq!(rebound.after, Binding::Kept(0));
    }

    #[test]
    fn an_alias_that_already_dangled_is_not_reported() {
        let mut r = roots("a: &x 1\nb: *x\n");
        let YamlNodeKind::Mapping(pairs) = &mut r[0].kind else {
            panic!("expected a mapping");
        };
        pairs[0].1.set_anchor(None);

        // Dangling before and after: not the doing of the edit in between.
        let before = alias_bindings(&r[0], &HashSet::new());
        assert_eq!(before, [Binding::Dangling]);
        assert!(first_rebound_alias(&r[0], &HashSet::new(), &before).is_none());
    }

    #[test]
    fn build_anchor_map_resolves_an_alias_to_its_definition() {
        let r = roots("base: &x\n  k: 1\nuse: *x\n");
        let map = build_anchor_map(&r);
        let definition = map
            .definition(at(&r, &[key("use")]))
            .expect("alias resolves");
        assert!(std::ptr::eq(definition, at(&r, &[key("base")])));
    }

    #[test]
    fn definition_reads_the_written_node_without_expanding_it() {
        let r = roots("y: &y 2\nbase: &x [*y, 1]\nuse: *x\n");
        let map = build_anchor_map(&r);
        let written = map
            .definition(at(&r, &[key("use")]))
            .expect("alias resolves");

        // The definition as written still holds its own alias.
        let YamlNodeKind::Sequence(items) = &written.kind else {
            panic!("expected the written sequence");
        };
        assert!(matches!(items[0].kind, YamlNodeKind::Alias(_)));
    }

    #[test]
    fn redefined_anchor_resolves_to_the_nearest_preceding_definition() {
        let r = roots("a: &x 1\nb: *x\nc: &x 2\nd: *x\n");
        let index = AnchorIndex::build(&r);
        assert!(index.is_redefined("x"));
        let target = |name: &str| scalar_text(index.target(at(&r, &[key(name)])).unwrap());
        assert_eq!(target("b"), "1");
        assert_eq!(target("d"), "2");

        // The map agrees, and tells the two definitions apart.
        let map = build_anchor_map(&r);
        let first = map.definition_id(at(&r, &[key("b")])).unwrap();
        let second = map.definition_id(at(&r, &[key("d")])).unwrap();
        assert_ne!(first, second);
        assert_eq!(map.definition_of(at(&r, &[key("a")])), Some(first));
        assert_eq!(map.definition_of(at(&r, &[key("c")])), Some(second));
    }

    #[test]
    fn alias_inside_a_redefinition_means_the_earlier_definition() {
        // `b` is not defined until its content is complete, so its `*x` is `a`.
        let r = roots("a: &x 1\nb: &x [*x]\nc: *x\n");
        let index = AnchorIndex::build(&r);
        let inner = at(&r, &[key("b"), PathSeg::Index(ItemStep::bare(0))]);
        assert_eq!(scalar_text(index.target(inner).unwrap()), "1");
        let outer = index.target(at(&r, &[key("c")])).unwrap();
        assert!(matches!(outer.kind, YamlNodeKind::Sequence(_)));
    }

    /// Mark the node at `path` of the first document as written in the file
    /// `file_id`, as an `!include` would have.
    fn move_to_file(roots: &mut [YamlNode], path: &[PathSeg], file_id: u32) {
        let YamlNodeKind::Mapping(pairs) = &mut roots[0].kind else {
            panic!("expected a mapping root");
        };
        let [PathSeg::Key(step)] = path else {
            panic!("expected a single key");
        };
        let position = step.position(pairs).expect("key present");
        pairs[position].1.span.file_id = file_id;
    }

    #[test]
    fn a_name_defined_once_does_not_reach_another_file() {
        let mut r = roots("value: &a 5\nref: *a\n");
        move_to_file(&mut r, &[key("ref")], 1);

        let index = AnchorIndex::build(&r);
        assert!(index.target(at(&r, &[key("ref")])).is_none());
        assert!(build_anchor_map(&r)
            .definition(at(&r, &[key("ref")]))
            .is_none());
        assert!(alias_paths_of(&r[0], at(&r, &[key("value")]), reading()).is_empty());
    }

    #[test]
    fn a_name_defined_once_resolves_within_its_file() {
        let mut r = roots("value: &a 5\nref: *a\n");
        move_to_file(&mut r, &[key("value")], 1);
        move_to_file(&mut r, &[key("ref")], 1);

        let index = AnchorIndex::build(&r);
        assert_eq!(
            scalar_text(index.target(at(&r, &[key("ref")])).unwrap()),
            "5"
        );
    }

    #[test]
    fn redefined_anchors_stay_within_their_document() {
        let r = roots("a: &x 1\nb: *x\n---\nc: &x 2\nd: *x\n");
        let index = AnchorIndex::build(&r);
        let b = resolve_path(&r[..1], &[key("b")]).unwrap();
        let d = resolve_path(&r[1..], &[key("d")]).unwrap();
        assert_eq!(scalar_text(index.target(b).unwrap()), "1");
        assert_eq!(scalar_text(index.target(d).unwrap()), "2");
    }

    #[test]
    fn alias_target_path_and_aliases_follow_redefinitions() {
        let r = roots("&x a: 1\nb: *x\n&x c: 2\nd: *x\n");
        let key_node = |name: &str| PathSeg::KeyNode(step(name));
        let target = |alias: &str| {
            let path = alias_target_path(&r, &[key(alias)], reading()).unwrap();
            landing(&r, &[path])
        };
        assert_eq!(target("b"), landing(&r, &[vec![key_node("a")]]));
        assert_eq!(target("d"), landing(&r, &[vec![key_node("c")]]));

        let first = at(&r, &[key_node("a")]);
        let second = at(&r, &[key_node("c")]);
        assert_eq!(
            landing(&r, &alias_paths_of(&r[0], first, reading())),
            landing(&r, &[vec![key("b")]])
        );
        assert_eq!(
            landing(&r, &alias_paths_of(&r[0], second, reading())),
            landing(&r, &[vec![key("d")]])
        );
    }

    #[test]
    fn find_anchor_path_locates_and_misses() {
        let r = roots("a: 1\nb: &x 2\n");
        assert!(find_anchor_path(&r, "x", reading()).is_some());
        assert!(find_anchor_path(&r, "absent", reading()).is_none());
    }

    #[test]
    fn collects_anchor_and_alias_paths() {
        let r = roots("base: &x 1\nuse: *x\nalso: *x\n");
        let mut anchors = Vec::new();
        collect_anchor_paths(
            &r[0],
            &EntrySteps::new(&r[0], reading()),
            &mut Vec::new(),
            &mut anchors,
        );
        assert!(anchors.iter().any(|(name, _)| name == "x"));

        let aliases = alias_paths_of(&r[0], at(&r, &[key("base")]), reading());
        assert_eq!(
            landing(&r, &aliases),
            landing(&r, &[vec![key("use")], vec![key("also")]])
        );
    }

    /// Both path walks recurse once per level; near the nesting cap they
    /// still fit a small thread stack.
    #[test]
    fn collects_paths_in_a_deep_document_on_a_small_stack() {
        let depth = 990;
        let mut source: String = (0..depth)
            .map(|level| format!("{}k{level}: &a{level}\n", " ".repeat(level)))
            .collect();
        source.push_str(&" ".repeat(depth));
        source.push_str("v: 1\nz: *a0\n");

        let (anchors, aliases) = std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                let r = roots(&source);
                let mut anchors = Vec::new();
                collect_anchor_paths(
                    &r[0],
                    &EntrySteps::new(&r[0], reading()),
                    &mut Vec::new(),
                    &mut anchors,
                );
                let aliases = alias_paths_of(&r[0], at(&r, &[key("k0")]), reading());
                let aliases = landing(&r, &aliases) == landing(&r, &[vec![key("z")]]);
                (anchors.len(), aliases)
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(anchors, depth);
        assert!(aliases);
    }

    #[test]
    fn collects_an_anchor_on_a_mapping_key() {
        // An anchor on a key (`&k key: value`) is discovered and addressable,
        // mirroring `AnchorIndex`, which sees key anchors too.
        let r = roots("&kanchor key: value\nother: &vanchor 1\n");
        let mut anchors = Vec::new();
        collect_anchor_paths(
            &r[0],
            &EntrySteps::new(&r[0], reading()),
            &mut Vec::new(),
            &mut anchors,
        );
        let names: Vec<&str> = anchors.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"kanchor"));
        assert!(names.contains(&"vanchor"));
        // The key anchor's path resolves to the key node (the `key` scalar).
        assert!(find_anchor_path(&r, "kanchor", reading()).is_some());
    }

    #[test]
    fn an_anchor_on_a_repeated_key_has_a_path_to_its_own_node() {
        let r = roots("base: &x {v: 1}\nbase: {v: 2}\nref: *x\n");
        let path = find_anchor_path(&r, "x", reading()).expect("anchor found");
        assert_eq!(at(&r, &path).anchor(), Some("x"));
        assert_eq!(alias_target_path(&r, &[key("ref")], reading()), Some(path));

        // The lookup by the key itself still lands on the last `base`.
        assert_eq!(at(&r, &[key("base")]).anchor(), None);
    }

    #[test]
    fn alias_target_path_points_at_the_anchor() {
        let r = roots("base: &x 1\nuse: *x\n");
        let path = alias_target_path(&r, &[key("use")], reading()).unwrap();
        assert_eq!(landing(&r, &[path]), landing(&r, &[vec![key("base")]]));
        // A non-alias path has no target.
        assert!(alias_target_path(&r, &[key("base")], reading()).is_none());
    }

    #[test]
    fn path_precedes_follows_document_order() {
        let r = roots("first: 1\nsecond: 2\n");
        assert!(path_precedes(&r, &[key("first")], &[key("second")]));
        assert!(!path_precedes(&r, &[key("second")], &[key("first")]));
    }

    #[test]
    fn detached_clone_resolves_inner_aliases() {
        let r = roots("base: &x 1\nuse: *x\n");
        let refs = AnchorIndex::build(&r);
        let use_val = at(&r, &[key("use")]);
        assert!(matches!(use_val.kind, YamlNodeKind::Alias(_)));
        let cloned = detached_clone(use_val, &refs).expect("within the budget");
        assert_eq!(scalar_text(&cloned), "1");
    }

    #[test]
    fn detached_clone_expands_an_inner_alias_to_its_own_definition() {
        // `y` holds `*x` from before `x` was redefined; detaching `*y` keeps that.
        let r = roots("a: &x 1\ny: &y [*x]\nc: &x 2\nd: *y\n");
        let refs = AnchorIndex::build(&r);
        let cloned = detached_clone(at(&r, &[key("d")]), &refs).expect("within the budget");
        let YamlNodeKind::Sequence(items) = &cloned.kind else {
            panic!("expected a sequence");
        };
        assert_eq!(scalar_text(&items[0]), "1");
    }

    /// A mapping anchored `&x` whose only value is `*x`: a cycle the
    /// composer refuses, built by hand.
    fn self_alias() -> YamlNode {
        let zero = Span {
            file_id: 0,
            line: 0,
            column: 0,
            offset: 0,
        };
        let mut node = YamlNode::new(
            YamlNodeKind::Mapping(vec![(
                YamlNode::new(
                    YamlNodeKind::Scalar("self".to_owned(), crate::scanner::ScalarStyle::Plain),
                    zero,
                ),
                YamlNode::new(YamlNodeKind::Alias("x".to_owned()), zero),
            )]),
            zero,
        );
        node.set_anchor(Some("x".to_owned()));
        node
    }

    #[test]
    fn a_cyclic_anchor_terminates() {
        // A self-referential anchor (`&x` whose value contains `*x`) is
        // rejected at compose time (an `*alias` must name an anchor already
        // defined in the document), so a document cannot build a cyclic AST.
        // Each walk over aliases still terminates on one built by hand.
        assert!(compose("a: &x\n  self: *x\n").is_err());

        let node = self_alias();
        let map = build_anchor_map(std::slice::from_ref(&node));
        assert_eq!(map.definition_of(&node), Some(0));
        assert_eq!(map.expanded_size(&node), usize::MAX);

        // A conversion inside the definition is told it already runs.
        let nested = map.converting(0, || map.converting(0, || ()));
        assert_eq!(nested, Some(None));

        let refs = AnchorIndex::build(std::slice::from_ref(&node));
        assert!(detached_clone(&node, &refs).is_err());
        let target = |alias: &YamlNode| refs.target(alias);
        assert!(expand_aliases(&node, &target, &mut { MAX_ALIAS_NODES }).is_none());
    }

    #[test]
    fn expand_aliases_maps_a_missing_alias_to_null() {
        let alias = YamlNode::new(
            YamlNodeKind::Alias("missing".to_owned()),
            Span {
                file_id: 0,
                line: 0,
                column: 0,
                offset: 0,
            },
        );
        let refs = AnchorIndex::default();
        let target = |alias: &YamlNode| refs.target(alias);
        let expanded = expand_aliases(&alias, &target, &mut 1).expect("within the budget");
        assert!(matches!(expanded.kind, YamlNodeKind::Null));
    }

    /// A billion laughs: `levels` anchors, each a sequence of nine aliases of
    /// the one before, the first nine scalars. The last one expands to 9^levels
    /// nodes.
    fn billion_laughs(levels: usize) -> String {
        let mut source = format!("a0: &a0 [{}]\n", ["x"; 9].join(", "));
        for level in 1..levels {
            let alias = format!("*a{}", level - 1);
            source.push_str(&format!(
                "a{level}: &a{level} [{}]\n",
                vec![alias; 9].join(", ")
            ));
        }
        source
    }

    #[test]
    fn anchor_map_indexes_nothing_until_needed() {
        let r = roots(&format!("{}z: 1\n", billion_laughs(9)));
        let map = build_anchor_map(&r);

        // A node without an anchor needs no index to tell it is no definition.
        assert_eq!(map.definition_of(at(&r, &[key("z")])), None);
        assert!(map.definition_id(at(&r, &[key("z")])).is_none());
        assert!(!map.is_indexed());
    }

    #[test]
    fn an_alias_bomb_is_measured_without_expanding_it() {
        let r = roots(&format!("{}top: *a8\n", billion_laughs(9)));
        let map = build_anchor_map(&r);

        // 9^9 scalars, and the sequences holding them.
        let size = map.expanded_size(at(&r, &[key("top")]));
        assert_eq!(size, (0..=9).map(|level| 9usize.pow(level)).sum::<usize>());
    }

    #[test]
    fn an_alias_is_charged_what_it_expands_to_each_time_it_is_read() {
        let r = roots(&format!("{}top: *a5\n", billion_laughs(6)));
        let map = build_anchor_map(&r);
        let top = at(&r, &[key("top")]);

        // Each read of the alias costs the whole expansion again, as the
        // decoder charges every use, until the read's aliases pass the budget.
        let size = map.expanded_size(top);
        let fits = crate::limits::MAX_NODES / size;
        for _ in 0..fits {
            assert!(map.charge_alias(top));
        }
        assert!(!map.charge_alias(top));

        // Past the budget stays past it.
        assert!(!map.charge_alias(at(&r, &[key("a0")])));
    }

    #[test]
    fn an_alias_bomb_is_refused_at_its_first_read() {
        let r = roots(&format!("{}top: *a8\n", billion_laughs(9)));
        let map = build_anchor_map(&r);

        assert!(!map.charge_alias(at(&r, &[key("top")])));
    }

    #[test]
    fn an_alias_of_itself_is_refused_without_overflowing() {
        let node = self_alias();
        let map = build_anchor_map(std::slice::from_ref(&node));
        let YamlNodeKind::Mapping(pairs) = &node.kind else {
            panic!("expected a mapping");
        };
        let alias = &pairs[0].1;

        // It measures as `usize::MAX`; the count saturates there.
        assert!(!map.charge_alias(alias));
        assert!(!map.charge_alias(alias));
    }

    #[test]
    fn a_copy_past_the_budget_is_refused() {
        let r = roots(&format!("{}top: *a8\n", billion_laughs(9)));
        let refs = AnchorIndex::build(&r);
        let top = at(&r, &[key("top")]);
        assert!(detached_clone(top, &refs).is_err());
        let target = |alias: &YamlNode| refs.target(alias);
        assert!(expand_aliases(top, &target, &mut { MAX_ALIAS_NODES }).is_none());

        // One that fits is copied whole.
        let small = at(&r, &[key("a1"), PathSeg::Index(ItemStep::bare(0))]);
        let copy = detached_clone(small, &refs).expect("fits");
        let YamlNodeKind::Sequence(items) = &copy.kind else {
            panic!("expected a sequence");
        };
        assert_eq!(items.len(), 9);
    }
}
