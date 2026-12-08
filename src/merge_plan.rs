//! The YAML merge key (`<<`): the one answer to "which entries does a mapping
//! with merge keys end up with", for the fast path and the schema validator.
//!
//! A merge follows PyYAML and ruamel.yaml. A key written in the mapping wins
//! over a merged one, and an earlier merge source wins over a later one: a
//! source only brings in keys the mapping does not have yet. A source that
//! repeats a key brings in its last value, the value it has as data. A list
//! of sources merges each in order, and a nested list merges as one. What a
//! merge cannot fold (a scalar, a node under a tag a handler resolves) is
//! kept under one literal `<<` key, in document order, unless a written or
//! merged-in `"<<"` key holds that slot already: that one is data, and wins.
//!
//! Keys compare by the identity the duplicate-key check uses
//! ([`crate::scalar_key::ScalarKey`], signed as a [`KeySignature`]), so a
//! merge agrees with that check on what counts as one key. That identity
//! follows the `dict` the mapping becomes, with the exceptions
//! `crate::scalar_key` documents: a repeated `.nan` is one key, a timestamp
//! compares by its ISO text, and a very long decimal big integer only equals
//! another decimal spelling of itself.
//!
//! The algorithm lives here once, generic over the tree it reads through
//! [`MergeTree`]: the fast path merges `Value` trees with it and the schema
//! validator merges the AST as `loads()` would see it. The annotated and
//! include loads still merge Python objects on their own
//! (`crate::roundtrip::value`); they move onto this plan in a later step.

use std::collections::hash_map::Entry;
use std::collections::HashMap;

use crate::decode::key_signature::KeySignature;

/// What the value of a `<<` key is, to a merge.
pub(crate) enum MergeSource<N, E, P> {
    /// A mapping, by its entries, its own merges already applied.
    Mapping(E),
    /// A list of merge sources, merged in order. `place` is where the list
    /// sits, for the tree to put the leftovers of its items at.
    List { items: Vec<N>, place: P },
    /// Nothing to merge: an empty (null) value contributes nothing.
    Nothing,
    /// A value a merge cannot fold, kept under the literal `<<` key.
    Unmergeable(N),
}

/// A tree a merge reads: how to tell a merge key, sign a key, read a merge
/// source and build the literal `<<` key and its leftovers.
pub(crate) trait MergeTree {
    /// A node of the tree, as the merge moves it around: an owned value, or a
    /// cheap handle on a node of a tree that stays as it is.
    type Node;
    /// The entries of a mapping merge source.
    type Entries: IntoIterator<Item = (Self::Node, Self::Node)>;
    /// Where a list of merge sources sits (see [`MergeSource::List`]).
    type Place;

    /// Whether `key` is a merge key (a plain `<<`, or one tagged `!!merge`).
    fn is_merge_key(&self, key: &Self::Node) -> bool;

    /// The signature of the mapping key `key`.
    fn sign(&mut self, key: &Self::Node) -> KeySignature;

    /// What the `<<` value `value` merges as.
    fn source(&mut self, value: Self::Node) -> MergeSource<Self::Node, Self::Entries, Self::Place>;

    /// The literal `<<` key that keeps what the merge at `merge_key` could not
    /// fold.
    fn literal_merge_key(&mut self, merge_key: &Self::Node) -> Self::Node;

    /// The leftovers of a list of merge sources, kept as one list.
    fn leftover_list(&mut self, items: Vec<Self::Node>, place: Self::Place) -> Self::Node;

    /// Add the leftover `more` of a later merge to what `kept` holds under the
    /// literal `<<` key, into one list in document order. A list of leftovers
    /// is flattened one level, so repeated `<<` keys and the list form keep
    /// the same shape.
    fn join_leftovers(&mut self, kept: &mut Self::Node, more: Self::Node);

    /// Let go of a node the merge leaves out. A node can be as deep as the
    /// nesting cap, so a tree that owns its nodes frees them without
    /// recursing.
    fn discard(&mut self, node: Self::Node) {
        drop(node);
    }
}

/// Where a key placed so far lives.
#[derive(Clone, Copy)]
enum Slot {
    /// At this position in the merge's entries.
    At(usize),
    /// A written key the merge does not hold, because the caller keeps the
    /// written entries itself (see [`merged_in`]). It blocks merged-in keys
    /// like any written key, but has no entry.
    WrittenElsewhere,
}

/// Apply the merge keys of the mapping `pairs`, read through `tree`, and
/// return every entry in document order: a key at the position it first
/// appeared at, a merge's entries at the position of its `<<` key. A key
/// written more than once holds its last value, as the `dict` does.
pub(crate) fn merge_mapping<T: MergeTree>(
    tree: &mut T,
    pairs: impl ExactSizeIterator<Item = (T::Node, T::Node)>,
) -> Vec<(T::Node, T::Node)> {
    let mut merge = Merge::new(tree, pairs.len());
    for (key, value) in pairs {
        if !merge.tree.is_merge_key(&key) {
            merge.add_written(key, value);
            continue;
        }

        if let Some(unmerged) = merge.merge(value) {
            merge.keep(&key, unmerged);
        }
    }
    merge.entries
}

/// Apply the merge keys of the mapping `pairs`, read through `tree`, and
/// return only the entries the merges add (and the literal `<<` key holding
/// their leftovers), in the order they were added. For a reader that takes
/// the written entries as they are, so the merge does not keep them.
///
/// Every written key is placed before any merge runs, so a merge never
/// brings in a key the mapping writes, wherever it writes it, and a written
/// `"<<"` key holds the leftovers' slot from the start.
pub(crate) fn merged_in<T: MergeTree>(
    tree: &mut T,
    pairs: &[(T::Node, T::Node)],
) -> Vec<(T::Node, T::Node)>
where
    T::Node: Clone,
{
    let mut merge = Merge::new(tree, 0);
    for (key, _) in pairs {
        if !merge.tree.is_merge_key(key) {
            let signature = merge.tree.sign(key);
            merge.slots.insert(signature, Slot::WrittenElsewhere);
        }
    }

    for (key, value) in pairs {
        if !merge.tree.is_merge_key(key) {
            continue;
        }

        if let Some(unmerged) = merge.merge(value.clone()) {
            merge.keep(key, unmerged);
        }
    }

    merge.entries
}

/// A merge of one mapping in progress.
struct Merge<'t, T: MergeTree> {
    tree: &'t mut T,
    entries: Vec<(T::Node, T::Node)>,
    /// The position of each key placed so far, by its signature, so
    /// membership is O(1) rather than a linear scan (a single `<<` over a
    /// large mapping would otherwise be quadratic). A written key the merge
    /// does not hold is [`Slot::WrittenElsewhere`].
    slots: HashMap<KeySignature, Slot, ahash::RandomState>,
    /// Where the entries of the merge source being merged start. Entries are
    /// only ever appended, so an entry at or past it came from that source.
    source_start: usize,
    /// The position of the literal `<<` key holding the leftovers, tracked
    /// apart from `slots` so a later leftover joins it without a signature
    /// lookup that a written `"<<"` key could hold.
    kept_at: Option<usize>,
}

impl<'t, T: MergeTree> Merge<'t, T> {
    fn new(tree: &'t mut T, capacity: usize) -> Self {
        Self {
            tree,
            entries: Vec::with_capacity(capacity),
            slots: HashMap::default(),
            source_start: 0,
            kept_at: None,
        }
    }

    /// Place a key written in the mapping. It wins over a merged-in key with
    /// its value, in that key's position, and a repeated written key keeps
    /// its last value at its first position.
    fn add_written(&mut self, key: T::Node, value: T::Node) {
        match self.slots.entry(self.tree.sign(&key)) {
            Entry::Vacant(slot) => {
                slot.insert(Slot::At(self.entries.len()));
                self.entries.push((key, value));
            }
            Entry::Occupied(slot) => {
                // Only `merged_in` places a written key it does not hold, and
                // it never comes here.
                let Slot::At(index) = *slot.get() else {
                    unreachable!("a written key the merge does not hold");
                };
                let replaced = std::mem::replace(&mut self.entries[index].1, value);
                self.tree.discard(replaced);
                self.tree.discard(key);

                // A written `"<<"` took over the leftovers' slot; it is data
                // now, so later leftovers must not join it.
                if self.kept_at == Some(index) {
                    self.kept_at = None;
                }
            }
        }
    }

    /// Merge the `<<` value `value`, returning what it could not fold.
    fn merge(&mut self, value: T::Node) -> Option<T::Node> {
        match self.tree.source(value) {
            MergeSource::Mapping(entries) => {
                self.source_start = self.entries.len();
                for (key, value) in entries {
                    self.add_merged(key, value);
                }
                None
            }
            // A list keeps the leftovers of its items, so a mergeable item
            // is not also kept and every leftover is. A nested list recurses
            // here, as deep as the nesting cap, so each level grows the stack
            // on demand (see [`crate::stack`]).
            MergeSource::List { items, place } => crate::stack::guard(|| {
                let leftovers: Vec<T::Node> = items
                    .into_iter()
                    .filter_map(|item| self.merge(item))
                    .collect();
                (!leftovers.is_empty()).then(|| self.tree.leftover_list(leftovers, place))
            }),
            MergeSource::Nothing => None,
            MergeSource::Unmergeable(value) => Some(value),
        }
    }

    /// Bring in an entry of the merge source being merged, unless its key is
    /// already placed. A key the same source repeats takes its last value.
    fn add_merged(&mut self, key: T::Node, value: T::Node) {
        match self.slots.entry(self.tree.sign(&key)) {
            Entry::Vacant(slot) => {
                slot.insert(Slot::At(self.entries.len()));
                self.entries.push((key, value));
            }
            Entry::Occupied(slot) => match *slot.get() {
                Slot::At(index) if index >= self.source_start => {
                    let replaced = std::mem::replace(&mut self.entries[index].1, value);
                    self.tree.discard(replaced);
                    self.tree.discard(key);
                }
                // Placed by a written key or an earlier source, which wins.
                Slot::At(_) | Slot::WrittenElsewhere => {
                    self.tree.discard(key);
                    self.tree.discard(value);
                }
            },
        }
    }

    /// Keep what the merge at `merge_key` could not fold under the literal
    /// `<<` key. The first leftover claims that key, unless a written or
    /// merged-in `"<<"` holds it already: that one is data and wins, and the
    /// leftover is dropped rather than corrupting it.
    fn keep(&mut self, merge_key: &T::Node, unmerged: T::Node) {
        if let Some(index) = self.kept_at {
            self.tree
                .join_leftovers(&mut self.entries[index].1, unmerged);
            return;
        }

        let literal = self.tree.literal_merge_key(merge_key);
        match self.slots.entry(self.tree.sign(&literal)) {
            Entry::Vacant(slot) => {
                let index = self.entries.len();
                slot.insert(Slot::At(index));
                self.kept_at = Some(index);
                self.entries.push((literal, unmerged));
            }
            Entry::Occupied(_) => {
                self.tree.discard(literal);
                self.tree.discard(unmerged);
            }
        }
    }
}
