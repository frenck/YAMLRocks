//! The merge rules for a reader that looks at a tree without building
//! anything: one walk over a mapping and everything it merges.
//!
//! [`Merge`](super::Merge) settles a key when it copies an entry over, so a
//! chain of mappings, each merging the one before, copies its first keys once
//! per link. The walk settles nothing. It meets each mapping once, in the order
//! the copies would, and gives every entry a rank: of the entries with one key,
//! the lowest rank is the one the merged mapping holds. An entry written in a
//! mapping outranks all that mapping merges, an earlier source outranks a later
//! one, and within one mapping the last repeat of a key wins.
//!
//! What a mapping's merges cannot fold is an entry too, under the literal `<<`
//! key. It ranks after everything the merge value that left it brought in, so a
//! written or merged-in `"<<"` beats it, and it needs no rule of its own.
//!
//! The walk compares no keys, so what counts as one key is up to its reader.

use std::collections::HashMap;
use std::rc::Rc;

use super::MergeSource;

/// A tree the walk reads where it is.
pub(crate) trait WalkTree<'a> {
    /// A node of the tree. The walk only borrows it.
    type Node: 'a;

    /// Whether `key` is a merge key (`<<`), not a literal `"<<"`.
    fn is_merge_key(&self, key: &'a Self::Node) -> bool;

    /// The node `value` reads as: an alias as its definition. One node is one
    /// source, however many aliases merge it.
    fn definition(&self, value: &'a Self::Node) -> &'a Self::Node;

    /// What `value`, which [`definition`](WalkTree::definition) returned,
    /// merges as.
    fn source(&self, value: &'a Self::Node) -> WalkSource<'a, Self::Node>;
}

/// What a merge source reads as in place.
pub(crate) type WalkSource<'a, N> = MergeSource<&'a N, &'a [(N, N)], &'a [N], ()>;

/// An entry the walk met.
pub(crate) struct RankedEntry<'a, N> {
    /// The key node. For what did not merge, the merge key it was left under.
    pub(crate) key: &'a N,
    /// The value, as written.
    pub(crate) value: &'a N,
    /// Where the entry is in the mapping it is written in.
    pub(crate) position: usize,
    /// What the merged mapping holds instead of `value`: only a part of it, or
    /// a list that gathers what several merge values left over.
    pub(crate) kept: Option<Kept<'a, N>>,
    /// Whether the entry is what a merge could not fold, kept under `<<`,
    /// rather than one written as such.
    pub(crate) leftover: bool,
    /// Whether the entry is written in another mapping than the one read,
    /// which a merge brings in.
    pub(crate) merged: bool,
    /// The entry with the lowest rank wins its key. No two ranks are equal.
    pub(crate) rank: usize,
}

/// The `wanted` entries the mapping `pairs` of `tree` has or merges, in the
/// order the merged mapping would first meet them. A key that repeats is in
/// here each time.
///
/// A lookup wants the entries with one key, so it collects next to nothing,
/// however large the mapping. What a leftover holds ([`RankedEntry::kept`]) is
/// not known yet when `wanted` sees it.
///
/// Takes time linear in the mappings and lists it reaches: a source merged
/// again has no new key to give, so it is read once, and so is one that merges
/// itself.
pub(crate) fn ranked_entries<'a, T: WalkTree<'a>>(
    tree: &T,
    pairs: &'a [(T::Node, T::Node)],
    wanted: impl Fn(&RankedEntry<'a, T::Node>) -> bool,
) -> RankedEntries<'a, T::Node> {
    let mut walk = Walk {
        tree,
        root: pairs,
        wanted,
        entries: Vec::new(),
        next_rank: 0,
        leftovers: HashMap::default(),
    };
    walk.mapping(pairs);
    RankedEntries(walk.entries)
}

/// The entries [`ranked_entries`] met.
pub(crate) struct RankedEntries<'a, N>(Vec<RankedEntry<'a, N>>);

impl<'a, N> RankedEntries<'a, N> {
    /// The entry the merged mapping holds, when all of these have one key.
    pub(crate) fn winner(self) -> Option<RankedEntry<'a, N>> {
        self.0.into_iter().min_by_key(|entry| entry.rank)
    }

    /// These entries, a winner ahead of the entries it beats.
    pub(crate) fn by_rank(mut self) -> Vec<RankedEntry<'a, N>> {
        self.0.sort_unstable_by_key(|entry| entry.rank);
        self.0
    }

    /// The entries of the merged mapping, in its order, when nothing was left
    /// out of these: each key once, where it was first met, with the value of
    /// the entry that wins it.
    ///
    /// `place` is asked for the place of each key in turn: the one it gave the
    /// same key before, or the place passed in, the next free one, for a key
    /// it has not seen.
    pub(crate) fn merged<E>(
        self,
        mut place: impl FnMut(&'a N, usize) -> Result<usize, E>,
    ) -> Result<Vec<RankedEntry<'a, N>>, E> {
        let mut merged: Vec<RankedEntry<'a, N>> = Vec::with_capacity(self.0.len());
        for entry in self.0 {
            let place = place(entry.key, merged.len())?;
            match merged.get_mut(place) {
                None => merged.push(entry),
                Some(held) if entry.rank < held.rank => *held = entry,
                Some(_) => {}
            }
        }
        Ok(merged)
    }
}

struct Walk<'t, 'a, T: WalkTree<'a>, F> {
    tree: &'t T,
    /// The mapping read. One that merges itself is met again, as a source.
    root: &'a [(T::Node, T::Node)],
    wanted: F,
    entries: Vec<RankedEntry<'a, T::Node>>,
    /// The lowest rank not given out yet.
    next_rank: usize,
    /// What each source reached so far leaves over, by its address. A source
    /// still being read is in here as leaving nothing, which is what one that
    /// merges itself adds to itself.
    leftovers: HashMap<*const T::Node, Option<Kept<'a, T::Node>>, ahash::RandomState>,
}

impl<'a, T, F> Walk<'_, 'a, T, F>
where
    T: WalkTree<'a>,
    F: Fn(&RankedEntry<'a, T::Node>) -> bool,
{
    /// Meet the entries of the mapping `pairs`, and those of its merges where
    /// they are merged.
    fn mapping(&mut self, pairs: &'a [(T::Node, T::Node)]) {
        let merged = !std::ptr::eq(pairs, self.root);
        // The whole mapping ranks before what it merges, its last pair first.
        self.next_rank += pairs.len();
        let ranks_end = self.next_rank;

        // What the merges of this mapping leave over, and where the entry that
        // holds it went.
        let mut leftovers = Vec::new();
        let mut leftovers_at = None;
        for (index, (key, value)) in pairs.iter().enumerate() {
            let mut entry = RankedEntry {
                key,
                value,
                position: index,
                kept: None,
                leftover: false,
                merged,
                rank: ranks_end - index - 1,
            };
            if !self.tree.is_merge_key(key) {
                self.meet(entry);
                continue;
            }

            let Some(leftover) = self.source(value) else {
                continue;
            };

            // A value kept whole stays the value as written, an alias
            // included: reading it charges the alias what it expands to.
            let leftover = match leftover {
                Kept::Node(_) => Kept::Node(value),
                part => part,
            };
            if !leftovers.is_empty() {
                leftovers.push(leftover);
                continue;
            }

            // The first leftover gives the entry its place. Later ones join it.
            leftovers.push(leftover);
            entry.leftover = true;
            entry.rank = self.next_rank;
            self.next_rank += 1;
            leftovers_at = self.meet(entry);
        }

        if let Some(at) = leftovers_at {
            self.entries[at].kept = Kept::joined(leftovers);
        }
    }

    /// Collect `entry` when it is wanted. Returns where it went.
    fn meet(&mut self, entry: RankedEntry<'a, T::Node>) -> Option<usize> {
        if !(self.wanted)(&entry) {
            return None;
        }

        self.entries.push(entry);
        Some(self.entries.len() - 1)
    }

    /// Meet the entries the merge value `value` brings in, unless they were
    /// met before. Returns what of it does not merge.
    fn source(&mut self, value: &'a T::Node) -> Option<Kept<'a, T::Node>> {
        let value = self.tree.definition(value);
        let address = std::ptr::from_ref(value);
        if let Some(leftover) = self.leftovers.get(&address) {
            return leftover.clone();
        }

        self.leftovers.insert(address, None);
        // Recurses once per merge level over attacker-controlled depth.
        let leftover = crate::stack::guard(|| self.read_source(value));
        if leftover.is_some() {
            self.leftovers.insert(address, leftover.clone());
        }
        leftover
    }

    fn read_source(&mut self, value: &'a T::Node) -> Option<Kept<'a, T::Node>> {
        match self.tree.source(value) {
            MergeSource::Mapping(pairs) => {
                self.mapping(pairs);
                None
            }
            MergeSource::List { items, .. } => {
                // An item kept whole stays the item as written, not the
                // definition an alias leads to: reading it has to know it came
                // through an alias, which is charged what it expands to.
                let leftovers: Vec<_> = items
                    .iter()
                    .filter_map(|item| {
                        self.source(item).map(|leftover| match leftover {
                            Kept::Node(_) => Kept::Node(item),
                            part => part,
                        })
                    })
                    .collect();

                // A list that keeps every item whole is the list as written.
                let whole = leftovers.len() == items.len()
                    && leftovers.iter().all(|item| matches!(item, Kept::Node(_)));
                if leftovers.is_empty() {
                    None
                } else if whole {
                    Some(Kept::Node(value))
                } else {
                    Some(Kept::List(Rc::new(leftovers)))
                }
            }
            MergeSource::Nothing => None,
            MergeSource::Unmergeable(value) => Some(Kept::Node(value)),
        }
    }
}

/// What a merged mapping keeps under `<<` because it did not merge, in nodes of
/// the tree: a node as written, or a list built of such values.
///
/// The lists are shared, never copied: a merge list an alias repeats is read
/// once, and every place that repeats it holds the same list. Aliases can
/// repeat a list exponentially often (`a2: [*a1, *a1]`), so a copy each time
/// would build the whole merged value just to tell which keys a mapping has.
pub(crate) enum Kept<'a, N> {
    /// This node, as written.
    Node(&'a N),
    /// A list of these values.
    List(Rc<Vec<Kept<'a, N>>>),
    /// The list several kept values are joined into: the items of each part,
    /// flattened one level, in order.
    Joined(Rc<Vec<Kept<'a, N>>>),
}

impl<'a, N> Kept<'a, N> {
    /// What the mapping holds that kept `parts`, in order. `None` when that is
    /// nothing, or one node as written.
    fn joined(mut parts: Vec<Self>) -> Option<Self> {
        if parts.len() > 1 {
            return Some(Self::Joined(Rc::new(parts)));
        }
        parts.pop().filter(|part| !matches!(part, Self::Node(_)))
    }

    /// Move the items of this value's list into `pending`, when nothing else
    /// shares the list, so dropping this value no longer drops them.
    fn release_into(&mut self, pending: &mut Vec<Self>) {
        if let Self::List(items) | Self::Joined(items) = self {
            if let Ok(items) = Rc::try_unwrap(std::mem::take(items)) {
                pending.extend(items);
            }
        }
    }
}

/// Written out because a derived one would ask `N` to be `Clone` too.
impl<N> Clone for Kept<'_, N> {
    fn clone(&self) -> Self {
        match self {
            Self::Node(node) => Self::Node(node),
            Self::List(items) => Self::List(Rc::clone(items)),
            Self::Joined(parts) => Self::Joined(Rc::clone(parts)),
        }
    }
}

/// Lists nest as deep as merge lists do, which the input controls, so they
/// are freed one at a time instead of recursing.
impl<N> Drop for Kept<'_, N> {
    fn drop(&mut self) {
        let mut pending = Vec::new();
        self.release_into(&mut pending);
        while let Some(mut kept) = pending.pop() {
            kept.release_into(&mut pending);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::convert::Infallible;

    use super::{ranked_entries, Kept, RankedEntries, WalkSource, WalkTree};
    use crate::merge_plan::{Merge, MergeSource, MergeTree, SignedEntries, SourceOf};

    /// A node of a small tree, as written.
    enum Node {
        Null,
        Scalar(u32),
        Text(&'static str),
        MergeKey,
        List(Vec<Node>),
        Mapping(Vec<(Node, Node)>),
        /// The node at this position of the [`Anchors`].
        Alias(usize),
    }

    /// The nodes aliases refer to. Each refers only to the ones before it.
    struct Anchors(Vec<Node>);

    impl<'a> WalkTree<'a> for &'a Anchors {
        type Node = Node;

        fn is_merge_key(&self, key: &'a Node) -> bool {
            matches!(key, Node::MergeKey)
        }

        fn definition(&self, value: &'a Node) -> &'a Node {
            match value {
                Node::Alias(position) => self.definition(&self.0[*position]),
                _ => value,
            }
        }

        fn source(&self, value: &'a Node) -> WalkSource<'a, Node> {
            match value {
                Node::Null => MergeSource::Nothing,
                Node::List(items) => MergeSource::List { items, place: () },
                Node::Mapping(pairs) => MergeSource::Mapping(pairs),
                _ => MergeSource::Unmergeable(value),
            }
        }
    }

    /// A node as data, its merges applied.
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum Data {
        Null,
        Scalar(u32),
        Text(&'static str),
        List(Vec<Data>),
        Mapping(Vec<(Data, Data)>),
    }

    /// Reads nodes as data, merging with [`Merge`].
    struct Reader {
        /// The [`Anchors`] as data.
        anchors: Vec<Data>,
    }

    impl Reader {
        fn new(anchors: &Anchors) -> Self {
            let mut reader = Self {
                anchors: Vec::new(),
            };
            for node in &anchors.0 {
                let data = reader.read(node);
                reader.anchors.push(data);
            }
            reader
        }

        fn read(&self, node: &Node) -> Data {
            match node {
                Node::Null => Data::Null,
                Node::Scalar(number) => Data::Scalar(*number),
                Node::Text(text) => Data::Text(text),
                Node::MergeKey => Data::Text("<<"),
                Node::List(items) => Data::List(items.iter().map(|item| self.read(item)).collect()),
                Node::Mapping(pairs) => Data::Mapping(self.merge(pairs)),
                Node::Alias(position) => self.anchors[*position].clone(),
            }
        }

        fn merge(&self, pairs: &[(Node, Node)]) -> Vec<(Data, Data)> {
            let mut tree = DataTree(SignedEntries::with_capacity(pairs.len()));
            let mut merge = Merge::new(&mut tree);
            for (key, value) in pairs {
                let merged = match key {
                    Node::MergeKey => merge.merge(self.read(value), || Ok(Data::Text("<<"))),
                    _ => merge.write(self.read(key), self.read(value)),
                };
                merged.expect("data in memory always merges");
            }
            tree.0.into_entries().0
        }

        /// What a mapping holds that kept `kept`.
        fn kept(&self, kept: &Kept<'_, Node>) -> Data {
            match kept {
                Kept::Node(node) => self.read(node),
                Kept::List(items) => Data::List(items.iter().map(|item| self.kept(item)).collect()),
                Kept::Joined(parts) => Data::List(
                    parts
                        .iter()
                        .flat_map(|part| match self.kept(part) {
                            Data::List(items) => items,
                            other => vec![other],
                        })
                        .collect(),
                ),
            }
        }

        fn value_of(&self, entry: &super::RankedEntry<'_, Node>) -> Data {
            match &entry.kept {
                Some(kept) => self.kept(kept),
                None => self.read(entry.value),
            }
        }
    }

    struct DataTree(SignedEntries<Data, Data>);

    impl MergeTree for DataTree {
        type Node = Data;
        type Entries = std::vec::IntoIter<(Data, Data)>;
        type Items = Vec<Data>;
        type Place = ();
        type Error = Infallible;

        fn source(&mut self, value: Data) -> Result<SourceOf<Self>, Infallible> {
            Ok(match value {
                Data::Null => MergeSource::Nothing,
                Data::List(items) => MergeSource::List { items, place: () },
                Data::Mapping(pairs) => {
                    self.0.start_source(pairs.len());
                    MergeSource::Mapping(pairs.into_iter())
                }
                other => MergeSource::Unmergeable(other),
            })
        }

        fn next_entry(
            &mut self,
            entries: &mut Self::Entries,
        ) -> Result<Option<(Data, Data)>, Infallible> {
            Ok(entries.next())
        }

        fn put(&mut self, key: Data, value: Data) -> Result<(), Infallible> {
            let _ = self.0.put(key.clone(), key, value);
            Ok(())
        }

        fn add(&mut self, key: Data, value: Data) -> Result<(), Infallible> {
            let _ = self.0.add(key.clone(), key, value);
            Ok(())
        }

        fn add_if_absent(&mut self, key: Data, value: Data) -> Result<bool, Infallible> {
            Ok(self.0.add_if_absent(key.clone(), key, value).is_none())
        }

        fn is_same_key(&mut self, one: &Data, other: &Data) -> Result<bool, Infallible> {
            Ok(one == other)
        }

        fn leftover_list(&mut self, items: Vec<Data>, _place: ()) -> Result<Data, Infallible> {
            Ok(Data::List(items))
        }

        fn join_leftovers(&mut self, literal: &Data, more: Data) -> Result<(), Infallible> {
            let kept = self.0.value_mut(literal).expect("the leftovers");
            let mut items = match std::mem::replace(kept, Data::Null) {
                Data::List(items) => items,
                other => vec![other],
            };
            match more {
                Data::List(more) => items.extend(more),
                other => items.push(other),
            }
            *kept = Data::List(items);
            Ok(())
        }
    }

    /// Grows random nodes, the same ones every run.
    struct Grower {
        state: u64,
        /// The last scalar grown. Each is another number, so a value says
        /// which entry it came from.
        scalar: u32,
    }

    impl Grower {
        /// A number below `bound` (xorshift64).
        fn below(&mut self, bound: usize) -> usize {
            self.state ^= self.state << 13;
            self.state ^= self.state >> 7;
            self.state ^= self.state << 17;
            (self.state >> 11) as usize % bound
        }

        fn scalar(&mut self) -> Node {
            self.scalar += 1;
            Node::Scalar(self.scalar)
        }

        /// A merge value, `depth` levels deep at most, that can refer to the
        /// first `anchors` anchors.
        fn merge_value(&mut self, depth: usize, anchors: usize) -> Node {
            match self.below(10) {
                0 => Node::Null,
                1 | 2 => self.scalar(),
                3..=5 if anchors > 0 => Node::Alias(self.below(anchors)),
                6 | 7 if depth > 0 => {
                    let items = self.below(4);
                    let items = (0..items).map(|_| self.merge_value(depth - 1, anchors));
                    Node::List(items.collect())
                }
                _ if depth > 0 => Node::Mapping(self.pairs(depth - 1, anchors)),
                _ => self.scalar(),
            }
        }

        fn pairs(&mut self, depth: usize, anchors: usize) -> Vec<(Node, Node)> {
            let pairs = self.below(6);
            let mut grow = || match self.below(12) {
                0..=4 => (Node::MergeKey, self.merge_value(depth, anchors)),
                5 => (Node::Text("<<"), self.scalar()),
                key => (
                    Node::Text(["a", "b", "c", "d", "e", "f"][key - 6]),
                    self.scalar(),
                ),
            };
            (0..pairs).map(|_| grow()).collect()
        }
    }

    /// The mapping the walk makes of the entries it met, keys told apart as
    /// data.
    fn merged(entries: RankedEntries<'_, Node>, reader: &Reader) -> Vec<(Data, Data)> {
        let mut places = HashMap::new();
        let merged = entries.merged(|key, next_place| {
            Ok::<_, Infallible>(*places.entry(reader.read(key)).or_insert(next_place))
        });
        merged
            .expect("data in memory always compares")
            .iter()
            .map(|entry| (reader.read(entry.key), reader.value_of(entry)))
            .collect()
    }

    #[test]
    fn the_walk_and_merge_agree_on_random_mappings() {
        let mut grower = Grower {
            state: 0x9e37_79b9_7f4a_7c15,
            scalar: 0,
        };
        let (mut nested, mut leftovers, mut joined) = (0, 0, 0);

        for round in 0..20_000 {
            let mut anchors = Anchors(Vec::new());
            for known in 0..grower.below(6) {
                let anchor = grower.merge_value(3, known);
                anchors.0.push(anchor);
            }
            let pairs = grower.pairs(3, anchors.0.len());
            let reader = Reader::new(&anchors);
            let expected = reader.merge(&pairs);

            let walk = || ranked_entries(&&anchors, &pairs, |_| true);
            assert_eq!(merged(walk(), &reader), expected, "round {round}");

            // A lookup reads the same entry, whether it wants only that key or
            // tries every entry by rank.
            for (key, value) in &expected {
                let has_key = |entry: &super::RankedEntry<'_, Node>| reader.read(entry.key) == *key;
                let winner = ranked_entries(&&anchors, &pairs, has_key)
                    .winner()
                    .expect("every key has a winner");
                assert_eq!(reader.value_of(&winner), *value, "round {round}, {key:?}");
                let by_rank = walk().by_rank();
                let first = by_rank.iter().find(|entry| has_key(entry)).unwrap();
                assert_eq!(first.rank, winner.rank, "round {round}, {key:?}");
                // A written key beats every merged one.
                assert_eq!(
                    winner.merged,
                    !pairs
                        .iter()
                        .any(|(written, _)| std::ptr::eq(written, winner.key)),
                );

                nested += usize::from(winner.merged);
                leftovers += usize::from(winner.leftover);
                joined += usize::from(matches!(winner.kept, Some(Kept::Joined(_))));
            }
        }

        // The mappings grown have to reach every rule.
        assert!(nested > 1_000 && leftovers > 1_000 && joined > 1_000);
    }

    #[test]
    fn a_source_merged_again_is_read_once() {
        // Each mapping merges the one before twice: 2^1000 entries, written out.
        let mut anchors = Anchors(vec![Node::Mapping(vec![(Node::Text("a"), Node::Null)])]);
        for link in 0..1_000 {
            let twice = Node::List(vec![Node::Alias(link), Node::Alias(link)]);
            anchors.0.push(Node::Mapping(vec![
                (Node::MergeKey, twice),
                (Node::Text("b"), Node::Null),
            ]));
        }

        let Node::Mapping(pairs) = &anchors.0[1_000] else {
            unreachable!("the last anchor is a mapping");
        };
        let entries = ranked_entries(&&anchors, pairs, |_| true).by_rank();
        assert_eq!(entries.len(), 1_001);
    }

    #[test]
    fn a_mapping_that_merges_itself_keeps_its_own_entries() {
        // Read as a source, the mapping reaches its second merge key first.
        let list = Node::List(vec![Node::Alias(0), Node::Scalar(5)]);
        let anchors = Anchors(vec![Node::Mapping(vec![
            (Node::MergeKey, list),
            (Node::MergeKey, Node::Scalar(6)),
            (Node::Text("a"), Node::Scalar(1)),
        ])]);
        let Node::Mapping(pairs) = &anchors.0[0] else {
            unreachable!("the anchor is a mapping");
        };
        let winner = |key: fn(&super::RankedEntry<'_, Node>) -> bool| {
            ranked_entries(&&anchors, pairs, key).winner().unwrap()
        };

        let written = winner(|entry| matches!(entry.key, Node::Text("a")));
        assert!(!written.merged && written.rank == 0);

        let leftover = winner(|entry| entry.leftover);
        assert!(!leftover.merged && leftover.kept.is_none());
        assert!(matches!(leftover.value, Node::Scalar(6)));
    }
}
