//! The document roots of a round-trip object, with what lookups learned about
//! them.
//!
//! A lookup by key scans the keys of its mapping, and an alias or a merge key
//! makes it look through more of the document. For one lookup that is the
//! cheapest thing to do. For a loop over a large mapping it is quadratic, so a
//! [`DocumentTree`] keeps an index once enough lookups have paid for it:
//!
//! - which anchor each alias refers to ([`AnchorIndex`]), from the first read
//!   that needs it, as that read builds it anyway;
//! - where each key of a large mapping is ([`OwnKeys`]);
//! - which entries a mapping has through its merge keys ([`MergedKeys`]);
//! - where each node hangs in the tree ([`Parents`]), for a cursor on a node an
//!   alias or a merge key led to;
//! - where each anchored node is written ([`DefinitionPlace`]), from the first
//!   copy that writes an alias out.
//!
//! # Why an index is never stale
//!
//! The roots are private here, and [`DerefMut`] is the only way to change
//! them. It drops every index before it hands out the mutable borrow, so an
//! index only ever exists for the tree as it is now. No edit has to remember to
//! invalidate anything.
//!
//! The same rule is what lets an index hold references into the tree, and tell
//! mappings apart by address: while it exists, no node moves and none is freed.

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::anchors::{definition_places, AnchorIndex, AnchorMap, DefinitionPlace};
use super::key::KeyIdentity;
use super::value::mapping_has_merge_key;
use super::{YamlNode, YamlNodeKind};
use crate::key_text::Reading;

/// The entries of a mapping.
type Pairs = [(YamlNode, YamlNode)];

/// The fewest keys worth an index. Scanning fewer costs about what the call
/// from Python around it does.
pub(crate) const MIN_INDEXED_KEYS: usize = 64;

/// How many lookups scan before the next one builds an index. Building one
/// costs a few dozen scans, so code that edits between lookups, which drops the
/// index each time, never pays for one it does not use.
const SCANS_BEFORE_INDEX: u32 = 32;

/// The most merged entries kept indexed at once. Many mappings can merge one
/// large mapping, and each has an index of its own over all of it, so without
/// a limit these could outgrow the document many times over.
///
/// One index larger than this is still kept, on its own: it holds at most one
/// entry for each key the document has, and without it the mapping that needs
/// an index most would have none.
const MAX_MERGED_ENTRIES: usize = 1 << 18;

/// The document roots, and the [indexes](self) over them.
///
/// Reads as the `Vec` of roots it holds. Borrowing that mutably drops the
/// indexes.
#[derive(Default)]
pub struct DocumentTree {
    /// Declared before the roots it refers into, so it is dropped first. Boxed,
    /// as most documents never have one.
    indexes: Mutex<Option<Box<Indexes>>>,
    roots: Vec<YamlNode>,
}

/// What a [`DocumentTree`] has indexed so far.
///
/// The `'static` references in here are really borrows of the tree's own
/// nodes. They leave this module only shortened to the borrow of the
/// [`DocumentTree`] they were asked through.
#[derive(Default)]
struct Indexes {
    /// By position of the document.
    anchors: HashMap<usize, Arc<AnchorIndex<'static>>>,
    /// By address of the mapping's entries.
    own: HashMap<usize, Slot<OwnKeys>>,
    /// By address of the mapping's entries.
    merged: HashMap<usize, Slot<MergedKeys<'static>>>,
    /// The entries the `merged` indexes hold together.
    merged_entries: usize,
    /// By position of the document.
    parents: HashMap<usize, Slot<Parents>>,
    /// By position of the document.
    places: HashMap<usize, Arc<HashMap<usize, DefinitionPlace>>>,
}

/// An index, or how often it was asked for so far.
enum Slot<T> {
    Asked(u32),
    /// One lookup is building the index right now. The others scan meanwhile,
    /// so that threads reading at once do not each build a copy of it.
    Building,
    Ready(Arc<T>),
    /// What there is to index is so little that scanning it is as good.
    TooSmall,
}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self::Asked(0)
    }
}

/// What a lookup that asked for an index does.
enum Plan<T> {
    Scan,
    Build,
    Use(Arc<T>),
}

impl<T> Slot<T> {
    fn ask(&mut self) -> Plan<T> {
        match self {
            Self::Ready(index) => Plan::Use(Arc::clone(index)),
            Self::TooSmall | Self::Building => Plan::Scan,
            Self::Asked(times) if *times < SCANS_BEFORE_INDEX => {
                *times += 1;
                Plan::Scan
            }
            Self::Asked(_) => {
                *self = Self::Building;
                Plan::Build
            }
        }
    }
}

/// The answer of an index to one key.
pub(crate) enum Indexed<T> {
    Found(T),
    Absent,
    /// Two keys share a hash, so only a scan can tell.
    Unsure,
}

/// Where each key of one mapping is, by the hash of its identity.
///
/// Only hashes are kept, not a copy of every key. So a position found is
/// checked against the key there, and in the improbable case that another key
/// took its place the lookup scans.
pub(crate) struct OwnKeys {
    reading: Reading,
    hasher: ahash::RandomState,
    /// The last entry with each hash, as the last repeat of a key wins.
    positions: HashMap<u64, usize, ahash::RandomState>,
    /// Whether any of the keys is a merge key.
    pub(crate) has_merge_key: bool,
}

impl OwnKeys {
    fn build<'a>(pairs: &'a Pairs, reading: Reading, anchors: &AnchorMap<'a>) -> Self {
        let hasher = ahash::RandomState::new();
        let mut positions = HashMap::with_capacity_and_hasher(pairs.len(), hasher.clone());
        for (position, (key, _)) in pairs.iter().enumerate() {
            if let Some(identity) = identity_of(key, reading, anchors) {
                positions.insert(hasher.hash_one(identity), position);
            }
        }

        Self {
            reading,
            hasher,
            positions,
            has_merge_key: mapping_has_merge_key(pairs, anchors),
        }
    }

    /// The position in `pairs`, the mapping this was built for, of the last key
    /// with the identity `key`. `matches` tells whether a key node has it.
    pub(crate) fn find(
        &self,
        key: &KeyIdentity<'_>,
        pairs: &Pairs,
        matches: impl Fn(&YamlNode) -> bool,
    ) -> Indexed<usize> {
        match self.positions.get(&self.hasher.hash_one(key)) {
            None => Indexed::Absent,
            Some(&position) if pairs.get(position).is_some_and(|(key, _)| matches(key)) => {
                Indexed::Found(position)
            }
            Some(_) => Indexed::Unsure,
        }
    }
}

/// The entries one mapping has through its merge keys, by the hash of the
/// identity of their key, each the one `to_dict()` reads unless the mapping has
/// that key itself. Checked on use as [`OwnKeys`] is.
///
/// What a merge could not fold is not in here: a lookup of `"<<"` has rules of
/// its own.
pub(crate) struct MergedKeys<'a> {
    reading: Reading,
    hasher: ahash::RandomState,
    entries: HashMap<u64, MergedEntry<'a>, ahash::RandomState>,
}

/// The key and value nodes of an entry a merge key brings in.
pub(crate) type MergedEntry<'a> = (&'a YamlNode, &'a YamlNode);

impl<'a> MergedKeys<'a> {
    /// Index `entries`, which come with the ones that win their key first.
    fn build(
        entries: impl Iterator<Item = MergedEntry<'a>>,
        reading: Reading,
        anchors: &AnchorMap<'a>,
    ) -> Self {
        let hasher = ahash::RandomState::new();
        let mut by_hash = HashMap::with_hasher(hasher.clone());
        for (key, value) in entries {
            if let Some(identity) = identity_of(key, reading, anchors) {
                by_hash
                    .entry(hasher.hash_one(identity))
                    .or_insert((key, value));
            }
        }

        Self {
            reading,
            hasher,
            entries: by_hash,
        }
    }

    /// The entry for the identity `key`. `matches` tells whether a key node has
    /// it.
    pub(crate) fn find(
        &self,
        key: &KeyIdentity<'_>,
        matches: impl Fn(&YamlNode) -> bool,
    ) -> Indexed<MergedEntry<'a>> {
        match self.entries.get(&self.hasher.hash_one(key)) {
            None => Indexed::Absent,
            Some(&entry) if matches(entry.0) => Indexed::Found(entry),
            Some(_) => Indexed::Unsure,
        }
    }
}

/// The identity a lookup finds the mapping key `key` by, an alias key (`*k : v`)
/// by its definition's. `None` for a key no identity finds.
fn identity_of<'a>(
    key: &'a YamlNode,
    reading: Reading,
    anchors: &AnchorMap<'a>,
) -> Option<KeyIdentity<'a>> {
    let key = match key.kind {
        YamlNodeKind::Alias(_) => anchors.definition(key)?,
        _ => key,
    };
    KeyIdentity::read(key, reading)
}

/// Where each value and item of one document hangs: by its address, the address
/// of the collection holding it and its position there. Nothing inside a
/// collection used as a key is in here, as no path leads there.
pub(crate) struct Parents {
    root: usize,
    by_child: HashMap<usize, (usize, usize), ahash::RandomState>,
}

impl Parents {
    fn build(root: &YamlNode) -> Self {
        let mut by_child = HashMap::default();
        // A list of its own instead of recursion, so depth costs no stack.
        let mut pending = vec![root];
        while let Some(parent) = pending.pop() {
            let mut hang = |position, child| {
                by_child.insert(address(child), (address(parent), position));
                pending.push(child);
            };
            match &parent.kind {
                YamlNodeKind::Mapping(pairs) => {
                    for (position, (_, value)) in pairs.iter().enumerate() {
                        hang(position, value);
                    }
                }
                YamlNodeKind::Sequence(items) => {
                    for (position, item) in items.iter().enumerate() {
                        hang(position, item);
                    }
                }
                _ => {}
            }
        }

        Self {
            root: address(root),
            by_child,
        }
    }

    /// The position to take in each collection on the way from the root down
    /// to `node`, or `None` when no path leads there.
    pub(crate) fn positions_to(&self, node: &YamlNode) -> Option<Vec<usize>> {
        let mut positions = Vec::new();
        let mut at = address(node);
        while at != self.root {
            let &(parent, position) = self.by_child.get(&at)?;
            positions.push(position);
            at = parent;
        }
        positions.reverse();
        Some(positions)
    }
}

/// The address `target` is told apart by.
fn address<T: ?Sized>(target: &T) -> usize {
    std::ptr::from_ref(target).addr()
}

impl DocumentTree {
    /// Everything indexed so far. Nothing that runs Python, or asks the tree
    /// for another index, may run while this is held.
    fn lock(&self) -> MutexGuard<'_, Option<Box<Indexes>>> {
        // A panic leaves at worst an index that was never added.
        self.indexes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The index of the anchors of the document at `document`.
    pub(crate) fn anchor_index(&self, document: usize) -> Arc<AnchorIndex<'_>> {
        if let Some(index) = self
            .lock()
            .as_ref()
            .and_then(|indexes| indexes.anchors.get(&document))
        {
            return Arc::clone(index);
        }

        let index = Arc::new(AnchorIndex::build(&self.roots[document..=document]));
        // SAFETY: only the lifetime changes. The index refers to nodes of
        // `self.roots`, which are neither changed, moved nor freed while it is
        // kept: `deref_mut` and dropping the tree both drop the index first.
        let kept = unsafe {
            std::mem::transmute::<Arc<AnchorIndex<'_>>, Arc<AnchorIndex<'static>>>(Arc::clone(
                &index,
            ))
        };
        self.lock()
            .get_or_insert_default()
            .anchors
            .insert(document, kept);
        index
    }

    /// Where each anchored node of the document at `document` is written, by
    /// the address of the node.
    pub(crate) fn definition_places(
        &self,
        document: usize,
    ) -> Arc<HashMap<usize, DefinitionPlace>> {
        if let Some(places) = self
            .lock()
            .as_ref()
            .and_then(|indexes| indexes.places.get(&document))
        {
            return Arc::clone(places);
        }

        let places = Arc::new(definition_places(&self.roots[document]));
        self.lock()
            .get_or_insert_default()
            .places
            .insert(document, Arc::clone(&places));
        places
    }

    /// The index of the keys of the mapping `pairs` of this tree, read under
    /// `reading`, whose document's anchors are `anchors`. `None` when the
    /// lookup had better scan: the mapping is small, or was not looked into
    /// often enough yet.
    pub(crate) fn own_keys<'a>(
        &self,
        pairs: &'a Pairs,
        reading: Reading,
        anchors: &AnchorMap<'a>,
    ) -> Option<Arc<OwnKeys>> {
        if pairs.len() < MIN_INDEXED_KEYS {
            return None;
        }

        let mapping = address(pairs);
        let plan = self
            .lock()
            .get_or_insert_default()
            .own
            .entry(mapping)
            .or_default()
            .ask();
        let keys = match plan {
            Plan::Scan => return None,
            Plan::Use(keys) => keys,
            Plan::Build => {
                let keys = Arc::new(OwnKeys::build(pairs, reading, anchors));
                self.lock()
                    .get_or_insert_default()
                    .own
                    .insert(mapping, Slot::Ready(Arc::clone(&keys)));
                keys
            }
        };
        (keys.reading == reading).then_some(keys)
    }

    /// The index of the entries the mapping `pairs` has through its merge keys,
    /// under the same conditions as [`own_keys`](Self::own_keys). `entries`
    /// finds those entries, the ones that win their key first.
    ///
    /// # Safety
    ///
    /// The nodes `entries` gives must be nodes of this tree.
    pub(crate) unsafe fn merged_keys<'a>(
        &'a self,
        pairs: &Pairs,
        reading: Reading,
        anchors: &AnchorMap<'a>,
        entries: impl FnOnce() -> Vec<MergedEntry<'a>>,
    ) -> Option<Arc<MergedKeys<'a>>> {
        let mapping = address(pairs);
        let plan = self
            .lock()
            .get_or_insert_default()
            .merged
            .entry(mapping)
            .or_default()
            .ask();
        let keys: Arc<MergedKeys<'a>> = match plan {
            Plan::Scan => return None,
            Plan::Use(keys) => keys,
            Plan::Build => {
                let entries = entries();
                // A large mapping keeps even a small index: without one, each
                // key it does not have costs a walk over all of its own.
                if entries.len() < MIN_INDEXED_KEYS && pairs.len() < MIN_INDEXED_KEYS {
                    self.lock()
                        .get_or_insert_default()
                        .merged
                        .insert(mapping, Slot::TooSmall);
                    return None;
                }

                let keys = Arc::new(MergedKeys::build(entries.into_iter(), reading, anchors));
                // SAFETY: as in `anchor_index`; that the entries are nodes of
                // this tree is up to the caller.
                let kept = unsafe {
                    std::mem::transmute::<Arc<MergedKeys<'_>>, Arc<MergedKeys<'static>>>(
                        Arc::clone(&keys),
                    )
                };
                self.lock()
                    .get_or_insert_default()
                    .keep_merged(mapping, kept)
            }
        };
        (keys.reading == reading).then_some(keys)
    }

    /// Where each node of the document at `document` hangs, or `None` while
    /// searching the document for the one node asked for is cheaper.
    pub(crate) fn parents(&self, document: usize) -> Option<Arc<Parents>> {
        let plan = self
            .lock()
            .get_or_insert_default()
            .parents
            .entry(document)
            .or_default()
            .ask();
        match plan {
            Plan::Scan => None,
            Plan::Use(parents) => Some(parents),
            Plan::Build => {
                let parents = Arc::new(Parents::build(self.roots.get(document)?));
                self.lock()
                    .get_or_insert_default()
                    .parents
                    .insert(document, Slot::Ready(Arc::clone(&parents)));
                Some(parents)
            }
        }
    }
}

impl Indexes {
    /// Keep `keys`, making room for it first when the indexes of merged entries
    /// would hold more than [`MAX_MERGED_ENTRIES`] together. Gives the index to
    /// use from here on.
    fn keep_merged(
        &mut self,
        mapping: usize,
        keys: Arc<MergedKeys<'static>>,
    ) -> Arc<MergedKeys<'static>> {
        // Another reader built the same index in the meantime. Its entries are
        // counted already, so counting these too would evict the others early.
        if let Some(Slot::Ready(kept)) = self.merged.get(&mapping) {
            return Arc::clone(kept);
        }

        let added = keys.entries.len();
        if self.merged_entries + added > MAX_MERGED_ENTRIES {
            // An index being built stays reserved, or a second lookup would
            // start building the same one.
            self.merged.retain(|_, slot| matches!(slot, Slot::Building));
            self.merged_entries = 0;
        }

        self.merged_entries += added;
        self.merged.insert(mapping, Slot::Ready(Arc::clone(&keys)));
        keys
    }
}

impl From<Vec<YamlNode>> for DocumentTree {
    fn from(roots: Vec<YamlNode>) -> Self {
        Self {
            indexes: Mutex::default(),
            roots,
        }
    }
}

impl Deref for DocumentTree {
    type Target = Vec<YamlNode>;

    fn deref(&self) -> &Self::Target {
        &self.roots
    }
}

impl DerefMut for DocumentTree {
    /// The roots, to change them. Drops every index first: what the caller
    /// changes, no index can describe any more (see the [module](self)).
    fn deref_mut(&mut self) -> &mut Self::Target {
        *self
            .indexes
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner) = None;
        &mut self.roots
    }
}

/// A clone is a tree of its own, with nothing indexed yet: the indexes refer to
/// the nodes of the original.
impl Clone for DocumentTree {
    fn clone(&self) -> Self {
        Self::from(self.roots.clone())
    }
}

impl std::fmt::Debug for DocumentTree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.roots.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roundtrip::composer::compose;
    use crate::scalar_key::ScalarKey;

    fn tree(source: &str) -> DocumentTree {
        compose(source).expect("compose").into()
    }

    /// A mapping of `count` keys, `k0` to the last.
    fn flat(count: usize) -> String {
        (0..count).map(|index| format!("k{index}: 1\n")).collect()
    }

    fn pairs(node: &YamlNode) -> &Pairs {
        match &node.kind {
            YamlNodeKind::Mapping(pairs) => pairs,
            other => panic!("not a mapping: {other:?}"),
        }
    }

    fn text(key: &str) -> KeyIdentity<'_> {
        KeyIdentity::Scalar(ScalarKey::Str(key.into()))
    }

    fn reads_as(key: &str) -> impl Fn(&YamlNode) -> bool + '_ {
        move |node| KeyIdentity::read(node, Reading::default()) == Some(text(key))
    }

    /// Ask for the keys of the first document until there is an index.
    fn indexed_keys(tree: &DocumentTree) -> Arc<OwnKeys> {
        let anchors = AnchorMap::of_document(tree, 0);
        let ask = || tree.own_keys(pairs(&tree[0]), Reading::default(), &anchors);
        for _ in 0..SCANS_BEFORE_INDEX {
            assert!(ask().is_none(), "the first lookups scan");
        }
        ask().expect("an index by now")
    }

    #[test]
    fn a_small_mapping_is_never_indexed() {
        let tree = tree(&flat(MIN_INDEXED_KEYS - 1));
        let anchors = AnchorMap::of_document(&tree, 0);
        for _ in 0..=SCANS_BEFORE_INDEX {
            let keys = tree.own_keys(pairs(&tree[0]), Reading::default(), &anchors);
            assert!(keys.is_none());
        }
        assert!(tree.lock().is_none());
    }

    #[test]
    fn a_mutable_borrow_drops_every_index() {
        let mut tree = tree(&format!("{}a: &a 1\nb: *a\n", flat(MIN_INDEXED_KEYS)));
        indexed_keys(&tree);
        tree.anchor_index(0);
        assert!(tree.lock().is_some());

        let _ = &mut *tree;
        assert!(tree.lock().is_none());
        // A clone starts without the indexes of the original.
        indexed_keys(&tree);
        assert!(tree.clone().lock().is_none());
    }

    #[test]
    fn a_key_that_shares_its_hash_is_not_mistaken_for_another() {
        let tree = tree(&flat(MIN_INDEXED_KEYS));
        let mut keys = Arc::into_inner({
            let built = indexed_keys(&tree);
            *tree.lock() = None;
            built
        })
        .expect("the only handle");
        let find =
            |keys: &OwnKeys, key: &str| keys.find(&text(key), pairs(&tree[0]), reads_as(key));
        assert!(matches!(find(&keys, "k7"), Indexed::Found(7)));
        assert!(matches!(find(&keys, "k999"), Indexed::Absent));

        // As if `k8`, further down, had the hash of `k7`.
        let hash = keys.hasher.hash_one(text("k7"));
        keys.positions.insert(hash, 8);
        assert!(matches!(find(&keys, "k7"), Indexed::Unsure));
    }

    #[test]
    fn merged_indexes_make_room_for_each_other() {
        // Every entry is the same node; how many there are is all that counts.
        static KEPT: std::sync::LazyLock<Vec<(YamlNode, YamlNode)>> =
            std::sync::LazyLock::new(|| compose_pairs(&flat(3)));
        let keys = || {
            let entries = KEPT.iter().map(|(key, value)| (key, value));
            let keys = MergedKeys::build(entries, Reading::default(), &AnchorMap::empty());
            Arc::new(keys)
        };

        let mut indexes = Indexes {
            merged_entries: MAX_MERGED_ENTRIES - 5,
            ..Indexes::default()
        };
        indexes.keep_merged(1, keys());
        assert_eq!(indexes.merged_entries, MAX_MERGED_ENTRIES - 2);
        indexes.keep_merged(2, keys());
        assert_eq!(indexes.merged_entries, 3);
        assert_eq!(indexes.merged.keys().collect::<Vec<_>>(), [&2]);
    }

    fn compose_pairs(source: &str) -> Vec<(YamlNode, YamlNode)> {
        pairs(&tree(source)[0]).to_vec()
    }

    #[test]
    fn parents_lead_to_every_value_outside_a_collection_key() {
        let tree = tree("a: [1, {b: 2}]\n? [c]\n: 3\n");
        let parents = Parents::build(&tree[0]);
        let entries = pairs(&tree[0]);
        let YamlNodeKind::Sequence(items) = &entries[0].1.kind else {
            panic!("expected a sequence");
        };

        assert_eq!(parents.positions_to(&tree[0]), Some(vec![]));
        let nested = &pairs(&items[1])[0].1;
        assert_eq!(parents.positions_to(nested), Some(vec![0, 1, 0]));
        assert_eq!(parents.positions_to(&entries[1].1), Some(vec![1]));
        assert_eq!(parents.positions_to(&entries[1].0), None);
    }
}
