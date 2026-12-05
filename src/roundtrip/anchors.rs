//! Anchor and alias resolution over the round-trip AST.
//!
//! Pure logic (no Python) used by `YAMLRocksDocument`/`YAMLRocksNode`: locating a `&anchor`'s
//! defining path, ordering paths in document order so an alias can only point
//! back at an earlier anchor, detaching an alias into an independent deep copy,
//! and building the anchor map that the AST-to-Python conversion expands aliases
//! against.
//!
//! YAML lets a document define the same anchor name more than once. An alias
//! then means the nearest definition *before* it in document order, so a name
//! alone cannot say which node an alias refers to. [`AnchorIndex`] answers that
//! per alias, and every read path resolves aliases through it.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};

use crate::key_text::Reading;
use crate::roundtrip::ast::{
    DirectoryChange, DocumentLayout, IncludeSource, IncludedDirectory, YamlNode, YamlNodeKind,
};
use crate::roundtrip::key::KeyStep;
use crate::scanner::Span;

use super::document::{child_ref, resolve_path, PathSeg};

/// The path of the definition the alias at `path` refers to: the nearest
/// `&name` before it in document order. `None` when `path` is not an alias,
/// its anchor is undefined, or the definition sits somewhere a path cannot
/// address (inside a complex key).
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
/// when no addressable position holds it (inside a collection used as a key).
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
                    for (key, value) in pairs {
                        let Some(step) = self.steps.key_step(key) else {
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
                        prefix.push(PathSeg::Index(index));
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

    /// The step to the entry keyed by `key`, an alias key (`*k : v`) by the
    /// definition it reads as. `None` for a collection key, which no step can
    /// name.
    pub(crate) fn key_step(&self, key: &YamlNode) -> Option<KeyStep> {
        if !matches!(key.kind, YamlNodeKind::Alias(_)) {
            return KeyStep::of(key, self.reading);
        }

        let anchors = self
            .anchors
            .get_or_init(|| AnchorIndex::build(std::slice::from_ref(self.root)));
        KeyStep::of_alias_key(key, anchors.target(key)?, self.reading)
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
                if sa == sb {
                    node = node.and_then(|n| child_ref(n, sa));
                    i += 1;
                    continue;
                }
                return seg_order(node, sa) < seg_order(node, sb);
            }
        }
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
        (_, PathSeg::Index(i)) => *i,
        _ => usize::MAX,
    }
}

/// The path to the node carrying `&name` in the first document, by document
/// order (the first match wins; well-formed documents have unique anchors).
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
    if node.anchor.as_deref() == Some(name) {
        *found = Some(prefix.clone());
        return;
    }
    for_each_child(node, steps, prefix, &mut |child, p| {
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
        if let Some(name) = &node.anchor {
            out.push((name.clone(), prefix.clone()));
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
    if anchored.anchor.is_none() {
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

/// Visit each child of `node` that anchor/alias traversal can address: a mapping
/// key node (`PathSeg::KeyNode`), its value (`PathSeg::Key`), and a sequence
/// element (`PathSeg::Index`), pushing the segment onto `prefix` for the call.
/// The key is visited before its value, matching document order. Scalar, null
/// and alias keys are addressable (an alias key by the key its definition
/// reads as); a complex (mapping/sequence) key and its value are skipped, as
/// the path model has no segment for them.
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
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            for (key, val) in pairs {
                let Some(step) = steps.key_step(key) else {
                    continue;
                };

                // The key node first: an anchor may sit on it (`&a foo: bar`).
                prefix.push(PathSeg::KeyNode(step.clone()));
                visit(key, prefix);
                prefix.pop();
                prefix.push(PathSeg::Key(step));
                visit(val, prefix);
                prefix.pop();
            }
        }
        YamlNodeKind::Sequence(items) => {
            for (i, item) in items.iter().enumerate() {
                prefix.push(PathSeg::Index(i));
                visit(item, prefix);
                prefix.pop();
            }
        }
        _ => {}
    }
}

/// Deep-clone `node` into an independent subtree: anchors stripped and inner
/// aliases expanded to copies of their targets, but styles and comments kept.
/// Used by `YAMLRocksNode.detach`. `refs` resolves each alias to its (real)
/// definition node.
pub(crate) fn detached_clone(node: &YamlNode, refs: &AnchorIndex<'_>) -> YamlNode {
    let mut budget = MAX_ALIAS_NODES;
    detached_clone_budgeted(node, refs, 0, &mut budget)
}

fn detached_clone_budgeted(
    node: &YamlNode,
    refs: &AnchorIndex<'_>,
    depth: usize,
    budget: &mut usize,
) -> YamlNode {
    crate::stack::guard(|| detached_clone_budgeted_inner(node, refs, depth, budget))
}

fn detached_clone_budgeted_inner(
    node: &YamlNode,
    refs: &AnchorIndex<'_>,
    depth: usize,
    budget: &mut usize,
) -> YamlNode {
    // Two independent guards: `depth` (alias hops only) fast-fails a pure cycle,
    // while `budget` (a total node count, mirroring the fast path's `MAX_NODES`)
    // bounds an alias bomb whose expansion multiplies across few hops. A deep but
    // acyclic subtree is bounded only by the generous node budget, so it is kept.
    if depth > MAX_ALIAS_DEPTH || *budget == 0 {
        return YamlNode::new(YamlNodeKind::Null, node.span);
    }
    *budget -= 1;
    let kind = match &node.kind {
        YamlNodeKind::Alias(_) => match refs.target(node) {
            Some(target) => return detached_clone_budgeted(target, refs, depth + 1, budget),
            None => YamlNodeKind::Null,
        },
        YamlNodeKind::Mapping(pairs) => YamlNodeKind::Mapping(
            pairs
                .iter()
                .map(|(k, v)| {
                    (
                        detached_clone_budgeted(k, refs, depth, budget),
                        detached_clone_budgeted(v, refs, depth, budget),
                    )
                })
                .collect(),
        ),
        YamlNodeKind::Sequence(items) => YamlNodeKind::Sequence(
            items
                .iter()
                .map(|item| detached_clone_budgeted(item, refs, depth, budget))
                .collect(),
        ),
        other => other.clone(),
    };
    let mut out = YamlNode::new(kind, node.span);
    out.style = node.style;
    out.tag = node.tag.clone();
    out.comments = node.comments.clone();
    // The copy is moved into the alias's file, so keys an edit created (all
    // at the default span) and keys merged from several included files (each
    // at its own file's offsets) can end up with the same span. A serial of
    // its own keeps every key of the copy apart.
    out.with_fresh_serial()
}

/// Maximum number of alias indirections to follow, fast-failing a cyclic anchor
/// (`&x` containing `*x`). Only alias hops count toward this; the total size of
/// the expansion is bounded separately by [`MAX_ALIAS_NODES`].
const MAX_ALIAS_DEPTH: usize = 100;

/// Total nodes the anchor expansions of one read may produce, the bound that
/// actually stops an alias bomb (an exponential blowup the per-hop depth cap
/// cannot catch). It is a single budget shared across every anchor the read
/// expands (see [`AnchorMap`]), so a bomb spread over many anchors cannot
/// multiply past it. Set far above any real round-trip document (config-sized,
/// not bulk data) and below the fast path's `MAX_NODES`, because a round-trip
/// `YamlNode` is much heavier than a `Value`.
const MAX_ALIAS_NODES: usize = 1_000_000;

/// What one round of alias expansion may still spend, and whether it ran out.
pub(crate) struct ExpansionLimits {
    /// Nodes the expansion may still produce; starts at [`MAX_ALIAS_NODES`].
    nodes_left: usize,
    /// Set once a node was replaced by a null because a limit was reached.
    cut_short: bool,
}

impl ExpansionLimits {
    pub(crate) fn new() -> Self {
        Self {
            nodes_left: MAX_ALIAS_NODES,
            cut_short: false,
        }
    }

    /// Account for one more node, `depth` alias hops deep. `false` when the
    /// hop limit or the node budget is used up: the caller writes a null.
    fn allow(&mut self, depth: usize) -> bool {
        if depth > MAX_ALIAS_DEPTH || self.nodes_left == 0 {
            self.cut_short = true;
            return false;
        }
        self.nodes_left -= 1;
        true
    }
}

impl Default for ExpansionLimits {
    fn default() -> Self {
        Self::new()
    }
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
    if let Some(name) = &node.anchor {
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
    match node.source {
        Some(_) => written_in,
        None => node.span.file_id,
    }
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
        if node.anchor.is_some() || matches!(node.kind, YamlNodeKind::Alias(_)) {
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
        _ => return container.span.file_id,
    };
    if position >= entries {
        return container.span.file_id;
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
    /// (an entry added, or the whole replaced) cannot be written back to them
    /// anyway. Its entries then read as written where the directive is, which
    /// is all the content's own span says.
    fn of(node: &YamlNode, entries: usize, written_in: AnchorScope) -> Self {
        let around = Self::One(AnchorScope::of_file(node.span.file_id, written_in));
        let directory = node
            .source
            .as_ref()
            .and_then(|source| source.content_source().directory())
            .filter(|directory| {
                // A removed entry is taken off its document, so the rest still
                // line up; an added one or new content has no file to go by.
                let lines_up = matches!(directory.change, None | Some(DirectoryChange::Removed));
                lines_up && directory.entry_count() == entries
            });
        let Some(directory) = directory else {
            return around;
        };

        let mut scopes = Vec::with_capacity(entries);
        directory_entry_scopes(directory, &mut scopes);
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
                DocumentLayout::Merged { shell, .. } => shell.source.as_ref(),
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
    node.source
        .as_ref()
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
                .source
                .as_ref()
                .and_then(|source| source.content_source().directory())
                .is_some_and(directory_reads_documents_sharing_a_file)
        })
    })
}

/// Collect every anchored node under `node`, each once its content has been
/// walked: the order [`walk_anchor_events`] reports definitions in.
///
/// This is the whole cost of an [`AnchorIndex`] for a document that defines
/// every name once, and it runs on every `doc[key]`. So it is a plain walk of
/// its own, without the event callback the ordering walk needs, and it is
/// inlined so that a scalar, which is most nodes, costs no call.
#[inline]
fn collect_definitions<'a>(node: &'a YamlNode, definitions: &mut Definitions<'a>, depth: usize) {
    if matches!(
        node.kind,
        YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_)
    ) {
        collect_definitions_in(node, definitions, depth);
    }
    if node.anchor.is_some() {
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
    if node.source.is_some() && reads_documents_sharing_a_file(node) {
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
    /// Each alias of a redefined name, to the definition it refers to.
    alias_targets: HashMap<*const YamlNode, DefinitionId>,
    /// Each node defining a redefined name, to its own definition.
    redefinitions: HashMap<*const YamlNode, DefinitionId>,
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
            let name = definition.anchor.as_deref().unwrap_or_default();
            let file_id = definition.span.file_id;
            // The anchor on a directive is written in the file holding the
            // directive, not in the one its span is from (see
            // [`anchor_file`]). Only the walk knows which file that is.
            let defined_again = index.unique.insert(name, (id, file_id)).is_some();
            if defined_again || definition.source.is_some() || definitions.documents_share_a_file {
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
                            self.redefinitions.insert(node_address(node), next_id);
                            in_effect.insert((scope, name), next_id);
                        }
                        next_id += 1;
                    }
                    AnchorEvent::Alias(node, name, scope) => {
                        if let Some(&id) = in_effect.get(&(scope, name)) {
                            self.alias_targets.insert(node_address(node), id);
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
        self.alias_targets.get(&node_address(alias)).copied()
    }

    /// The definition `node` itself is, when it carries an anchor. A clone of
    /// a definition counts for a name defined once (it holds the same value),
    /// but not for a redefined one, where only the original node is known.
    pub(crate) fn definition_of(&self, node: &YamlNode) -> Option<DefinitionId> {
        let name = node.anchor.as_deref()?;
        if let Some(&(id, _)) = self.unique.get(name) {
            return Some(id);
        }
        self.redefinitions.get(&node_address(node)).copied()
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

/// The anchors of a document, indexed and expanded only as far as a read
/// needs them. The AST-to-Python conversions resolve `*alias` nodes against
/// it, so an alias reads as the value of the nearest `&anchor` before it.
///
/// A map lives for one read (one `doc[key]`, one `to_dict`, one `.value`).
/// Most reads never meet an anchor or an alias, so the [`AnchorIndex`] is
/// built the first time one turns up, and a definition is expanded to an
/// alias-free clone the first time an alias resolves to it. A read so pays for
/// what it reaches, not for every anchor in the document, and an alias bomb
/// nobody reads cannot use up the node budget an alias that is read needs.
#[derive(Default)]
pub struct AnchorMap<'a> {
    /// The document roots the anchors are looked up in.
    roots: &'a [YamlNode],
    /// The index of `roots` and room for its expansions, built on first use.
    indexed: OnceCell<Indexed<'a>>,
    /// The budget every expansion of this map draws from. Shared, so a bomb
    /// cannot escape it by spreading its expansion over many anchors.
    limits: RefCell<ExpansionLimits>,
    /// Each node inside an expansion that is a copy of a redefined name's
    /// definition, to that definition. A copy carries at most the anchor name,
    /// which for a redefined name does not say which definition it is.
    redefined_copies: RefCell<HashMap<*const YamlNode, DefinitionId>>,
    /// What the `<<` merges of this read may still copy. Apart from the alias
    /// budget: a merge copies what `loads()` copies too, so it is held to
    /// the fast path's bound instead, and a document `loads()` takes is never
    /// refused here for its merges.
    merge_entries_left: MergeEntriesLeft,
}

/// The entries the `<<` merges of one read may still copy, starting at the
/// fast path's [`MAX_NODES`](crate::decode::MAX_NODES).
struct MergeEntriesLeft(Cell<usize>);

impl Default for MergeEntriesLeft {
    fn default() -> Self {
        Self(Cell::new(crate::decode::MAX_NODES))
    }
}

/// The part of an [`AnchorMap`] that is built on first use.
struct Indexed<'a> {
    index: AnchorIndex<'a>,
    /// The expansion of each definition in `index` an alias resolved so far,
    /// by [`DefinitionId`]. Boxed, so a definition no alias reaches costs a
    /// pointer, not a node. The vector never grows, so an expansion keeps its
    /// address while the map lives: [`AnchorMap::resolve`] hands out
    /// references into it, and `redefined_copies` records addresses of nodes
    /// inside it.
    expansions: Vec<OnceCell<Box<Expansion>>>,
}

/// One definition expanded by an [`AnchorMap`].
struct Expansion {
    /// The alias-free clone of the definition.
    node: YamlNode,
    /// Whether no alias limit cut the expansion short.
    whole: bool,
}

impl<'a> AnchorMap<'a> {
    /// A map with no anchors, for converting a node outside any document.
    pub fn empty() -> Self {
        Self::default()
    }

    /// The index and expansions, built the first time they are needed.
    fn indexed(&self) -> &Indexed<'a> {
        self.indexed.get_or_init(|| {
            let index = AnchorIndex::build(self.roots);
            let expansions = std::iter::repeat_with(OnceCell::new)
                .take(index.definitions.len())
                .collect();
            Indexed { index, expansions }
        })
    }

    /// The definition the alias node `alias` refers to, without expanding
    /// it: a read that holds the definition's value already needs no copy.
    pub(crate) fn definition_id(&self, alias: &YamlNode) -> Option<DefinitionId> {
        if !matches!(alias.kind, YamlNodeKind::Alias(_)) {
            return None;
        }

        self.indexed().index.resolve(alias)
    }

    /// The definition the alias node `alias` refers to, and that definition's
    /// alias-free expansion.
    pub(crate) fn resolve(&self, alias: &YamlNode) -> Option<(DefinitionId, &YamlNode)> {
        if !matches!(alias.kind, YamlNodeKind::Alias(_)) {
            return None;
        }

        let id = self.indexed().index.resolve(alias)?;
        Some((id, &self.expansion(id).node))
    }

    /// The expansion of `definition`, made on first use.
    fn expansion(&self, definition: DefinitionId) -> &Expansion {
        let Indexed { index, expansions } = self.indexed();
        expansions[definition].get_or_init(|| {
            let original = index.definitions[definition];
            let mut limits = self.limits.borrow_mut();
            limits.cut_short = false;
            let node = expand_aliases(original, index, 0, &mut limits);
            let whole = !limits.cut_short;

            // Boxed before any address is taken: the copies below are recorded
            // by address, and the root of the expansion must already sit where
            // it stays.
            let expansion = Box::new(Expansion { node, whole });

            // A cut expansion has a null where its definition has content, so
            // no copy in it can be trusted to be its definition. A whole one
            // is walked.
            if whole && !index.redefined.is_empty() {
                let mut copies = self.redefined_copies.borrow_mut();
                record_redefined_copies(original, &expansion.node, index, &mut copies);
            }
            expansion
        })
    }

    /// The definition `node` itself is. `node` is a node of the document or of
    /// an expansion this map holds. A copy of a redefined name's definition
    /// inside an expansion is that definition too, so converting it yields the
    /// one object every alias of the definition shares.
    pub(crate) fn definition_of(&self, node: &YamlNode) -> Option<DefinitionId> {
        // Every node of a conversion is asked, and most carry no anchor: those
        // never need the index.
        if node.anchor.is_some() {
            if let Some(id) = self.indexed().index.definition_of(node) {
                return Some(id);
            }
        }

        // Empty unless an expansion copied a redefined name's definition.
        let copies = self.redefined_copies.borrow();
        if copies.is_empty() {
            return None;
        }
        copies.get(&node_address(node)).copied()
    }

    /// Whether the expansion of `definition` holds its whole value. An
    /// expansion that ran into the hop limit or the node budget has a null
    /// where content belongs. An alias still reads as that, and aliases still
    /// share the object built from it, so a bomb is converted once. But the
    /// definition converted from the document is whole, and must then be
    /// built on its own instead of reusing what an alias left in the cache.
    ///
    /// A definition no alias has resolved yet has no expansion to be cut, so
    /// it counts as whole: whatever the cache holds for it was built from the
    /// document.
    pub(crate) fn expansion_is_whole(&self, definition: DefinitionId) -> bool {
        self.indexed().expansions[definition]
            .get()
            .is_none_or(|expansion| expansion.whole)
    }

    /// Take `entries` from the budget the `<<` merges of this read copy
    /// from, for a read that repeats what aliases point at without expanding
    /// them. `false` once the budget is used up.
    pub(crate) fn spend_on_merges(&self, entries: usize) -> bool {
        let left = self.merge_entries_left.0.get();
        match left.checked_sub(entries) {
            Some(left) => {
                self.merge_entries_left.0.set(left);
                true
            }
            None => {
                self.merge_entries_left.0.set(0);
                false
            }
        }
    }

    /// The anchored node the alias node `alias` refers to, as it is written
    /// in the document. Unlike [`resolve`](Self::resolve) this expands
    /// nothing, so a read that only needs the definition's shape (the keys a
    /// merge brings in) does not pay for a copy of everything below it.
    pub(crate) fn definition(&self, alias: &YamlNode) -> Option<&'a YamlNode> {
        self.indexed().index.target(alias)
    }

    /// Whether the map has built its index yet.
    #[cfg(test)]
    fn is_indexed(&self) -> bool {
        self.indexed.get().is_some()
    }

    /// How many definitions the map holds an expansion of so far.
    #[cfg(test)]
    fn expanded_len(&self) -> usize {
        self.indexed()
            .expansions
            .iter()
            .filter(|expansion| expansion.get().is_some())
            .count()
    }
}

/// The anchors of `nodes`, so `*alias` access resolves to the value it refers
/// to (instead of `None`). Nothing is indexed or expanded yet: see
/// [`AnchorMap`]. An expansion has aliases inside it expanded too, which also
/// breaks any cycle, so it never contains aliases.
pub fn build_anchor_map(nodes: &[YamlNode]) -> AnchorMap<'_> {
    AnchorMap {
        roots: nodes,
        ..AnchorMap::default()
    }
}

/// Record every node of `expansion` that is a copy of a redefined name's
/// definition. `original` is the node `expansion` was expanded from, and no
/// limit cut this expansion short. So the two have the same shape, except that
/// an alias in the original stands where the copy of its definition sits in
/// the expansion.
fn record_redefined_copies(
    original: &YamlNode,
    expansion: &YamlNode,
    index: &AnchorIndex<'_>,
    copies: &mut HashMap<*const YamlNode, DefinitionId>,
) {
    // Recurses once per nesting level over attacker-controlled depth.
    crate::stack::guard(|| {
        if let YamlNodeKind::Alias(_) = &original.kind {
            if let Some(target) = index.target(original) {
                record_redefined_copies(target, expansion, index, copies);
            }
            return;
        }
        if let Some(&id) = index.redefinitions.get(&node_address(original)) {
            copies.insert(node_address(expansion), id);
        }

        match (&original.kind, &expansion.kind) {
            (YamlNodeKind::Mapping(pairs), YamlNodeKind::Mapping(copied)) => {
                for ((key, value), (copied_key, copied_value)) in pairs.iter().zip(copied) {
                    record_redefined_copies(key, copied_key, index, copies);
                    record_redefined_copies(value, copied_value, index, copies);
                }
            }
            (YamlNodeKind::Sequence(items), YamlNodeKind::Sequence(copied)) => {
                for (item, copied_item) in items.iter().zip(copied) {
                    record_redefined_copies(item, copied_item, index, copies);
                }
            }
            _ => {}
        }
    })
}

/// Clone `node` with every alias replaced by an expansion of the definition it
/// refers to, as `refs` resolves it. `depth` counts alias hops; `limits`
/// bounds the hops and the total nodes produced, see [`MAX_ALIAS_DEPTH`] and
/// [`MAX_ALIAS_NODES`].
pub(crate) fn expand_aliases(
    node: &YamlNode,
    refs: &AnchorIndex<'_>,
    depth: usize,
    limits: &mut ExpansionLimits,
) -> YamlNode {
    crate::stack::guard(|| expand_aliases_inner(node, refs, depth, limits))
}

fn expand_aliases_inner(
    node: &YamlNode,
    refs: &AnchorIndex<'_>,
    depth: usize,
    limits: &mut ExpansionLimits,
) -> YamlNode {
    // The hop limit fast-fails a pure cycle; the node budget bounds an alias
    // bomb.
    if !limits.allow(depth) {
        return YamlNode::new(YamlNodeKind::Null, node.span);
    }
    match &node.kind {
        YamlNodeKind::Alias(_) => match refs.target(node) {
            Some(target) => expand_aliases(target, refs, depth + 1, limits),
            None => YamlNode::new(YamlNodeKind::Null, node.span),
        },
        YamlNodeKind::Mapping(pairs) => {
            let resolved = pairs
                .iter()
                .map(|(k, v)| {
                    (
                        expand_aliases(k, refs, depth, limits),
                        expand_aliases(v, refs, depth, limits),
                    )
                })
                .collect();
            let mut out = YamlNode::new(YamlNodeKind::Mapping(resolved), node.span);
            out.tag = node.tag.clone();
            out
        }
        YamlNodeKind::Sequence(items) => {
            let resolved = items
                .iter()
                .map(|item| expand_aliases(item, refs, depth, limits))
                .collect();
            let mut out = YamlNode::new(YamlNodeKind::Sequence(resolved), node.span);
            out.tag = node.tag.clone();
            out
        }
        _ => node.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        alias_bindings, alias_paths_of, alias_target_path, build_anchor_map, collect_anchor_paths,
        detached_clone, expand_aliases, find_anchor_path, first_rebound_alias, path_precedes,
        resolve_path, AnchorIndex, Binding, EntrySteps, ExpansionLimits, PathSeg,
    };
    use crate::key_text::Reading;
    use crate::roundtrip::ast::{YamlNode, YamlNodeKind};
    use crate::roundtrip::composer::compose;
    use crate::roundtrip::key::{KeyId, KeyStep};
    use crate::scanner::Span;
    use std::collections::HashSet;

    fn roots(src: &str) -> Vec<YamlNode> {
        compose(src).expect("valid YAML")
    }
    fn reading() -> Reading {
        Reading::default()
    }
    fn step(name: &str) -> KeyStep {
        KeyStep {
            id: KeyId::Str(name.to_owned()),
            reading: reading(),
            origin: None,
            alias_key: false,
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
        pairs[2].1.anchor = None;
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
        pairs[0].1.anchor = None;

        // Dangling before and after: not the doing of the edit in between.
        let before = alias_bindings(&r[0], &HashSet::new());
        assert_eq!(before, [Binding::Dangling]);
        assert!(first_rebound_alias(&r[0], &HashSet::new(), &before).is_none());
    }

    #[test]
    fn build_anchor_map_expands_anchored_values() {
        let r = roots("base: &x\n  k: 1\nuse: *x\n");
        let map = build_anchor_map(&r);
        let (_, expanded) = map.resolve(at(&r, &[key("use")])).expect("alias resolves");
        assert!(matches!(expanded.kind, YamlNodeKind::Mapping(_)));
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
        assert_eq!(map.expanded_len(), 0);
    }

    #[test]
    fn redefined_anchor_resolves_to_the_nearest_preceding_definition() {
        let r = roots("a: &x 1\nb: *x\nc: &x 2\nd: *x\n");
        let index = AnchorIndex::build(&r);
        assert!(index.is_redefined("x"));
        let target = |name: &str| scalar_text(index.target(at(&r, &[key(name)])).unwrap());
        assert_eq!(target("b"), "1");
        assert_eq!(target("d"), "2");

        // The expanded map agrees, and tells the two definitions apart.
        let map = build_anchor_map(&r);
        let (first, one) = map.resolve(at(&r, &[key("b")])).unwrap();
        let (second, two) = map.resolve(at(&r, &[key("d")])).unwrap();
        assert_ne!(first, second);
        assert_eq!((scalar_text(one), scalar_text(two)), ("1", "2"));
        assert_eq!(map.definition_of(at(&r, &[key("c")])), Some(second));
    }

    #[test]
    fn alias_inside_a_redefinition_means_the_earlier_definition() {
        // `b` is not defined until its content is complete, so its `*x` is `a`.
        let r = roots("a: &x 1\nb: &x [*x]\nc: *x\n");
        let index = AnchorIndex::build(&r);
        let inner = at(&r, &[key("b"), PathSeg::Index(0)]);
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
            .resolve(at(&r, &[key("ref")]))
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
        assert_eq!(at(&r, &path).anchor.as_deref(), Some("x"));
        assert_eq!(alias_target_path(&r, &[key("ref")], reading()), Some(path));

        // The lookup by the key itself still lands on the last `base`.
        assert_eq!(at(&r, &[key("base")]).anchor, None);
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
        let cloned = detached_clone(use_val, &refs);
        assert_eq!(scalar_text(&cloned), "1");
    }

    #[test]
    fn detached_clone_expands_an_inner_alias_to_its_own_definition() {
        // `y` holds `*x` from before `x` was redefined; detaching `*y` keeps that.
        let r = roots("a: &x 1\ny: &y [*x]\nc: &x 2\nd: *y\n");
        let refs = AnchorIndex::build(&r);
        let cloned = detached_clone(at(&r, &[key("d")]), &refs);
        let YamlNodeKind::Sequence(items) = &cloned.kind else {
            panic!("expected a sequence");
        };
        assert_eq!(scalar_text(&items[0]), "1");
    }

    #[test]
    fn cyclic_anchor_terminates_via_depth_cap() {
        // A self-referential anchor (`&x` whose value contains `*x`) is rejected at
        // compose time now (an `*alias` must name an anchor already defined in the
        // document), so a document can no longer build a cyclic AST. The alias-hop
        // depth cap remains as defense-in-depth for a cycle constructed directly:
        // build one by hand and confirm expansion terminates rather than recursing
        // forever. The larger alias-bomb class is bounded by the shared node budget
        // of an `AnchorMap`, see the alias bomb tests below.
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
        node.anchor = Some("x".to_owned());
        let map = build_anchor_map(std::slice::from_ref(&node));
        assert_eq!(map.definition_of(&node), Some(0));
        let YamlNodeKind::Mapping(pairs) = &node.kind else {
            unreachable!()
        };
        let (definition, _) = map.resolve(&pairs[0].1).expect("alias resolves");
        assert!(!map.expansion_is_whole(definition));
        assert_eq!(map.expanded_len(), 1);

        // And the composer refuses the same structure from a document.
        assert!(compose("a: &x\n  self: *x\n").is_err());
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
        let mut limits = ExpansionLimits::new();
        assert!(matches!(
            expand_aliases(&alias, &refs, 0, &mut limits).kind,
            YamlNodeKind::Null
        ));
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
    fn anchor_map_indexes_and_expands_nothing_until_needed() {
        let r = roots(&format!("{}z: 1\n", billion_laughs(9)));
        let map = build_anchor_map(&r);

        // A node without an anchor needs no index to tell it is no definition.
        assert_eq!(map.definition_of(at(&r, &[key("z")])), None);
        assert!(map.resolve(at(&r, &[key("z")])).is_none());
        assert!(!map.is_indexed());

        // A definition converted from the document has no expansion to be cut.
        assert!((0..9).all(|definition| map.expansion_is_whole(definition)));
        assert_eq!(map.expanded_len(), 0);

        let (_, expansion) = map
            .resolve(at(&r, &[key("a1"), PathSeg::Index(0)]))
            .expect("alias resolves");
        assert!(matches!(expansion.kind, YamlNodeKind::Sequence(_)));
        assert_eq!(map.expanded_len(), 1);
    }

    #[test]
    fn an_unread_alias_bomb_does_not_spend_the_budget() {
        let r = roots(&format!("{}ok: &o {{v: 1}}\nr: *o\n", billion_laughs(9)));
        let map = build_anchor_map(&r);
        let (definition, expansion) = map.resolve(at(&r, &[key("r")])).expect("alias resolves");
        assert!(map.expansion_is_whole(definition));
        let YamlNodeKind::Mapping(pairs) = &expansion.kind else {
            panic!("expected a mapping, got {:?}", expansion.kind);
        };
        assert_eq!(scalar_text(&pairs[0].1), "1");
    }

    #[test]
    fn an_alias_that_reaches_the_bomb_is_cut_short() {
        let r = roots(&format!("{}top: *a8\n", billion_laughs(9)));
        let map = build_anchor_map(&r);
        let (definition, _) = map.resolve(at(&r, &[key("top")])).expect("alias resolves");
        assert!(!map.expansion_is_whole(definition));

        // The budget is shared by everything this map expands, so the next
        // alias into the bomb gets nothing at all.
        let (inner, expansion) = map
            .resolve(at(&r, &[key("a8"), PathSeg::Index(0)]))
            .expect("alias resolves");
        assert!(!map.expansion_is_whole(inner));
        assert!(matches!(expansion.kind, YamlNodeKind::Null));
    }

    #[test]
    fn a_redefined_copy_inside_a_lazy_expansion_is_its_definition() {
        let r = roots("a: &x 1\ny: &y [&x 2, *x]\nz: *y\n");
        let map = build_anchor_map(&r);
        let second = map
            .definition_of(at(&r, &[key("y"), PathSeg::Index(0)]))
            .expect("a definition");

        let (_, expansion) = map.resolve(at(&r, &[key("z")])).expect("alias resolves");
        let YamlNodeKind::Sequence(items) = &expansion.kind else {
            panic!("expected a sequence");
        };
        assert_eq!(scalar_text(&items[1]), "2");
        assert_eq!(map.definition_of(&items[0]), Some(second));
    }
}
