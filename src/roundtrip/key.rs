//! Mapping key identity on the round-trip AST.
//!
//! A round-trip document addresses a mapping entry by its key, and that key
//! has to be the same key `to_dict()` and `loads` see: the scalar's value as
//! the document's schema reads it, not its source text. So `"1"` and `1` are
//! two keys, `yes` is `True` under YAML 1.1, `~`, `null` and an empty key are
//! all `None`, and `1`, `1.0` and `true` (under 1.1) are one key, as they are
//! in a Python `dict`. That identity is a [`ScalarKey`], the one every path
//! that reads YAML into data compares scalar keys by. A custom tag does not
//! change a key's identity, since `to_dict()` drops it too.
//!
//! A merge directive (a plain `<<`, or a key tagged `!!merge`) is not the
//! string `<<`: `"<<": a` next to `<<: {x: 1}` gives `to_dict()` both the key
//! `'<<'` and the merged `'x'`. So it has an identity of its own,
//! [`KeyIdentity::Merge`]. A lookup by the string `"<<"` still reaches a merge
//! directive when the mapping has no literal `<<` key.
//!
//! [`KeyId`] is that identity, owned, so a path into the tree can hold it.
//! [`KeyId::matches`] compares it with a key node in place: the common case,
//! a string key compared with keys of other spellings, decides on the source
//! text alone and never allocates.
//!
//! The duplicate-key check reads its scalar keys here too, through
//! [`KeyIdentity::read`], and interns them for one compose (the composer's
//! `KeySigner`). A custom tag a tag handler resolves is part of the key
//! there. A round-trip document runs no handler, so there every custom tag
//! is transparent, as it is for a lookup.

use std::borrow::Cow;

use crate::key_text::Reading;
use crate::resolver::ScalarKind;
use crate::roundtrip::ast::NodeOrigin;
use crate::roundtrip::read::plain_timestamp;
use crate::roundtrip::{YamlNode, YamlNodeKind};
use crate::scalar_key::{KeyEquality, ScalarKey};
use crate::scanner::ScalarStyle;

/// The identity of a mapping key node, as `to_dict()` would key it: a
/// scalar's [`ScalarKey`], or a merge directive. A string key borrows its
/// text from the node it was read from, so a comparison with it allocates
/// nothing; [`KeyId`] is the owned form.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum KeyIdentity<'a> {
    /// A scalar key, by its value.
    Scalar(ScalarKey<'a>),
    /// A merge directive: a plain `<<`, or a key tagged `!!merge`.
    Merge,
}

/// A [`KeyIdentity`] that owns its text, so a path into the tree can hold it.
pub(crate) type KeyId = KeyIdentity<'static>;

impl<'a> KeyIdentity<'a> {
    /// How the mapping key `node` reads under `reading`, the way the value
    /// conversion behind `to_dict()` reads it. `None` for a collection or an
    /// alias, which has no identity of its own here.
    ///
    /// No handler runs on the keys of a round-trip document, so numbers fold
    /// the way the `dict` folds them.
    pub(crate) fn read(node: &'a YamlNode, reading: Reading) -> Option<Self> {
        Self::read_as(node, reading, KeyEquality::Python)
    }

    /// [`read`](Self::read), with scalars comparing by `equality`.
    pub(crate) fn read_as(
        node: &'a YamlNode,
        reading: Reading,
        equality: KeyEquality,
    ) -> Option<Self> {
        let tag = node.resolved_tag();
        let scalar = match &node.kind {
            YamlNodeKind::Scalar(text, style) => {
                if let Some(timestamp) =
                    plain_timestamp(text, *style, tag, reading.resolve_timestamps)
                {
                    return Some(Self::Scalar(ScalarKey::timestamp(&timestamp, equality)));
                }

                match reading.schema.classify(text, *style, tag) {
                    ScalarKind::Str => ScalarKey::Str(Cow::Borrowed(text)),
                    ScalarKind::Merge => return Some(Self::Merge),
                    ScalarKind::Null => ScalarKey::Null,
                    ScalarKind::Bool(value) => ScalarKey::bool(value, equality),
                    ScalarKind::Int(value) => ScalarKey::Int(value),
                    ScalarKind::Float(value) => ScalarKey::float(value, equality),
                    // Only the full resolve has the digits, and only for this
                    // rare kind is it worth the allocation.
                    ScalarKind::BigInt => {
                        ScalarKey::of_resolved(reading.schema.resolve(text, *style, tag), equality)
                    }
                }
            }
            // An empty key is null unless a tag says otherwise (`? !!str` is the
            // empty string, `? !!merge` a merge directive), as the value
            // conversion reads it.
            YamlNodeKind::Null => match tag {
                Some(tag)
                    if reading.schema.classify("", ScalarStyle::Plain, Some(tag))
                        == ScalarKind::Merge =>
                {
                    return Some(Self::Merge);
                }
                Some(tag) => ScalarKey::of_resolved(
                    reading.schema.resolve("", ScalarStyle::Plain, Some(tag)),
                    equality,
                ),
                None => ScalarKey::Null,
            },
            YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_) | YamlNodeKind::Alias(_) => {
                return None
            }
        };
        Some(Self::Scalar(scalar))
    }

    /// This identity, owning whatever text it borrowed.
    pub(crate) fn into_owned(self) -> KeyId {
        match self {
            Self::Scalar(scalar) => KeyIdentity::Scalar(scalar.into_owned()),
            Self::Merge => KeyIdentity::Merge,
        }
    }
}

impl KeyId {
    /// The identity of the mapping key `node` under `reading`, or `None` for a
    /// key that has none of its own: a collection, or an alias.
    pub(crate) fn of(node: &YamlNode, reading: Reading) -> Option<Self> {
        KeyIdentity::read(node, reading).map(KeyIdentity::into_owned)
    }

    /// The identity of the string key `text`.
    pub(crate) fn text(text: impl Into<String>) -> Self {
        Self::Scalar(ScalarKey::text(text))
    }

    /// Whether the mapping key `key` has this identity under `reading`.
    pub(crate) fn matches(&self, key: &YamlNode, reading: Reading) -> bool {
        match self {
            Self::Scalar(ScalarKey::Str(text)) => reads_as_str(key, text, reading),
            _ => KeyIdentity::read(key, reading).is_some_and(|other| other == *self),
        }
    }
}

/// Whether the mapping key `key` reads as the string `text` under `reading`:
/// [`KeyId::matches`] for a string, borrowing it instead of owning it, so a
/// lookup by a Python `str` allocates nothing.
pub(crate) fn reads_as_str(key: &YamlNode, text: &str, reading: Reading) -> bool {
    // A scalar reads as a string only when it is spelled as that string, so
    // every other spelling is out before anything is resolved. A merge
    // directive spelled `<<` resolves as a merge, not as the string.
    if let YamlNodeKind::Scalar(lexeme, _) = &key.kind {
        if lexeme != text {
            return false;
        }
    }

    matches!(
        KeyIdentity::read(key, reading),
        Some(KeyIdentity::Scalar(ScalarKey::Str(other))) if other == text
    )
}

/// How a path step finds one entry of a mapping: the [`NodeOrigin`] of its
/// key node, and the identity of that key, read under the document's
/// [`Reading`].
///
/// A mapping can repeat a key, and every repeat is an entry of its own. An
/// earlier one can carry an anchor that an alias refers to, so a step has to
/// reach it, and stay on it whatever happens to the other repeats. The key
/// node's origin is unique within its mapping (a source position, or for a
/// node an edit created, its serial), so it names the entry by itself; no
/// count of repeats is needed, which would change when another repeat is
/// renamed or removed.
///
/// So a collection key (`? [a, b]`), which has no [`KeyId`], is stepped to by
/// its origin alone (see [`StepKey`]).
///
/// A key can be rewritten through a cursor on the key node (`node.value = 2`).
/// The new key node has an origin of its own, so a step to the old one is
/// stale instead of quietly reaching another entry. The identity is checked
/// too, so a key node that reads as another key no longer counts either.
///
/// The step remembers where its entry was, so following it is one comparison
/// while nothing moved. That is only where the search starts, never what the
/// step means: the entry there is checked like any other.
#[derive(Debug, Clone)]
pub(crate) struct KeyStep {
    /// What the key reads as.
    pub(crate) key: StepKey,
    pub(crate) reading: Reading,
    /// Where the key node the step was made from came from, or `None` for a
    /// step made without one (only tests do), which lands on the last entry
    /// with the key, as a lookup does.
    pub(crate) origin: Option<NodeOrigin>,
    /// Whether the key node the step was made from is an alias (`*k : v`),
    /// whose identity only the document's anchors can read.
    pub(crate) alias_key: bool,
    /// Where the entry was last seen in its mapping.
    pub(crate) last_seen: usize,
}

/// Two steps to one entry are equal, wherever each last saw it.
impl PartialEq for KeyStep {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            key,
            reading,
            origin,
            alias_key,
            last_seen: _,
        } = self;
        *key == other.key
            && *reading == other.reading
            && *origin == other.origin
            && *alias_key == other.alias_key
    }
}

/// What the key a [`KeyStep`] was made from reads as, as far as following the
/// step checks it again.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StepKey {
    /// A scalar key or a merge directive, by its identity.
    Id(KeyId),
    /// A collection, by where its node came from. Comparing what it holds
    /// would mean reading all of it, anchors included, each time the path is
    /// followed. An alias inside a key (`? [*x]`) can read differently after
    /// an edit of its definition; the entry is still the one the step was
    /// made to, so the step stays on it.
    ///
    /// Boxed so a step to a scalar key, by far the common one, stays small.
    Collection(Box<NodeOrigin>),
}

impl StepKey {
    /// What the mapping key `node` reads as under `reading`. `None` for an
    /// alias, which reads as its definition does.
    fn of(node: &YamlNode, reading: Reading) -> Option<Self> {
        match KeyId::of(node, reading) {
            Some(id) => Some(Self::Id(id)),
            None => is_collection(node).then(|| Self::Collection(Box::new(node.origin()))),
        }
    }

    /// Whether the mapping key `node` still reads as this.
    pub(crate) fn matches(&self, node: &YamlNode, reading: Reading) -> bool {
        match self {
            Self::Id(id) => id.matches(node, reading),
            Self::Collection(origin) => is_collection(node) && node.origin() == **origin,
        }
    }
}

/// Whether `node` is written as a mapping or a sequence.
pub(crate) fn is_collection(node: &YamlNode) -> bool {
    matches!(
        node.kind,
        YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_)
    )
}

impl KeyStep {
    /// The step to the entry keyed by the key node `key`, or `None` when the
    /// key is an alias (see [`of_alias_key`](Self::of_alias_key)).
    pub(crate) fn of(key: &YamlNode, reading: Reading) -> Option<Self> {
        Some(Self {
            key: StepKey::of(key, reading)?,
            reading,
            origin: Some(key.origin()),
            alias_key: false,
            last_seen: 0,
        })
    }

    /// The step to the entry keyed by the alias `key` (`*k : v`). The key
    /// reads as `target`, the definition it refers to, as `to_dict()` reads
    /// it.
    pub(crate) fn of_alias_key(
        key: &YamlNode,
        target: &YamlNode,
        reading: Reading,
    ) -> Option<Self> {
        Some(Self {
            key: StepKey::of(target, reading)?,
            reading,
            origin: Some(key.origin()),
            alias_key: true,
            last_seen: 0,
        })
    }

    /// The step to the entry a mapping has under the string `<<` through a
    /// merge, written at the key node `key` in the mapping merged in: a
    /// literal `"<<"` there, or a merge directive whose value did not merge.
    /// A key that is an alias (`*k : v` with `&k '<<'`) is recorded as one,
    /// so the step goes stale once a key it was made from changes kind.
    pub(crate) fn merge_string(key: &YamlNode, reading: Reading) -> Self {
        Self {
            key: StepKey::Id(KeyId::text("<<")),
            reading,
            origin: Some(key.origin()),
            alias_key: matches!(key.kind, YamlNodeKind::Alias(_)),
            last_seen: 0,
        }
    }

    /// This step, to its entry at `position` of the mapping.
    pub(crate) fn at(self, position: usize) -> Self {
        Self {
            last_seen: position,
            ..self
        }
    }

    /// Whether the key node this step was made from is still where it was
    /// last seen in `pairs`.
    pub(crate) fn is_in_place(&self, pairs: &[(YamlNode, YamlNode)]) -> bool {
        pairs
            .get(self.last_seen)
            .is_some_and(|(key, _)| self.origin == Some(key.origin()))
    }

    /// Whether the key the step was made from reads as a collection.
    pub(crate) fn is_collection(&self) -> bool {
        matches!(self.key, StepKey::Collection(_))
    }

    /// The position in `pairs` of the entry this step lands on, or `None`
    /// when that entry is gone or its key node was rewritten.
    pub(crate) fn position(&self, pairs: &[(YamlNode, YamlNode)]) -> Option<usize> {
        let Some(origin) = self.origin else {
            return pairs
                .iter()
                .rposition(|(key, _)| self.key.matches(key, self.reading));
        };

        // Every path is followed again on each access, so the cheap origin
        // comparison runs first, and the identity is read only for the one
        // key node it picks. The search starts where the entry was last seen:
        // each entry added or removed since moved it by one at most.
        let position = nearest(pairs, self.last_seen, |(key, _)| key.origin() == origin)?;
        let key = &pairs[position].0;

        // An alias key reads as its definition, which only the document's
        // anchors can find, so its origin alone names it, for a step made from
        // that alias. A key turned into an alias (`make_alias`) keeps its
        // origin, so a step made from the key it was is stale.
        let same_key = if self.alias_key {
            matches!(key.kind, YamlNodeKind::Alias(_))
        } else {
            self.key.matches(key, self.reading)
        };
        same_key.then_some(position)
    }
}

/// The position of the item of `items` closest to `start` that `is_wanted`.
fn nearest<T>(items: &[T], start: usize, is_wanted: impl Fn(&T) -> bool) -> Option<usize> {
    let start = start.min(items.len());
    let is_wanted_at = |position: &usize| items.get(*position).is_some_and(&is_wanted);

    let furthest = start.max(items.len() - start);
    (0..=furthest).find_map(|distance| {
        let before = start.checked_sub(distance).filter(is_wanted_at);
        before.or_else(|| Some(start + distance).filter(is_wanted_at))
    })
}

#[cfg(test)]
mod tests {
    use super::{nearest, reads_as_str, KeyId, KeyStep, StepKey};
    use crate::key_text::Reading;
    use crate::resolver::bigint::Identity;
    use crate::resolver::Schema;
    use crate::roundtrip::composer::compose;
    use crate::roundtrip::{YamlNode, YamlNodeKind};
    use crate::scalar_key::{KeyEquality, ScalarKey};

    fn pairs_of(src: &str) -> Vec<(YamlNode, YamlNode)> {
        let roots = compose(src).expect("compose");
        match &roots[0].kind {
            YamlNodeKind::Mapping(pairs) => pairs.clone(),
            other => panic!("not a mapping: {other:?}"),
        }
    }

    fn reading(schema: Schema) -> Reading {
        Reading {
            schema,
            resolve_timestamps: false,
        }
    }

    fn ids(src: &str, schema: Schema) -> Vec<Option<KeyId>> {
        pairs_of(src)
            .iter()
            .map(|(key, _)| KeyId::of(key, reading(schema)))
            .collect()
    }

    #[test]
    fn quoted_and_plain_numbers_are_different_keys() {
        let keys = ids("\"1\": a\n1: b\n", Schema::Yaml12);
        assert_eq!(keys[0], Some(KeyId::text("1")));
        assert_eq!(keys[1], Some(KeyId::Scalar(ScalarKey::Int(1))));
    }

    #[test]
    fn numbers_fold_as_python_compares_them() {
        let keys = ids("1: a\n1.0: b\n0x1: c\n-0.0: d\n1.5: e\n", Schema::Yaml12);
        assert_eq!(keys[0], keys[1]);
        assert_eq!(keys[0], keys[2]);
        assert_eq!(keys[3], Some(KeyId::Scalar(ScalarKey::Int(0))));
        assert_eq!(
            keys[4],
            Some(KeyId::Scalar(ScalarKey::float(1.5, KeyEquality::Python)))
        );
    }

    #[test]
    fn booleans_follow_the_schema() {
        assert_eq!(
            ids("yes: a\n", Schema::Yaml11)[0],
            Some(KeyId::Scalar(ScalarKey::Int(1)))
        );
        assert_eq!(ids("yes: a\n", Schema::Yaml12)[0], Some(KeyId::text("yes")));
    }

    #[test]
    fn every_spelling_of_null_is_one_key() {
        let keys = ids("~: a\nnull: b\n? \n: c\n", Schema::Yaml12);
        assert!(keys
            .iter()
            .all(|key| *key == Some(KeyId::Scalar(ScalarKey::Null))));
    }

    #[test]
    fn a_collection_or_alias_key_has_no_identity() {
        let keys = ids("? [a]\n: 1\n&k x: 2\n*k : 3\n", Schema::Yaml12);
        assert_eq!(keys, vec![None, Some(KeyId::text("x")), None]);
    }

    #[test]
    fn a_huge_whole_float_is_the_integer_it_equals() {
        let keys = ids(
            "18446744073709551616: a\n1.8446744073709551616e19: b\n",
            Schema::Yaml12,
        );
        assert_eq!(
            keys[0],
            Some(KeyId::Scalar(ScalarKey::BigInt(Identity::Big(
                "10000000000000000".into()
            ))))
        );
        assert_eq!(keys[0], keys[1]);
    }

    #[test]
    fn every_spelling_of_a_big_integer_is_one_key() {
        let keys = ids(
            "18446744073709551616: a\n0x10000000000000000: b\n0b1_0000000000000000000000000000000000000000000000000000000000000000: c\n02000000000000000000000: d\n",
            Schema::Yaml11,
        );
        assert_eq!(keys.len(), 4);
        assert!(keys.iter().all(|key| *key == keys[0]));
    }

    #[test]
    fn a_key_reads_as_a_string_only_where_the_document_reads_it_as_one() {
        let pairs = pairs_of("yes: 1\n'yes': 2\n1: 3\n2024-01-02: 4\n<<: {}\n!!str 5: 6\n");
        let reads = |position: usize, text: &str, schema: Schema, resolve_timestamps: bool| {
            let reading = Reading {
                schema,
                resolve_timestamps,
            };
            reads_as_str(&pairs[position].0, text, reading)
        };

        assert!(reads(0, "yes", Schema::Yaml12, false));
        assert!(!reads(0, "yes", Schema::Yaml11, false));
        assert!(reads(1, "yes", Schema::Yaml11, false));
        assert!(!reads(2, "1", Schema::Yaml12, false));
        assert!(reads(3, "2024-01-02", Schema::Yaml12, false));
        assert!(!reads(3, "2024-01-02", Schema::Yaml12, true));
        // A plain `<<` is a merge directive, not the string.
        assert!(!reads(4, "<<", Schema::Yaml12, false));
        assert!(reads(5, "5", Schema::Yaml12, false));
        assert!(!reads(5, "6", Schema::Yaml12, false));
    }

    #[test]
    fn a_merge_directive_is_not_the_string() {
        let keys = ids(
            "\"<<\": a\n<<: {x: 1}\n!!merge <<: {y: 2}\n? !!merge\n: {z: 3}\n!!str <<: b\n",
            Schema::Yaml12,
        );
        assert_eq!(
            keys,
            vec![
                Some(KeyId::text("<<")),
                Some(KeyId::Merge),
                Some(KeyId::Merge),
                Some(KeyId::Merge),
                Some(KeyId::text("<<")),
            ]
        );
    }

    #[test]
    fn a_step_lands_only_on_the_key_node_it_was_made_from() {
        let reading = reading(Schema::Yaml12);
        let mut pairs = pairs_of("1: first\n0x1: second\n");
        let step = KeyStep::of(&pairs[1].0, reading).unwrap();
        assert_eq!(step.position(&pairs), Some(1));

        // Rewritten to `2`, the entry leaves the key `1`, and the first `1`
        // is another key node: no step.
        pairs[1].0 = YamlNode::new(
            YamlNodeKind::Scalar("2".into(), crate::scanner::ScalarStyle::Plain),
            Default::default(),
        );
        assert_eq!(step.position(&pairs), None);
    }

    #[test]
    fn a_step_tells_apart_key_nodes_an_edit_created() {
        // Nodes an edit creates have no position, so both keys sit at the
        // default span and only their serials differ.
        let created = |text: &str| {
            YamlNode::new(
                YamlNodeKind::Scalar(text.into(), crate::scanner::ScalarStyle::Plain),
                Default::default(),
            )
            .with_fresh_serial()
        };
        let reading = reading(Schema::Yaml12);
        let mut pairs = pairs_of("a: first\nb: second\n");
        pairs[0].0 = created("1");
        pairs[1].0 = created("1");
        let step = KeyStep::of(&pairs[1].0, reading).unwrap();
        assert_eq!(step.position(&pairs), Some(1));

        pairs[1].0 = created("2");
        assert_eq!(step.position(&pairs), None);
    }

    #[test]
    fn a_step_to_an_alias_key_reads_as_its_definition() {
        let reading = reading(Schema::Yaml12);
        let pairs = pairs_of("&k a: 1\n*k : 2\n");
        let step = KeyStep::of_alias_key(&pairs[1].0, &pairs[0].0, reading).unwrap();
        assert_eq!(step.key, StepKey::Id(KeyId::text("a")));
        assert_eq!(step.position(&pairs), Some(1));

        // A collection definition is one too, told apart by its origin.
        let pairs = pairs_of("? &k [a]\n: 1\n*k : 2\n");
        let step = KeyStep::of_alias_key(&pairs[1].0, &pairs[0].0, reading).unwrap();
        assert!(step.is_collection());
        assert_eq!(step.position(&pairs), Some(1));
        assert!(step.key.matches(&pairs[0].0, reading));
        assert!(!step.key.matches(&pairs[1].0, reading));
    }

    #[test]
    fn a_step_to_a_collection_key_is_stale_once_the_key_is_rewritten() {
        let reading = reading(Schema::Yaml12);
        let mut pairs = pairs_of("? [a]\n: 1\n? [a]\n: 2\n? {a: 1}\n: 3\n");
        let steps: Vec<KeyStep> = pairs
            .iter()
            .map(|(key, _)| KeyStep::of(key, reading).unwrap())
            .collect();
        for (position, step) in steps.iter().enumerate() {
            assert_eq!(step.position(&pairs), Some(position));
        }

        // The same collection, written anew, is another key node.
        let kind = pairs[1].0.kind.clone();
        pairs[1].0 = YamlNode::new(kind, Default::default()).with_fresh_serial();
        assert_eq!(steps[1].position(&pairs), None);

        // A key node that is no collection any more, whatever its origin.
        pairs[2].0.kind = YamlNodeKind::Null;
        assert_eq!(steps[2].position(&pairs), None);
        assert_eq!(steps[0].position(&pairs), Some(0));
    }

    #[test]
    fn the_nearest_item_is_found_from_any_start() {
        let items = [1, 0, 0, 1, 0];
        let found: Vec<_> = (0..8)
            .map(|start| nearest(&items, start, |item| *item == 1))
            .collect();
        assert_eq!(
            found,
            [0, 0, 3, 3, 3, 3, 3, 3].map(Some),
            "starting past the end searches backwards"
        );
        assert_eq!(nearest(&items, 2, |item| *item == 2), None);
        assert_eq!(nearest::<u8>(&[], 0, |_| true), None);
    }

    #[test]
    fn a_step_finds_its_entry_wherever_it_last_saw_it() {
        let reading = reading(Schema::Yaml12);
        let mut pairs = pairs_of("a: 1\nb: 2\nc: 3\nd: 4\n");
        let step = KeyStep::of(&pairs[2].0, reading).unwrap();
        for last_seen in 0..6 {
            let step = step.clone().at(last_seen);
            assert_eq!(step.position(&pairs), Some(2));
            assert_eq!(step.is_in_place(&pairs), last_seen == 2);
        }

        // Another entry now sits where the step last saw its own.
        let seen = step.clone().at(2);
        assert_eq!(seen, step, "where an entry was seen is not what it is");
        pairs.remove(0);
        assert!(!seen.is_in_place(&pairs));
        assert_eq!(seen.position(&pairs), Some(1));
        pairs.remove(1);
        assert_eq!(seen.position(&pairs), None);
    }

    #[test]
    fn a_step_stays_on_its_repeat_of_a_key() {
        let mut pairs = pairs_of("a: 1\nb: 2\na: 3\n1: 4\n\"a\": 5\n");
        let reading = reading(Schema::Yaml12);
        let steps: Vec<KeyStep> = pairs
            .iter()
            .map(|(key, _)| KeyStep::of(key, reading).unwrap())
            .collect();
        for (position, step) in steps.iter().enumerate() {
            assert_eq!(step.position(&pairs), Some(position));
        }
        assert_ne!(steps[0], steps[2]);

        // Removing a later repeat leaves the first one where it was.
        pairs.remove(4);
        pairs.remove(2);
        assert_eq!(steps[0].position(&pairs), Some(0));
        assert_eq!(steps[2].position(&pairs), None);
    }
}
