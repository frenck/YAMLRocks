//! The YAML merge key (`<<`): the one answer to "which entries does a mapping
//! with merge keys end up with", for every path that reads YAML into data.
//!
//! A merge follows PyYAML and ruamel.yaml. A key written in the mapping wins
//! over a merged one, and an earlier merge source wins over a later one: a
//! source only brings in keys the mapping does not have yet. A source that
//! repeats a key brings in its last value, the value it has as data. A list
//! of sources merges each in order, and a nested list merges as one. What a
//! merge cannot fold (a scalar, or whatever a tag handler made of a source
//! that is not a mapping or a list) is kept under one literal `<<` key, in
//! document order, unless a written or merged-in `"<<"` key holds that slot
//! already: that one is data, and wins.
//!
//! The rules live here in two formulations, held to each other by a test:
//!
//! - [`Merge`] builds the merged mapping. It copies the entries of each source,
//!   already flattened, into the mapping merging it.
//! - [`ranked_entries`] only looks at it, for a view of a document that stays
//!   as it is. It meets each source once, where `Merge` would copy a chain of
//!   mappings that each merge the one before over and over, and ranks the
//!   entries instead.
//!
//! `Merge` is generic over the tree it merges through [`MergeTree`]. Each tree
//! says what counts as one key, and holds the entries the way its result wants
//! them:
//!
//! - The fast path merges its `Value` trees (`crate::decode::merge`) and the
//!   schema validator the AST as `loads()` would see it, both into
//!   [`SignedEntries`]. Keys compare by the identity the duplicate-key check
//!   uses ([`crate::scalar_key::ScalarKey`]), so a merge agrees with that
//!   check on what counts as one key. That identity follows the `dict` the
//!   mapping becomes, with the exceptions `crate::scalar_key` documents: a
//!   repeated `.nan` is one key, and a very long decimal big integer only
//!   equals another decimal spelling of itself.
//! - The reads that merge Python objects (`crate::ffi::convert::merge`): the
//!   AST reads, and a fast path mapping whose merge waits for a tag handler.
//!   They merge straight into the `dict` they return, so keys compare as it
//!   compares them, and a key a handler made compares as Python sees it.

mod walk;

pub(crate) use walk::{ranked_entries, Kept, RankedEntries, RankedEntry, WalkSource, WalkTree};

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::hash::Hash;

use crate::fallible::OutOfMemory;

/// What the value of a `<<` key is, to a merge.
pub(crate) enum MergeSource<N, E, L, P> {
    /// A mapping, by its entries, its own merges already applied.
    Mapping(E),
    /// A list of merge sources, merged in order. `place` is where the list
    /// sits, for the tree to put the leftovers of its items at.
    List { items: L, place: P },
    /// Nothing to merge: an empty (null) value contributes nothing.
    Nothing,
    /// A value a merge cannot fold, kept under the literal `<<` key.
    Unmergeable(N),
}

/// What a merge source of the tree `T` reads as.
pub(crate) type SourceOf<T> = MergeSource<
    <T as MergeTree>::Node,
    <T as MergeTree>::Entries,
    <T as MergeTree>::Items,
    <T as MergeTree>::Place,
>;

/// A tree a merge works on: how to read a merge source, and the entries of
/// the merged mapping so far, in order, each key once.
pub(crate) trait MergeTree {
    /// A node of the tree, as the merge moves it around: an owned value, or a
    /// cheap handle on a node of a tree that stays as it is.
    type Node: Clone;
    /// The entries of a mapping merge source, read with
    /// [`next_entry`](MergeTree::next_entry).
    type Entries;
    /// The items of a list of merge sources.
    type Items: IntoIterator<Item = Self::Node>;
    /// Where a list of merge sources sits (see [`MergeSource::List`]).
    type Place;
    /// What can go wrong working on the tree. A tree in memory cannot fail
    /// ([`std::convert::Infallible`]); Python objects can.
    type Error;

    /// What the `<<` value `value` merges as. The entries of a mapping are
    /// all [added](MergeTree::add) before the next source is asked for, so a
    /// tree whose sources can repeat a key starts a new one here.
    fn source(&mut self, value: Self::Node) -> Result<SourceOf<Self>, Self::Error>;

    /// The next entry of a mapping source, until there is none.
    #[allow(clippy::type_complexity)]
    fn next_entry(
        &mut self,
        entries: &mut Self::Entries,
    ) -> Result<Option<(Self::Node, Self::Node)>, Self::Error>;

    /// Give `key` the value `value`, whether the mapping holds the key or
    /// not. A key it holds stays where it is.
    fn put(&mut self, key: Self::Node, value: Self::Node) -> Result<(), Self::Error>;

    /// Add an entry of the current source at the end, unless the mapping
    /// holds its key already. A key the same source repeats is the exception:
    /// it takes the new value, the one it has as data.
    fn add(&mut self, key: Self::Node, value: Self::Node) -> Result<(), Self::Error>;

    /// Add the entry at the end, unless the mapping holds its key already,
    /// whatever brought that in. Says whether it was added.
    fn add_if_absent(&mut self, key: Self::Node, value: Self::Node) -> Result<bool, Self::Error>;

    /// Whether two keys are one key to the mapping.
    fn is_same_key(&mut self, one: &Self::Node, other: &Self::Node) -> Result<bool, Self::Error>;

    /// The leftovers of a list of merge sources, kept as one list.
    fn leftover_list(
        &mut self,
        items: Vec<Self::Node>,
        place: Self::Place,
    ) -> Result<Self::Node, Self::Error>;

    /// Add the leftover `more` of a later merge to what the mapping holds
    /// under the literal `<<` key `literal`, into one list in document order.
    /// A list of leftovers is flattened one level, so repeated `<<` keys and
    /// the list form keep the same shape.
    fn join_leftovers(&mut self, literal: &Self::Node, more: Self::Node)
        -> Result<(), Self::Error>;
}

/// The merge of one mapping in progress. A reader hands it the entries of the
/// mapping in document order: a written one to [`write`](Merge::write), the
/// value of a `<<` key to [`merge`](Merge::merge). Every key then sits where
/// it first appeared, the entries a merge brings in at the `<<` key.
pub(crate) struct Merge<'t, T: MergeTree> {
    /// The tree merged on, which holds the result.
    tree: &'t mut T,
    /// The literal `<<` key, while what the mapping holds under it are the
    /// leftovers of its merges.
    leftovers_at: Option<T::Node>,
}

impl<'t, T: MergeTree> Merge<'t, T> {
    pub(crate) fn new(tree: &'t mut T) -> Self {
        Self {
            tree,
            leftovers_at: None,
        }
    }

    /// Place a key written in the mapping. It wins over a merged-in key with
    /// its value, in that key's position, and a repeated written key keeps
    /// its last value at its first position.
    pub(crate) fn write(&mut self, key: T::Node, value: T::Node) -> Result<(), T::Error> {
        // A written `"<<"` takes over the leftovers' slot; it is data from
        // here on, so later leftovers must not join it.
        if let Some(literal) = &self.leftovers_at {
            if self.tree.is_same_key(literal, &key)? {
                self.leftovers_at = None;
            }
        }

        self.tree.put(key, value)
    }

    /// Merge `value`, the value of a `<<` key, and keep what it cannot fold
    /// under the literal `<<` key, which `literal` reads when it is needed.
    ///
    /// The first leftover claims that key, unless a written or merged-in
    /// `"<<"` holds it already: that one is data and wins, and the leftover
    /// is dropped rather than corrupting it.
    pub(crate) fn merge(
        &mut self,
        value: T::Node,
        literal: impl FnOnce() -> Result<T::Node, T::Error>,
    ) -> Result<(), T::Error> {
        let Some(leftover) = self.fold(value)? else {
            return Ok(());
        };
        if let Some(literal) = &self.leftovers_at {
            return self.tree.join_leftovers(literal, leftover);
        }

        let literal = literal()?;
        if self.tree.add_if_absent(literal.clone(), leftover)? {
            self.leftovers_at = Some(literal);
        }
        Ok(())
    }

    /// Bring in what `value` merges, returning what it could not fold.
    fn fold(&mut self, value: T::Node) -> Result<Option<T::Node>, T::Error> {
        match self.tree.source(value)? {
            MergeSource::Mapping(mut entries) => {
                while let Some((key, value)) = self.tree.next_entry(&mut entries)? {
                    self.tree.add(key, value)?;
                }
                Ok(None)
            }
            // A list keeps the leftovers of its items, so a mergeable item
            // is not also kept and every leftover is. A nested list recurses
            // here, as deep as the nesting cap, so each level grows the stack
            // on demand (see [`crate::stack`]).
            MergeSource::List { items, place } => crate::stack::guard(|| {
                let mut leftovers = Vec::new();
                for item in items {
                    if let Some(leftover) = self.fold(item)? {
                        leftovers.push(leftover);
                    }
                }

                if leftovers.is_empty() {
                    return Ok(None);
                }
                self.tree.leftover_list(leftovers, place).map(Some)
            }),
            MergeSource::Nothing => Ok(None),
            MergeSource::Unmergeable(value) => Ok(Some(value)),
        }
    }
}

/// The entries of a merged mapping for a tree in memory, each key found by
/// its signature: two keys are one key exactly when their signatures are
/// equal.
///
/// What an operation leaves out it hands back. A node can be as deep as the
/// nesting cap, so a tree that owns its nodes has to free them without
/// recursing.
///
/// An entry there is no memory left for is left out too, and handed back like
/// the others. [`SignedEntries::into_entries`] then reports it.
pub(crate) struct SignedEntries<S, N> {
    entries: Vec<(N, N)>,
    /// The position of each key placed so far, by its signature, so
    /// membership is O(1) rather than a linear scan (a single `<<` over a
    /// large mapping would otherwise be quadratic).
    positions: HashMap<S, usize, ahash::RandomState>,
    /// Where the entries of the merge source being merged start. Entries are
    /// only ever appended, so an entry at or past it came from that source.
    source_start: usize,
    /// Whether an entry got lost for want of memory.
    out_of_memory: bool,
}

impl<S: Eq + Hash, N> SignedEntries<S, N> {
    /// No entries yet, with room for `capacity` of them.
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        let mut entries = Self {
            entries: Vec::new(),
            positions: HashMap::default(),
            source_start: 0,
            out_of_memory: false,
        };
        entries.reserve(capacity);
        entries
    }

    /// The entries placed, and the error when some are missing.
    pub(crate) fn into_entries(self) -> (Vec<(N, N)>, Result<(), OutOfMemory>) {
        let complete = if self.out_of_memory {
            Err(OutOfMemory)
        } else {
            Ok(())
        };
        (self.entries, complete)
    }

    /// Make room for `additional` more entries. Without the memory for it,
    /// nothing more is placed.
    #[cold]
    #[inline(never)]
    fn reserve(&mut self, additional: usize) {
        self.out_of_memory |= self.entries.try_reserve(additional).is_err()
            || self.positions.try_reserve(additional).is_err();
    }

    /// Whether one more entry fits, after growing if it needs to.
    #[inline(always)]
    fn has_room(&mut self) -> bool {
        let full = self.entries.len() == self.entries.capacity()
            || self.positions.len() == self.positions.capacity();
        if full && !self.out_of_memory {
            self.reserve(1);
        }
        !self.out_of_memory
    }

    /// Record an entry that got lost before it could be placed, for one a
    /// caller had no memory to sign.
    pub(crate) fn fail(&mut self) {
        self.out_of_memory = true;
    }

    /// The `expected` entries of one merge source follow. Makes room for them
    /// at once, rather than growing as they come.
    pub(crate) fn start_source(&mut self, expected: usize) {
        self.reserve(expected);
        self.source_start = self.entries.len();
    }

    /// See [`MergeTree::put`]. Hands back the key and value a held key left
    /// over.
    #[must_use]
    #[inline(always)]
    pub(crate) fn put(&mut self, signature: S, key: N, value: N) -> Option<(N, N)> {
        if !self.has_room() {
            return Some((key, value));
        }

        match self.positions.entry(signature) {
            Entry::Vacant(position) => {
                position.insert(self.entries.len());
                self.entries.push((key, value));
                None
            }
            Entry::Occupied(position) => {
                let held = &mut self.entries[*position.get()].1;
                Some((key, std::mem::replace(held, value)))
            }
        }
    }

    /// Whether the key `signature` signs is held.
    pub(crate) fn holds(&self, signature: &S) -> bool {
        self.positions.contains_key(signature)
    }

    /// Add an entry at the end whatever its key is, for a key that signs like
    /// a held one but may still be a key of its own.
    pub(crate) fn push(&mut self, key: N, value: N) {
        if self.has_room() {
            self.entries.push((key, value));
        }
    }

    /// See [`MergeTree::add`]. Hands back what it left out: the entry when
    /// its key was held, or the value a repeat replaced.
    #[must_use]
    #[inline(always)]
    pub(crate) fn add(&mut self, signature: S, key: N, value: N) -> Option<(N, N)> {
        if !self.has_room() {
            return Some((key, value));
        }

        match self.positions.entry(signature) {
            Entry::Vacant(position) => {
                position.insert(self.entries.len());
                self.entries.push((key, value));
                None
            }
            Entry::Occupied(position) if *position.get() >= self.source_start => {
                let held = &mut self.entries[*position.get()].1;
                Some((key, std::mem::replace(held, value)))
            }
            // Placed by a written key or an earlier source, which wins.
            Entry::Occupied(_) => Some((key, value)),
        }
    }

    /// See [`MergeTree::add_if_absent`]. Hands back the entry when its key was
    /// held.
    #[must_use]
    pub(crate) fn add_if_absent(&mut self, signature: S, key: N, value: N) -> Option<(N, N)> {
        if !self.has_room() {
            return Some((key, value));
        }

        match self.positions.entry(signature) {
            Entry::Vacant(position) => {
                position.insert(self.entries.len());
                self.entries.push((key, value));
                None
            }
            Entry::Occupied(_) => Some((key, value)),
        }
    }

    /// The value held under the key `signature` signs, if it is held.
    pub(crate) fn value_mut(&mut self, signature: &S) -> Option<&mut N> {
        let position = *self.positions.get(signature)?;
        Some(&mut self.entries[position].1)
    }
}
