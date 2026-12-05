//! Mapping key identity on the round-trip AST.
//!
//! A round-trip document addresses a mapping entry by its key, and that key
//! has to be the same key `to_dict()` and `loads` see: the scalar's value as
//! the document's schema reads it, not its source text. So `"1"` and `1` are
//! two keys, `yes` is `True` under YAML 1.1, `~`, `null` and an empty key are
//! all `None`, and `1`, `1.0` and `true` (under 1.1) are one key, as they are
//! in a Python `dict`. A custom tag does not change a key's identity, since
//! `to_dict()` drops it too.
//!
//! A merge directive (a plain `<<`, or a key tagged `!!merge`) is not the
//! string `<<`: `"<<": a` next to `<<: {x: 1}` gives `to_dict()` both the key
//! `'<<'` and the merged `'x'`. So it has an identity of its own,
//! [`KeyId::Merge`]. A lookup by the string `"<<"` still reaches a merge
//! directive when the mapping has no literal `<<` key (see [`last_merge`]).
//!
//! [`KeyId`] is that identity, owned, so a path into the tree can hold it.
//! [`KeyId::matches`] compares it with a key node in place: the common case,
//! a string key compared with keys of other spellings, decides on the source
//! text alone and never allocates.
//!
//! The duplicate-key check signs keys its own way (the composer's
//! `KeySigner`): it interns signatures for one compose, and a custom tag a
//! tag handler resolves is part of the key there. A round-trip document runs
//! no handler, so there every custom tag is transparent, as it is here. A
//! lookup needs no interning, so the two stay apart.

use std::borrow::Cow;

use crate::key_text::Reading;
use crate::resolver::bigint::{self, Identity};
use crate::resolver::{ResolvedValue, ScalarKind};
use crate::roundtrip::ast::NodeOrigin;
use crate::roundtrip::value::plain_timestamp;
use crate::roundtrip::{YamlNode, YamlNodeKind};
use crate::scanner::ScalarStyle;

/// The identity of a scalar mapping key, as `to_dict()` would key it.
///
/// Equality follows Python's `==` on the converted keys: a bool, an int and
/// an integral float are one number, so they are folded into one form when
/// the identity is built. What is left of a float (a fraction, an infinity,
/// a NaN) is kept by its bits, which makes a NaN key equal to itself: a path
/// can then still address the entry it sits in, where Python could not look
/// it up at all.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum KeyId {
    /// A key that reads as `None`.
    Null,
    /// A key that reads as a string.
    Str(String),
    /// A number that fits an `i64`, a bool included.
    Int(i64),
    /// An integer outside the `i64` range, by its [`bigint::Identity`]: as
    /// Python's `format(value, "x")` writes it, which every spelling and
    /// Python itself reach in linear time, or a very long decimal by its text.
    BigInt(Identity),
    /// A float that is not a whole number in the `i64` range, by its bits.
    Float(u64),
    /// A plain timestamp read as a date or datetime, by its ISO text.
    Timestamp(String),
    /// A merge directive: a plain `<<`, or a key tagged `!!merge`.
    Merge,
}

/// A key node as it reads. A string key's text is borrowed from the node so a
/// comparison with it allocates nothing; only an empty key a tag turns into a
/// string (`? !!str`) owns the text it reads as.
enum KeyRead<'a> {
    Str(Cow<'a, str>),
    Other(KeyId),
}

impl KeyId {
    /// The identity of the mapping key `node` under `reading`, or `None` for a
    /// key that has none of its own: a collection, or an alias.
    pub(crate) fn of(node: &YamlNode, reading: Reading) -> Option<Self> {
        Some(match read(node, reading)? {
            KeyRead::Str(text) => Self::Str(text.into_owned()),
            KeyRead::Other(id) => id,
        })
    }

    /// The identity of a resolved scalar value.
    fn of_resolved(value: ResolvedValue) -> Self {
        match value {
            ResolvedValue::Null => Self::Null,
            ResolvedValue::Bool(value) => Self::Int(i64::from(value)),
            ResolvedValue::Int(value) => Self::Int(value),
            ResolvedValue::BigInt(literal) => Self::of_big_int(&literal),
            ResolvedValue::Float(value) => Self::of_float(value),
            ResolvedValue::String(text) => Self::Str(text),
        }
    }

    /// The identity of a big integer literal. The resolver can call
    /// `-9223372036854775808` big although it fits an `i64`, and a lookup by
    /// that int arrives as a [`KeyId::Int`].
    fn of_big_int(literal: &str) -> Self {
        match bigint::identity(literal) {
            Identity::Int(value) => Self::Int(value),
            identity => Self::BigInt(identity),
        }
    }

    /// The identity of a float: a whole number is the integer it equals.
    pub(crate) fn of_float(value: f64) -> Self {
        if !value.is_finite() || value.fract() != 0.0 {
            return Self::Float(value.to_bits());
        }

        // The `i64` range is [-2^63, 2^63), exactly representable at both ends.
        if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&value) {
            // A negative zero is the integer zero, as `-0.0 == 0` in Python.
            #[allow(clippy::cast_possible_truncation)]
            return Self::Int(value as i64);
        }

        // A whole float this large is an integer, and equals the big integer
        // key with the same identity.
        Self::BigInt(Identity::Big(bigint::float_identity(value)))
    }

    /// Whether the mapping key `key` has this identity under `reading`.
    pub(crate) fn matches(&self, key: &YamlNode, reading: Reading) -> bool {
        match self {
            Self::Str(text) => reads_as_str(key, text, reading),
            _ => matches!(read(key, reading), Some(KeyRead::Other(other)) if *self == other),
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

    matches!(read(key, reading), Some(KeyRead::Str(other)) if other == text)
}

/// The position of the last key of `pairs` that reads as the string `text`
/// under `reading`, the entry `to_dict()` keeps for it.
///
/// This is the hot loop of a lookup by `str`, so it compares spellings alone
/// and resolves only a key spelled `text`. A key spelled otherwise reads as a
/// string only when it is an empty key a tag makes the empty string
/// (`? !!str`), so a lookup by `""` takes the full check.
pub(crate) fn last_reading_as_str(
    pairs: &[(YamlNode, YamlNode)],
    text: &str,
    reading: Reading,
) -> Option<usize> {
    if text.is_empty() {
        return pairs
            .iter()
            .rposition(|(key, _)| reads_as_str(key, text, reading));
    }

    pairs.iter().rposition(|(key, _)| {
        matches!(&key.kind, YamlNodeKind::Scalar(lexeme, _) if lexeme == text)
            && reads_as_str(key, text, reading)
    })
}

/// Whether a lookup by the string `text` addresses a merge directive of
/// `pairs`: `text` is `<<`, and no key of `pairs` is the literal string.
pub(crate) fn str_addresses_merge(
    pairs: &[(YamlNode, YamlNode)],
    text: &str,
    reading: Reading,
) -> bool {
    text == "<<" && !has_literal_merge_string(pairs, reading)
}

/// Whether a key of `pairs` is the literal string `<<`, which a lookup by
/// `"<<"` then addresses instead of any merge directive.
pub(crate) fn has_literal_merge_string(pairs: &[(YamlNode, YamlNode)], reading: Reading) -> bool {
    last_reading_as_str(pairs, "<<", reading).is_some()
}

/// The last merge directive of `pairs`, when `text` is `<<`: a mapping with
/// no literal `<<` key is looked up by `"<<"` there, so `doc["<<"]` keeps
/// reaching `<<: *base`.
pub(crate) fn last_merge(
    pairs: &[(YamlNode, YamlNode)],
    text: &str,
    reading: Reading,
) -> Option<usize> {
    if text != "<<" {
        return None;
    }

    pairs
        .iter()
        .rposition(|(key, _)| KeyId::Merge.matches(key, reading))
}

/// How the mapping key `node` reads under `reading`, the way the value
/// conversion behind `to_dict()` reads it. `None` for a collection or an
/// alias, which has no identity of its own here.
fn read(node: &YamlNode, reading: Reading) -> Option<KeyRead<'_>> {
    let tag = node.resolved_tag();
    match &node.kind {
        YamlNodeKind::Scalar(text, style) => {
            if let Some(timestamp) = plain_timestamp(text, *style, tag, reading.resolve_timestamps)
            {
                return Some(KeyRead::Other(KeyId::Timestamp(timestamp.to_iso())));
            }

            Some(match reading.schema.classify(text, *style, tag) {
                ScalarKind::Str => KeyRead::Str(Cow::Borrowed(text)),
                ScalarKind::Merge => KeyRead::Other(KeyId::Merge),
                ScalarKind::Null => KeyRead::Other(KeyId::Null),
                ScalarKind::Bool(value) => KeyRead::Other(KeyId::Int(i64::from(value))),
                ScalarKind::Int(value) => KeyRead::Other(KeyId::Int(value)),
                ScalarKind::Float(value) => KeyRead::Other(KeyId::of_float(value)),
                // Only the full resolve has the digits, and only for this
                // rare kind is it worth the allocation.
                ScalarKind::BigInt => KeyRead::Other(KeyId::of_resolved(
                    reading.schema.resolve(text, *style, tag),
                )),
            })
        }
        // An empty key is null unless a tag says otherwise (`? !!str` is the
        // empty string, `? !!merge` a merge directive), as the value
        // conversion reads it.
        YamlNodeKind::Null => Some(match tag {
            Some(tag)
                if reading.schema.classify("", ScalarStyle::Plain, Some(tag))
                    == ScalarKind::Merge =>
            {
                KeyRead::Other(KeyId::Merge)
            }
            Some(tag) => {
                match KeyId::of_resolved(reading.schema.resolve("", ScalarStyle::Plain, Some(tag)))
                {
                    KeyId::Str(text) => KeyRead::Str(Cow::Owned(text)),
                    id => KeyRead::Other(id),
                }
            }
            None => KeyRead::Other(KeyId::Null),
        }),
        YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_) | YamlNodeKind::Alias(_) => None,
    }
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
/// A key can be rewritten through a cursor on the key node (`node.value = 2`).
/// The new key node has an origin of its own, so a step to the old one is
/// stale instead of quietly reaching another entry. The identity is checked
/// too, so a key node that reads as another key no longer counts either.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct KeyStep {
    pub(crate) id: KeyId,
    pub(crate) reading: Reading,
    /// Where the key node the step was made from came from, or `None` for a
    /// step made without one (only tests do), which lands on the last entry
    /// with the key, as a lookup does.
    pub(crate) origin: Option<NodeOrigin>,
}

impl KeyStep {
    /// The step to the entry keyed by the key node `key`, or `None` when the
    /// key has no identity (a collection or an alias key).
    pub(crate) fn of(key: &YamlNode, reading: Reading) -> Option<Self> {
        Some(Self {
            id: KeyId::of(key, reading)?,
            reading,
            origin: Some(key.origin()),
        })
    }

    /// The step to the entry keyed by the alias `key` (`*k : v`). The key
    /// reads as `target`, the definition it refers to, as `to_dict()` reads
    /// it; `None` when that definition is a collection.
    pub(crate) fn of_alias_key(
        key: &YamlNode,
        target: &YamlNode,
        reading: Reading,
    ) -> Option<Self> {
        Some(Self {
            id: KeyId::of(target, reading)?,
            reading,
            origin: Some(key.origin()),
        })
    }

    /// The position in `pairs` of the entry this step lands on, or `None`
    /// when that entry is gone or its key node was rewritten.
    pub(crate) fn position(&self, pairs: &[(YamlNode, YamlNode)]) -> Option<usize> {
        let Some(origin) = self.origin else {
            return pairs
                .iter()
                .rposition(|(key, _)| self.id.matches(key, self.reading));
        };

        // Every path is followed again on each access, so the cheap origin
        // comparison runs first, and the identity is read only for the one
        // key node it picks. A step most often leads to a late entry, so the
        // search starts at the end.
        let position = pairs.iter().rposition(|(key, _)| key.origin() == origin)?;
        let key = &pairs[position].0;

        // An alias key reads as its definition, which only the document's
        // anchors can find, so its origin alone names it. Rewriting the key
        // gives the entry a key node with an origin of its own.
        (matches!(key.kind, YamlNodeKind::Alias(_)) || self.id.matches(key, self.reading))
            .then_some(position)
    }
}

#[cfg(test)]
mod tests {
    use super::{reads_as_str, KeyId, KeyStep};
    use crate::key_text::Reading;
    use crate::resolver::bigint::Identity;
    use crate::resolver::Schema;
    use crate::roundtrip::composer::compose;
    use crate::roundtrip::{YamlNode, YamlNodeKind};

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
        assert_eq!(keys[0], Some(KeyId::Str("1".into())));
        assert_eq!(keys[1], Some(KeyId::Int(1)));
    }

    #[test]
    fn numbers_fold_as_python_compares_them() {
        let keys = ids("1: a\n1.0: b\n0x1: c\n-0.0: d\n1.5: e\n", Schema::Yaml12);
        assert_eq!(keys[0], keys[1]);
        assert_eq!(keys[0], keys[2]);
        assert_eq!(keys[3], Some(KeyId::Int(0)));
        assert_eq!(keys[4], Some(KeyId::of_float(1.5)));
    }

    #[test]
    fn booleans_follow_the_schema() {
        assert_eq!(ids("yes: a\n", Schema::Yaml11)[0], Some(KeyId::Int(1)));
        assert_eq!(
            ids("yes: a\n", Schema::Yaml12)[0],
            Some(KeyId::Str("yes".into()))
        );
    }

    #[test]
    fn every_spelling_of_null_is_one_key() {
        let keys = ids("~: a\nnull: b\n? \n: c\n", Schema::Yaml12);
        assert!(keys.iter().all(|key| *key == Some(KeyId::Null)));
    }

    #[test]
    fn a_collection_or_alias_key_has_no_identity() {
        let keys = ids("? [a]\n: 1\n&k x: 2\n*k : 3\n", Schema::Yaml12);
        assert_eq!(keys, vec![None, Some(KeyId::Str("x".into())), None]);
    }

    #[test]
    fn a_huge_whole_float_is_the_integer_it_equals() {
        let keys = ids(
            "18446744073709551616: a\n1.8446744073709551616e19: b\n",
            Schema::Yaml12,
        );
        assert_eq!(
            keys[0],
            Some(KeyId::BigInt(Identity::Big("10000000000000000".into())))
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
                Some(KeyId::Str("<<".into())),
                Some(KeyId::Merge),
                Some(KeyId::Merge),
                Some(KeyId::Merge),
                Some(KeyId::Str("<<".into())),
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
        assert_eq!(step.id, KeyId::Str("a".into()));
        assert_eq!(step.position(&pairs), Some(1));

        // A collection definition gives the key no identity to step by.
        let pairs = pairs_of("? &k [a]\n: 1\n*k : 2\n");
        assert!(KeyStep::of_alias_key(&pairs[1].0, &pairs[0].0, reading).is_none());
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
