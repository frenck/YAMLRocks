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
//! Keys compare by their [`KeySignature`], so a merge agrees with the
//! duplicate-key check and with the `dict` the mapping becomes on what counts
//! as one key.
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
    let capacity = pairs.len();
    Merge::new(tree, capacity, true).run(pairs)
}

/// Apply the merge keys of the mapping `pairs`, read through `tree`, and
/// return only the entries the merges add (and the literal `<<` key holding
/// their leftovers), in the order they were added. For a reader that takes
/// the written entries as they are, so the merge does not keep them.
pub(crate) fn merged_in<T: MergeTree>(
    tree: &mut T,
    pairs: impl Iterator<Item = (T::Node, T::Node)>,
) -> Vec<(T::Node, T::Node)> {
    Merge::new(tree, 0, false).run(pairs)
}

/// A merge of one mapping in progress.
struct Merge<'t, T: MergeTree> {
    tree: &'t mut T,
    /// Whether `entries` holds the written entries too, or only what the
    /// merges add (see [`merged_in`]).
    keep_written: bool,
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
    /// The merged-in entries a later written key took over, when the caller
    /// keeps the written entries (see [`merged_in`]): they are the written
    /// key's now, so they are left out.
    taken_over: Vec<usize>,
}

impl<'t, T: MergeTree> Merge<'t, T> {
    fn new(tree: &'t mut T, capacity: usize, keep_written: bool) -> Self {
        Self {
            tree,
            keep_written,
            entries: Vec::with_capacity(capacity),
            slots: HashMap::default(),
            source_start: 0,
            kept_at: None,
            taken_over: Vec::new(),
        }
    }

    /// Merge the mapping `pairs` and return its entries (see
    /// [`merge_mapping`] and [`merged_in`]).
    fn run(mut self, pairs: impl Iterator<Item = (T::Node, T::Node)>) -> Vec<(T::Node, T::Node)> {
        for (key, value) in pairs {
            if !self.tree.is_merge_key(&key) {
                self.add_written(key, value);
                continue;
            }

            if let Some(unmerged) = self.merge(value) {
                self.keep(&key, unmerged);
            }
        }

        if self.taken_over.is_empty() {
            return self.entries;
        }

        let mut left_out = vec![false; self.entries.len()];
        for index in self.taken_over {
            left_out[index] = true;
        }
        self.entries
            .into_iter()
            .zip(left_out)
            .filter_map(|(entry, left_out)| (!left_out).then_some(entry))
            .collect()
    }

    /// Place a key written in the mapping. It wins over a merged-in key with
    /// its value, in that key's position, and a repeated written key keeps
    /// its last value at its first position.
    fn add_written(&mut self, key: T::Node, value: T::Node) {
        match self.slots.entry(self.tree.sign(&key)) {
            Entry::Vacant(slot) if self.keep_written => {
                slot.insert(Slot::At(self.entries.len()));
                self.entries.push((key, value));
            }
            Entry::Vacant(slot) => {
                slot.insert(Slot::WrittenElsewhere);
                self.tree.discard(key);
                self.tree.discard(value);
            }
            Entry::Occupied(slot) => {
                let Slot::At(index) = *slot.get() else {
                    // A repeated written key the caller keeps itself.
                    self.tree.discard(key);
                    self.tree.discard(value);
                    return;
                };

                // A written `"<<"` took over the leftovers' slot; it is data
                // now, so later leftovers must not join it.
                if self.kept_at == Some(index) {
                    self.kept_at = None;
                }

                if self.keep_written {
                    let replaced = std::mem::replace(&mut self.entries[index].1, value);
                    self.tree.discard(replaced);
                    self.tree.discard(key);
                } else {
                    *slot.into_mut() = Slot::WrittenElsewhere;
                    self.taken_over.push(index);
                    self.tree.discard(key);
                    self.tree.discard(value);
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
