//! The signatures the duplicate-key checks compare mapping keys by.
//!
//! Two keys are the same key exactly when their signatures are equal. A
//! signature is a number, handed out by [`KeySignatures`]: a scalar gets one
//! for its value written out with its type, so equal values Python would put
//! in one `dict` slot (`1`, `1.0` and `True`) share one. A collection gets one
//! for the signatures of its direct children.
//!
//! Why not write a collection out in full: that makes deep keys expensive
//! twice over. A key nested `d` levels deep takes `d * d` work to write out,
//! since every level copies the text of the levels inside it. And every
//! mapping inside that key has already written out its own keys, the same
//! levels again, for its own duplicate-key check. A document of such keys
//! took seconds per kilobyte. Numbering each collection from its children's
//! signatures, and signing each node once, keeps the check linear in the size
//! of the input.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::num::NonZeroUsize;

use super::{DecodeError, HandledTags, KeyRules, Value};
use crate::resolver::bigint;
use crate::scanner::Span;

/// The signature of a mapping key, or of a node inside one. Signatures are
/// only comparable when the same [`KeySignatures`] handed them out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct KeySignature(NonZeroUsize);

/// The signatures of the keys one mapping holds so far, for its duplicate-key
/// check. Every key of a document passes through one, so it hashes with
/// `ahash`: much faster than the standard hasher, and still seeded at random.
pub(crate) type SeenKeys = HashSet<KeySignature, ahash::RandomState>;

/// A collection inside a mapping key, or a node under a custom tag something
/// handles, by the signatures of its children: two are the same key exactly
/// when these are equal.
#[derive(PartialEq, Eq, Hash)]
pub(crate) enum Collection {
    /// A sequence, by its items in order.
    Sequence(Vec<KeySignature>),
    /// A mapping, by its keys and values in order: key, value, key, value.
    /// Order counts, as it always has for these checks.
    Mapping(Vec<KeySignature>),
    /// A node under a custom tag something handles, by the tag and the node.
    /// A tag nothing handles is transparent, so its node signs as untagged.
    Tagged(String, KeySignature),
}

/// Hands out a number for each distinct key one duplicate-key check meets, so
/// a signature stays small however deep a key nests.
#[derive(Default)]
pub(crate) struct KeySignatures {
    /// Scalars, by their value written out with its type. Every scalar key
    /// is looked up here, so this hashes with `ahash` too (see [`SeenKeys`]).
    scalars: HashMap<String, KeySignature, ahash::RandomState>,
    collections: HashMap<Collection, KeySignature, ahash::RandomState>,
    /// Where a scalar is written out before it is looked up, so signing a
    /// scalar seen before allocates nothing.
    text: String,
}

impl KeySignatures {
    /// The signature of the scalar written out as `text`.
    pub(crate) fn scalar(&mut self, text: fmt::Arguments<'_>) -> KeySignature {
        self.text.clear();
        // Writing to a `String` cannot fail.
        let _ = self.text.write_fmt(text);

        if let Some(&signature) = self.scalars.get(self.text.as_str()) {
            return signature;
        }
        let signature = self.next();
        self.scalars.insert(self.text.clone(), signature);
        signature
    }

    /// The signature of `collection`, the same for every equal one.
    pub(crate) fn collection(&mut self, collection: Collection) -> KeySignature {
        #[cfg(test)]
        COLLECTIONS_SIGNED.set(COLLECTIONS_SIGNED.get() + 1);

        let next = self.next();
        *self.collections.entry(collection).or_insert(next)
    }

    /// A signature not handed out yet.
    fn next(&self) -> KeySignature {
        let count = self.scalars.len() + self.collections.len();
        KeySignature(NonZeroUsize::MIN.saturating_add(count))
    }
}

#[cfg(test)]
thread_local! {
    /// How many times this thread signed a collection, so a test can tell a
    /// key signed once per node from one signed again at every level.
    static COLLECTIONS_SIGNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many collections this thread has signed so far. A test reads it before
/// and after a decode to count the work the duplicate-key check did.
#[cfg(test)]
pub(crate) fn collections_signed() -> usize {
    COLLECTIONS_SIGNED.get()
}

/// A decoded node and, while a key the duplicate-key check compares is being
/// decoded, its signature.
pub(super) struct Node<'input> {
    pub(super) value: Value<'input>,
    pub(super) signature: Option<KeySignature>,
}

/// Signs the keys a decoder checks for duplicates, as it decodes them.
///
/// A key is signed bottom up: a scalar from its value, and a collection from
/// the signatures its children got as they were decoded. Every node of a key
/// is signed once, however many mappings the key holds, which is what keeps a
/// deeply nested key from being walked again at every level.
#[derive(Default)]
pub(super) struct KeySigning<'tags> {
    /// Whether the duplicate-key check is on. Off, nothing is ever signed.
    enabled: bool,
    /// The custom tags the caller handles. Any other custom tag is
    /// transparent, so `!t a` signs as `a`.
    handled: HandledTags<'tags>,
    /// Whether the node being decoded is part of a key the check compares,
    /// so it needs a signature for that key's.
    in_key: bool,
    /// Made on first use: with the check off, a decode never pays for
    /// the tables (or for seeding their hashers).
    signatures: Option<KeySignatures>,
}

impl<'tags> KeySigning<'tags> {
    pub(super) fn new(enabled: bool, handled: HandledTags<'tags>) -> Self {
        Self {
            enabled,
            handled,
            ..Self::default()
        }
    }

    /// The tables signatures come from, made on first use.
    fn signatures(&mut self) -> &mut KeySignatures {
        self.signatures.get_or_insert_with(KeySignatures::default)
    }

    /// Whether the node being decoded is part of a key being signed.
    #[inline(always)]
    pub(super) fn in_key(&self) -> bool {
        self.in_key
    }

    /// Start decoding a key the duplicate-key check compares. Returns what
    /// [`KeySigning::end_key`] restores, since a key can hold keys of its own.
    #[inline(always)]
    pub(super) fn start_key(&mut self) -> bool {
        let outer = self.in_key;
        self.in_key |= self.enabled;
        outer
    }

    /// Finish decoding a key, back in the context [`KeySigning::start_key`]
    /// returned.
    #[inline(always)]
    pub(super) fn end_key(&mut self, outer: bool) {
        self.in_key = outer;
    }

    /// `value` as a node, signed inside a key by walking it: for a scalar, and
    /// for anything else whose children were not signed as they were decoded,
    /// such as an alias's copy of its anchor.
    #[inline(always)]
    pub(super) fn node<'input>(&mut self, value: Value<'input>) -> Node<'input> {
        let signature = self.in_key.then(|| self.signature_of(&value));
        Node { value, signature }
    }

    /// A mapping of `pairs` as a node. Inside a key, `signatures` holds the
    /// signatures of its keys and values in order; outside one it is empty.
    #[inline]
    pub(super) fn mapping<'input>(
        &mut self,
        pairs: Vec<(Value<'input>, Value<'input>)>,
        signatures: Vec<KeySignature>,
    ) -> Node<'input> {
        let signature = self.in_key.then(|| {
            debug_assert_eq!(signatures.len(), 2 * pairs.len());
            self.signatures()
                .collection(Collection::Mapping(signatures))
        });
        Node {
            value: Value::Mapping(pairs),
            signature,
        }
    }

    /// A sequence of `items` as a node. Inside a key, `signatures` holds the
    /// signatures of its items in order; outside one it is empty.
    #[inline]
    pub(super) fn sequence<'input>(
        &mut self,
        items: Vec<Value<'input>>,
        signatures: Vec<KeySignature>,
    ) -> Node<'input> {
        let signature = self.in_key.then(|| {
            debug_assert_eq!(signatures.len(), items.len());
            self.signatures()
                .collection(Collection::Sequence(signatures))
        });
        Node {
            value: Value::Sequence(items),
            signature,
        }
    }

    /// A flow sequence's single-pair mapping (`[a: b]`) as a node. Its one key
    /// has nothing to repeat, so it is not checked.
    pub(super) fn single_pair<'input>(
        &mut self,
        key: Node<'input>,
        value: Node<'input>,
    ) -> Node<'input> {
        let mut mapping = MappingBuilder::new();
        mapping.push_unchecked(key, value);
        mapping.finish(self)
    }

    /// The collection `node` under `tag`, wrapped the way
    /// [`super::with_custom_tag`] wraps it, its signature included. A tag
    /// nothing handles leaves the signature as it was.
    #[inline(always)]
    pub(super) fn tagged<'input>(&mut self, tag: Option<&str>, node: Node<'input>) -> Node<'input> {
        let value = super::with_custom_tag(tag, node.value);
        let signature = match (&value, node.signature) {
            (Value::Tagged(tag, _), Some(inner)) if !self.handled.is_transparent(tag) => Some(
                self.signatures()
                    .collection(Collection::Tagged(tag.clone(), inner)),
            ),
            (_, signature) => signature,
        };
        Node { value, signature }
    }

    /// The signature of `value`, walked in full.
    fn signature_of(&mut self, value: &Value<'_>) -> KeySignature {
        let signatures = self.signatures();
        match value {
            Value::Null => signatures.scalar(format_args!("null")),
            // Python: `True == 1`, `False == 0` (equal and same hash), so a
            // bool collides with the matching integer.
            Value::Bool(b) => signatures.scalar(format_args!("n:{}", i64::from(*b))),
            Value::Int(i) => signatures.scalar(format_args!("n:{i}")),
            // Every spelling of one big integer shares its identity, and one
            // that fits an `i64` signs as that integer.
            Value::BigInt(s) => signatures.scalar(format_args!("n:{}", bigint::identity(s))),
            // An integral, in-range float shares a signature with the equal
            // integer (`1.0` collides with `1`); any other float keys off its
            // bit pattern.
            Value::Float(f) => {
                if f.is_finite()
                    && f.fract() == 0.0
                    && (-9.223_372_036_854_776e18..9.223_372_036_854_776e18).contains(f)
                {
                    signatures.scalar(format_args!("n:{}", *f as i64))
                } else {
                    signatures.scalar(format_args!("f:{}", f.to_bits()))
                }
            }
            // The length marks where the string ends.
            Value::String(s) => signatures.scalar(format_args!("s:{}:{s}", s.len())),
            // A `date` and a `datetime` are distinct Python values (and
            // unequal), and their ISO renderings differ, so the ISO text is a
            // faithful equality key.
            Value::Timestamp(ts) => signatures.scalar(format_args!("ts:{}", ts.to_iso())),
            Value::Tagged(tag, inner) if self.handled.is_transparent(tag) => {
                self.signature_of(inner)
            }
            // An alias is the key it names.
            Value::Shared(shared) => self.signature_of(shared.value()),
            Value::Tagged(tag, inner) => {
                let inner = self.signature_of(inner);
                self.signatures()
                    .collection(Collection::Tagged(tag.clone(), inner))
            }
            // An alias's copy can be as deep as the document, so grow the
            // native stack on the way down. See [`crate::stack`].
            Value::Sequence(items) => crate::stack::guard(|| {
                let items = items.iter().map(|item| self.signature_of(item)).collect();
                self.signatures().collection(Collection::Sequence(items))
            }),
            Value::Mapping(pairs) => crate::stack::guard(|| {
                let pairs = pairs
                    .iter()
                    .flat_map(|(key, value)| [key, value])
                    .map(|node| self.signature_of(node))
                    .collect();
                self.signatures().collection(Collection::Mapping(pairs))
            }),
        }
    }
}

/// A mapping as a decoder builds it, pair by pair, with the duplicate-key
/// check and, inside a key, the signatures its own is made of.
pub(super) struct MappingBuilder<'input> {
    pairs: Vec<(Value<'input>, Value<'input>)>,
    /// The signature of every checked key so far, for the duplicate-key
    /// check. Made for the first key that check signs, so with the check off
    /// a mapping never builds (or seeds) one.
    seen: Option<SeenKeys>,
    /// Inside a key: the signatures of every key and value so far.
    signatures: Vec<KeySignature>,
}

impl<'input> MappingBuilder<'input> {
    #[inline]
    pub(super) fn new() -> Self {
        Self {
            pairs: Vec::new(),
            seen: None,
            signatures: Vec::new(),
        }
    }

    /// Add a pair, once its key passes the duplicate-key check (see
    /// [`KeyRules::check_duplicate_key`]) against the keys before it.
    #[inline]
    pub(super) fn push_checked(
        &mut self,
        rules: KeyRules,
        signing: &KeySigning,
        mut key: Node<'input>,
        mut value: Node<'input>,
        span: Span,
        warnings: &mut Vec<String>,
    ) -> Result<(), DecodeError> {
        // Outside a key the checked key is signed for the check alone.
        if signing.in_key() {
            self.signatures.extend(key.signature);
            self.signatures.extend(value.signature);
        }

        // A key is signed exactly when the check is on.
        if let Some(signature) = key.signature {
            let seen = self.seen.get_or_insert_with(SeenKeys::default);
            let checked = rules.check_duplicate_key(seen, &key.value, signature, span, warnings);

            // A repeat refused as an error leaves the pair to drop here, and
            // it can be as deep as the nesting cap.
            crate::stack::release_on_error(checked, [&mut key.value, &mut value.value])?;
        }
        self.pairs.push((key.value, value.value));
        Ok(())
    }

    /// Add a pair whose key is not checked: the one pair of a flow
    /// sequence's single-pair mapping (`[a: b]`) has nothing to repeat.
    #[inline]
    pub(super) fn push_unchecked(&mut self, key: Node<'input>, value: Node<'input>) {
        self.signatures.extend(key.signature);
        self.signatures.extend(value.signature);
        self.pairs.push((key.value, value.value));
    }

    /// The finished mapping, as a node.
    #[inline(always)]
    pub(super) fn finish(self, signing: &mut KeySigning) -> Node<'input> {
        // The pairs move on into the node, so the error-path drop below has
        // nothing to do. Skipping it keeps that drop off the hot path, where
        // every finished collection would otherwise pay for it.
        let mut builder = std::mem::ManuallyDrop::new(self);
        let pairs = std::mem::take(&mut builder.pairs);
        let signatures = std::mem::take(&mut builder.signatures);
        builder.seen = None;
        signing.mapping(pairs, signatures)
    }
}

impl Drop for MappingBuilder<'_> {
    /// A builder still holding pairs is dropped on an error, before the
    /// mapping is finished. A pair decoded before the error can be as deep as
    /// the nesting cap, so it drops without recursing.
    fn drop(&mut self) {
        if !self.pairs.is_empty() {
            let pairs = std::mem::take(&mut self.pairs);
            crate::stack::drop_value_tree(Value::Mapping(pairs));
        }
    }
}

/// A sequence as a decoder builds it, item by item, with the signatures its
/// own is made of inside a key.
pub(super) struct SequenceBuilder<'input> {
    items: Vec<Value<'input>>,
    /// Inside a key: the signatures of every item so far.
    signatures: Vec<KeySignature>,
}

impl<'input> SequenceBuilder<'input> {
    #[inline]
    pub(super) fn new() -> Self {
        Self {
            items: Vec::new(),
            signatures: Vec::new(),
        }
    }

    #[inline(always)]
    pub(super) fn push(&mut self, item: Node<'input>) {
        self.signatures.extend(item.signature);
        self.items.push(item.value);
    }

    /// Take the last item back, for a flow pair that turns out to be its key
    /// (`[[a]: b]`).
    pub(super) fn pop(&mut self) -> Option<Node<'input>> {
        let value = self.items.pop()?;
        // Items carry signatures exactly inside a key, so the last signature
        // is the last item's.
        Some(Node {
            value,
            signature: self.signatures.pop(),
        })
    }

    /// The finished sequence, as a node.
    #[inline(always)]
    pub(super) fn finish(self, signing: &mut KeySigning) -> Node<'input> {
        // As for a mapping: the items move on into the node, so the error-path
        // drop below is skipped.
        let mut builder = std::mem::ManuallyDrop::new(self);
        let items = std::mem::take(&mut builder.items);
        let signatures = std::mem::take(&mut builder.signatures);
        signing.sequence(items, signatures)
    }
}

impl Drop for SequenceBuilder<'_> {
    /// A builder still holding items is dropped on an error, before the
    /// sequence is finished. An item decoded before the error can be as deep
    /// as the nesting cap, so it drops without recursing.
    fn drop(&mut self) {
        if !self.items.is_empty() {
            let items = std::mem::take(&mut self.items);
            crate::stack::drop_value_tree(Value::Sequence(items));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::collections_signed;
    use crate::decode::{decode_collecting, HandledTags, WarnOptions};
    use crate::resolver::Schema;
    use crate::roundtrip::composer;

    /// A key nested `depth` levels deep, in every spelling that nests a key in
    /// a key, each written twice in one mapping, so the check has a repeat to
    /// find on the third line.
    fn nested_keys(depth: usize) -> Vec<String> {
        let keys = [
            format!("{}k", "? ".repeat(depth)),
            format!("{}k", "- ? ".repeat(depth)),
            format!("{}k{}", "{? ".repeat(depth), " : v}".repeat(depth)),
            format!("{}k{}", "[".repeat(depth), ": v]".repeat(depth)),
            format!("{}k{}", "!t {? ".repeat(depth), " : v}".repeat(depth)),
        ];
        keys.iter()
            .map(|key| format!("? {key}\n: 1\n? {key}\n: 2\n"))
            .collect()
    }

    /// How many collections the duplicate-key checks sign for `input`: the
    /// decoder in error mode and in warn mode, and both checks of the AST
    /// path.
    fn signed_by_each_check(input: &str) -> Vec<usize> {
        let warn = WarnOptions {
            duplicate_keys: true,
            ..Default::default()
        };
        let mut counts = Vec::new();
        let mut count = |check: &dyn Fn()| {
            let before = collections_signed();
            check();
            counts.push(collections_signed() - before);
        };

        // Every input here repeats a key on its third line. The outcome is
        // checked too, so a decode that stops early cannot pass for one that
        // signs little.
        for error_mode in [true, false] {
            count(&|| {
                let result = decode_collecting(
                    input,
                    Schema::Yaml12,
                    error_mode,
                    false,
                    false,
                    false,
                    warn,
                    HandledTags::None,
                );

                if error_mode {
                    let error = result.expect_err("the key repeats");
                    assert_eq!((error.span.line, error.span.column), (2, 0), "{input}");
                } else {
                    let (_, warnings) = result.expect("a repeat only warns");
                    assert_eq!(warnings.len(), 1, "{input}: {warnings:?}");
                    assert!(warnings[0].contains("duplicate"), "{input}: {warnings:?}");
                }
            });
        }
        let nodes = composer::compose(input).expect("valid YAML");
        count(&|| {
            let _ =
                composer::check_duplicate_keys(&nodes, Schema::Yaml12, false, HandledTags::None);
        });
        count(&|| {
            let _ =
                composer::collect_duplicate_keys(&nodes, Schema::Yaml12, false, HandledTags::None);
        });
        counts
    }

    #[test]
    fn a_nested_key_is_signed_once_per_collection() {
        // Signing a key again at every level it nests signs about
        // `depth * depth` collections here; signing each once, a few per level.
        let depth = 200;
        for input in nested_keys(depth) {
            for (check, signed) in signed_by_each_check(&input).into_iter().enumerate() {
                assert!(
                    signed <= 4 * depth,
                    "check {check} signed {signed} collections at depth {depth}: {input:.40}"
                );
            }
        }
    }

    #[test]
    fn a_nested_key_still_repeats() {
        for input in nested_keys(20) {
            let error = decode_collecting(
                &input,
                Schema::Yaml12,
                true,
                false,
                false,
                false,
                WarnOptions::default(),
                HandledTags::None,
            )
            .expect_err("the key repeats");
            assert_eq!((error.span.line, error.span.column), (2, 0), "{input}");

            let nodes = composer::compose(&input).expect("valid YAML");
            let error =
                composer::check_duplicate_keys(&nodes, Schema::Yaml12, false, HandledTags::None)
                    .expect_err("the key repeats");
            assert_eq!(error.span.line, 2, "{input}");
        }
    }

    #[test]
    fn scalar_keys_sign_no_collections() {
        let input = "a: 1\nb: [1, {c: 2}]\na: 3\n";
        assert_eq!(signed_by_each_check(input), [0; 4]);
    }
}
