//! The signatures the duplicate-key checks and the merge compare mapping keys
//! by.
//!
//! Two keys are the same key exactly when their signatures are equal. A
//! signature is a number, handed out by [`KeySignatures`]: a scalar gets one
//! for its [`ScalarKey`], so equal values Python would put in one `dict` slot
//! (`1`, `1.0` and `True`) share one. A collection gets one for the
//! signatures of its direct children, and follows the `dict` as well: there a
//! mapping is the tuple of its pairs, so `{a: 1}` and `[[a, 1]]` share one.
//!
//! Why not write a collection out in full: that makes deep keys expensive
//! twice over. A key nested `d` levels deep takes `d * d` work to write out,
//! since every level copies the text of the levels inside it. And every
//! mapping inside that key has already written out its own keys, the same
//! levels again, for its own duplicate-key check. A document of such keys
//! took seconds per kilobyte. Numbering each collection from its children's
//! signatures, and signing each node once, keeps the check linear in the size
//! of the input.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;

use super::{DecodeError, HandledTags, KeyRules, LoadWarning, Value};
use crate::fallible::{self, OutOfMemory};
use crate::resolver::timestamp;
use crate::scalar_key::{KeyEquality, ScalarKey};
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
    /// A sequence, by its items in order. A mapping Python compares is one
    /// too (see [`KeySignatures::mapping`]).
    Sequence(Vec<KeySignature>),
    /// A mapping a handler sees as written, so not the sequence of its pairs,
    /// by its keys and values in order: key, value, key, value.
    Mapping(Vec<KeySignature>),
    /// A node under a custom tag something handles, by the tag and the node.
    /// A tag nothing handles is transparent, so its node signs as untagged.
    Tagged(String, KeySignature),
    /// An alias to no anchor, by its name, so it only repeats itself. The
    /// parser rejects one, so only a tree built some other way holds it.
    Alias(String),
}

/// Hands out a number for each distinct key one duplicate-key check or merge
/// meets, so a signature stays small however deep a key nests. A scalar's
/// [`ScalarKey`] can borrow its text for as long as `'k`.
#[derive(Default)]
pub(crate) struct KeySignatures<'k> {
    /// Scalars, by their identity. Every scalar key is looked up here, so
    /// this hashes with `ahash` too (see [`SeenKeys`]).
    scalars: HashMap<ScalarKey<'k>, KeySignature, ahash::RandomState>,
    /// String scalars, by their text. Kept apart from `scalars` so a lookup
    /// can probe with a plain `&str` and copy an owned text (a quoted scalar
    /// with escapes) only the first time it is seen, not on every alias of it.
    strings: HashMap<Cow<'k, str>, KeySignature, ahash::RandomState>,
    collections: HashMap<Collection, KeySignature, ahash::RandomState>,
}

impl<'k> KeySignatures<'k> {
    /// The signature of the scalar `key`, the same for every equal one.
    pub(crate) fn scalar(&mut self, key: ScalarKey<'k>) -> Result<KeySignature, OutOfMemory> {
        if let ScalarKey::Str(text) = &key {
            return self.string(text);
        }

        let next = self.next();
        self.scalars.try_reserve(1)?;
        Ok(*self.scalars.entry(key).or_insert(next))
    }

    /// The signature of the string scalar `text`, the same for every equal
    /// one. Copies an owned `text` only when it is new.
    // It takes the `Cow`, not a `&str`, so a borrowed text stays borrowed
    // when stored instead of being copied.
    #[allow(clippy::ptr_arg)]
    fn string(&mut self, text: &Cow<'k, str>) -> Result<KeySignature, OutOfMemory> {
        if let Some(signature) = self.strings.get(text.as_ref()) {
            return Ok(*signature);
        }

        let next = self.next();
        let text = match text {
            Cow::Borrowed(text) => Cow::Borrowed(*text),
            Cow::Owned(text) => Cow::Owned(fallible::copy_text(text)?),
        };
        fallible::insert(&mut self.strings, text, next)?;
        Ok(next)
    }

    /// The signature of `collection`, the same for every equal one.
    pub(crate) fn collection(
        &mut self,
        collection: Collection,
    ) -> Result<KeySignature, OutOfMemory> {
        #[cfg(test)]
        COLLECTIONS_SIGNED.set(COLLECTIONS_SIGNED.get() + 1);

        let next = self.next();
        self.collections.try_reserve(1)?;
        Ok(*self.collections.entry(collection).or_insert(next))
    }

    /// The signature of a sequence, from those of its items in order.
    pub(crate) fn sequence(
        &mut self,
        items: Vec<KeySignature>,
    ) -> Result<KeySignature, OutOfMemory> {
        self.collection(Collection::Sequence(items))
    }

    /// The signature of a mapping, from those of its keys and values in order:
    /// key, value, key, value.
    ///
    /// As a `dict` key a mapping is the tuple of its pairs, so to Python it is
    /// the very key a sequence of those pairs is: `{}` and `[]` are both `()`.
    /// A handler still sees a mapping apart from a sequence, so the two differ
    /// where keys compare by [`KeyEquality::SameType`]. Order counts in both.
    pub(crate) fn mapping(
        &mut self,
        keys_and_values: Vec<KeySignature>,
        equality: KeyEquality,
    ) -> Result<KeySignature, OutOfMemory> {
        if equality == KeyEquality::SameType {
            return self.collection(Collection::Mapping(keys_and_values));
        }

        let pairs = keys_and_values.as_chunks::<2>().0.iter();
        let pairs = fallible::collect(pairs.map(|pair| self.sequence(pair.to_vec())))?;
        self.sequence(pairs)
    }

    /// The signature of the decoded `value`, walked in full. A custom tag
    /// `handled` handles is part of the key, and what it tags compares by
    /// [`KeyEquality::SameType`]; any other custom tag is transparent.
    /// `equality` is how the scalars around `value` compare.
    pub(crate) fn value(
        &mut self,
        value: &Value<'k>,
        handled: HandledTags<'_>,
        equality: KeyEquality,
    ) -> Result<KeySignature, OutOfMemory> {
        match value {
            Value::Null => self.scalar(ScalarKey::Null),
            Value::Bool(value) => self.scalar(ScalarKey::bool(*value, equality)),
            Value::Int(value) => self.scalar(ScalarKey::Int(*value)),
            Value::BigInt(literal) => self.scalar(ScalarKey::big_int(literal)),
            Value::Float(value) => self.scalar(ScalarKey::float(*value, equality)),
            Value::String(text) => self.string(text),
            // Written plain so that it reads as a timestamp, and a string of
            // the same text is quoted: they are two keys.
            Value::PlainTimestamp(text) => match timestamp::parse(text) {
                Some(timestamp) => self.scalar(ScalarKey::timestamp(&timestamp, equality)),
                None => self.string(text),
            },
            Value::Timestamp(timestamp) => self.scalar(ScalarKey::timestamp(timestamp, equality)),
            // An alias is the key it names. A complex key, and an alias's copy
            // of one, can be as deep as the document, so grow the native stack
            // on the way down. See [`crate::stack`].
            Value::Shared(shared) => {
                crate::stack::guard(|| self.value(shared.value(), handled, equality))
            }
            Value::Tagged(tag, inner) if handled.is_transparent(tag) => {
                crate::stack::guard(|| self.value(inner, handled, equality))
            }
            Value::Tagged(tag, inner) => crate::stack::guard(|| {
                let inner = self.value(inner, handled, KeyEquality::SameType)?;
                self.collection(Collection::Tagged(tag.clone(), inner))
            }),
            Value::Sequence(items) => crate::stack::guard(|| {
                let items = items.iter();
                let items =
                    fallible::collect(items.map(|item| self.value(item, handled, equality)))?;
                self.sequence(items)
            }),
            Value::Mapping(pairs) => crate::stack::guard(|| {
                let mut keys_and_values = fallible::with_capacity(2 * pairs.len())?;
                for (key, value) in pairs {
                    keys_and_values.push(self.value(key, handled, equality)?);
                    keys_and_values.push(self.value(value, handled, equality)?);
                }
                self.mapping(keys_and_values, equality)
            }),
        }
    }

    /// A signature not handed out yet.
    fn next(&self) -> KeySignature {
        let count = self.scalars.len() + self.strings.len() + self.collections.len();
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
/// decoded, its signatures.
pub(super) struct Node<'input> {
    pub(super) value: Value<'input>,
    /// The signature the node has as part of the key it is in.
    pub(super) signature: Option<KeySignature>,
    /// Inside a collection under a handled tag, where the key compares its
    /// scalars by type, the signature the node has as Python compares it:
    /// what the duplicate-key check of a mapping in there compares its own
    /// keys by. `None` wherever the two are the same.
    pub(super) python_signature: Option<KeySignature>,
}

impl Node<'_> {
    /// The signature the duplicate-key check of the mapping this node is a
    /// key of compares it by, when the check is on. A mapping folds its keys
    /// the way its `dict` will, also inside a key under a handled tag.
    fn signature_to_check(&self) -> Option<KeySignature> {
        self.python_signature.or(self.signature)
    }
}

/// The signatures of a collection's children, inside a key: as the key
/// compares them, and, inside a collection under a handled tag, as Python
/// compares them too. Outside a key both stay empty.
#[derive(Default)]
struct ChildSignatures {
    signatures: Vec<KeySignature>,
    python_signatures: Vec<KeySignature>,
}

impl ChildSignatures {
    #[inline(always)]
    fn push(&mut self, node: &Node<'_>) -> Result<(), OutOfMemory> {
        if let Some(signature) = node.signature {
            fallible::push(&mut self.signatures, signature)?;
        }
        if let Some(signature) = node.python_signature {
            fallible::push(&mut self.python_signatures, signature)?;
        }
        Ok(())
    }

    /// Take the last child's signatures back.
    fn pop(&mut self) -> (Option<KeySignature>, Option<KeySignature>) {
        (self.signatures.pop(), self.python_signatures.pop())
    }
}

/// Makes one signature from the `children` of a collection and how they
/// compare.
type Sign<'input> = fn(
    &mut KeySignatures<'input>,
    Vec<KeySignature>,
    KeyEquality,
) -> Result<KeySignature, OutOfMemory>;

/// Signs the keys a decoder checks for duplicates, as it decodes them.
///
/// A key is signed bottom up: a scalar from its value, and a collection from
/// the signatures its children got as they were decoded. Every node of a key
/// is signed once (twice inside a collection under a handled tag, once per
/// way of comparing), however many mappings the key holds, which is what
/// keeps a deeply nested key from being walked again at every level.
#[derive(Default)]
pub(super) struct KeySigning<'tags, 'input> {
    /// Whether the duplicate-key check is on. Off, nothing is ever signed.
    enabled: bool,
    /// The custom tags the caller handles. Any other custom tag is
    /// transparent, so `!t a` signs as `a`.
    handled: HandledTags<'tags>,
    /// Whether the node being decoded is part of a key the check compares,
    /// so it needs a signature for that key's.
    in_key: bool,
    /// How the scalars being decoded compare: by type and value inside a
    /// collection under a handled tag, as Python compares them anywhere else.
    equality: KeyEquality,
    /// Made on first use: with the check off, a decode never pays for
    /// the tables (or for seeding their hashers).
    signatures: Option<KeySignatures<'input>>,
}

impl<'tags, 'input> KeySigning<'tags, 'input> {
    pub(super) fn new(enabled: bool, handled: HandledTags<'tags>) -> Self {
        Self {
            enabled,
            handled,
            ..Self::default()
        }
    }

    /// The tables signatures come from, made on first use.
    fn signatures(&mut self) -> &mut KeySignatures<'input> {
        self.signatures.get_or_insert_with(KeySignatures::default)
    }

    /// Whether the node being decoded is part of a key being signed.
    #[inline(always)]
    pub(super) fn in_key(&self) -> bool {
        self.in_key
    }

    /// Whether the node being decoded needs a signature as Python compares
    /// it, apart from the one it has in its key: inside a collection under a
    /// handled tag in a key.
    #[inline(always)]
    fn signs_twice(&self) -> bool {
        self.in_key && self.equality == KeyEquality::SameType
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

    /// Start decoding the children of a collection under `tag`. Inside a key,
    /// under a tag a handler resolves, they compare by type and value, since
    /// the handler sees them as written. Returns what
    /// [`KeySigning::end_tagged`] restores.
    #[inline(always)]
    pub(super) fn start_tagged(&mut self, tag: Option<&str>) -> KeyEquality {
        let outer = self.equality;
        if let Some(tag) = tag {
            if self.in_key && super::is_custom_tag(tag) && self.handled.handles(tag) {
                self.equality = KeyEquality::SameType;
            }
        }
        outer
    }

    /// Finish decoding a collection's children, back in the context
    /// [`KeySigning::start_tagged`] returned.
    #[inline(always)]
    pub(super) fn end_tagged(&mut self, outer: KeyEquality) {
        self.equality = outer;
    }

    /// `value` as a node, signed inside a key by walking it: for a scalar, and
    /// for anything else whose children were not signed as they were decoded,
    /// such as an alias's copy of its anchor.
    #[inline(always)]
    pub(super) fn node(&mut self, value: Value<'input>) -> Result<Node<'input>, OutOfMemory> {
        let handled = self.handled;
        let mut signature = None;
        if self.in_key {
            let equality = self.equality;
            signature = Some(self.signatures().value(&value, handled, equality)?);
        }

        let mut python_signature = None;
        if self.signs_twice() {
            let equality = KeyEquality::Python;
            python_signature = Some(self.signatures().value(&value, handled, equality)?);
        }

        Ok(Node {
            value,
            signature,
            python_signature,
        })
    }

    /// A collection's signatures, from its children's: `sign` makes one.
    fn collection(
        &mut self,
        children: ChildSignatures,
        sign: Sign<'input>,
    ) -> Result<(Option<KeySignature>, Option<KeySignature>), OutOfMemory> {
        if !self.in_key {
            return Ok((None, None));
        }

        let equality = self.equality;
        let mut python_signature = None;
        if self.signs_twice() {
            let children = children.python_signatures;
            python_signature = Some(sign(self.signatures(), children, KeyEquality::Python)?);
        }
        let signature = sign(self.signatures(), children.signatures, equality)?;
        Ok((Some(signature), python_signature))
    }

    /// A mapping of `pairs` as a node, from the signatures of its keys and
    /// values in order.
    #[inline]
    fn mapping(
        &mut self,
        pairs: Vec<(Value<'input>, Value<'input>)>,
        children: ChildSignatures,
    ) -> Result<Node<'input>, OutOfMemory> {
        debug_assert!(!self.in_key || children.signatures.len() == 2 * pairs.len());
        let signatures = self.collection(children, KeySignatures::mapping);
        let mut value = Value::Mapping(pairs);
        let (signature, python_signature) =
            crate::stack::release_on_error(signatures, [&mut value])?;
        Ok(Node {
            value,
            signature,
            python_signature,
        })
    }

    /// A sequence of `items` as a node, from the signatures of its items in
    /// order.
    #[inline]
    fn sequence(
        &mut self,
        items: Vec<Value<'input>>,
        children: ChildSignatures,
    ) -> Result<Node<'input>, OutOfMemory> {
        debug_assert!(!self.in_key || children.signatures.len() == items.len());
        let signatures =
            self.collection(children, |signatures, items, _| signatures.sequence(items));
        let mut value = Value::Sequence(items);
        let (signature, python_signature) =
            crate::stack::release_on_error(signatures, [&mut value])?;
        Ok(Node {
            value,
            signature,
            python_signature,
        })
    }

    /// A flow sequence's single-pair mapping (`[a: b]`) as a node. Its one key
    /// has nothing to repeat, so it is not checked.
    pub(super) fn single_pair(
        &mut self,
        key: Node<'input>,
        value: Node<'input>,
    ) -> Result<Node<'input>, OutOfMemory> {
        let mut mapping = MappingBuilder::new();
        mapping.push_unchecked(key, value)?;
        mapping.finish(self)
    }

    /// The collection `node` under `tag`, wrapped the way
    /// [`super::with_custom_tag`] wraps it, its signatures included. A tag
    /// nothing handles leaves them as they were. Under a handled tag the node
    /// compares by type whichever way the key around it compares, so it has
    /// one signature.
    #[inline(always)]
    pub(super) fn tagged(
        &mut self,
        tag: Option<&str>,
        node: Node<'input>,
    ) -> Result<Node<'input>, OutOfMemory> {
        let mut value = super::with_custom_tag(tag, node.value);
        let (signature, python_signature) = match (&value, node.signature) {
            (Value::Tagged(tag, _), Some(inner)) if !self.handled.is_transparent(tag) => {
                let tagged = Collection::Tagged(tag.clone(), inner);
                let signature = self.signatures().collection(tagged);
                let signature = crate::stack::release_on_error(signature, [&mut value])?;
                (Some(signature), self.signs_twice().then_some(signature))
            }
            (_, signature) => (signature, node.python_signature),
        };
        Ok(Node {
            value,
            signature,
            python_signature,
        })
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
    children: ChildSignatures,
}

impl<'input> MappingBuilder<'input> {
    #[inline]
    pub(super) fn new() -> Self {
        Self {
            pairs: Vec::new(),
            seen: None,
            children: ChildSignatures::default(),
        }
    }

    /// Add a pair, once its key passes the duplicate-key check (see
    /// [`KeyRules::check_duplicate_key`]) against the keys before it.
    #[inline]
    pub(super) fn push_checked(
        &mut self,
        rules: KeyRules,
        signing: &KeySigning<'_, 'input>,
        mut key: Node<'input>,
        mut value: Node<'input>,
        span: Span,
        warnings: &mut Vec<LoadWarning>,
    ) -> Result<(), DecodeError> {
        // Outside a key the checked key is signed for the check alone.
        if signing.in_key() {
            let pushed = self.push_signatures(&key, &value);
            crate::stack::release_on_error(pushed, [&mut key.value, &mut value.value])?;
        }

        // A key is signed exactly when the check is on.
        if let Some(signature) = key.signature_to_check() {
            let seen = self.seen.get_or_insert_with(SeenKeys::default);
            let checked = rules.check_duplicate_key(seen, &key.value, signature, span, warnings);

            // A repeat refused as an error leaves the pair to drop here, and
            // it can be as deep as the nesting cap.
            crate::stack::release_on_error(checked, [&mut key.value, &mut value.value])?;
        }

        let room = fallible::make_room(&mut self.pairs);
        crate::stack::release_on_error(room, [&mut key.value, &mut value.value])?;
        self.pairs.push((key.value, value.value));
        Ok(())
    }

    /// Add a pair whose key is not checked: the one pair of a flow
    /// sequence's single-pair mapping (`[a: b]`) has nothing to repeat.
    #[inline]
    pub(super) fn push_unchecked(
        &mut self,
        mut key: Node<'input>,
        mut value: Node<'input>,
    ) -> Result<(), OutOfMemory> {
        let pushed = self
            .push_signatures(&key, &value)
            .and_then(|()| fallible::make_room(&mut self.pairs));
        crate::stack::release_on_error(pushed, [&mut key.value, &mut value.value])?;

        self.pairs.push((key.value, value.value));
        Ok(())
    }

    #[inline(always)]
    fn push_signatures(&mut self, key: &Node<'_>, value: &Node<'_>) -> Result<(), OutOfMemory> {
        self.children.push(key)?;
        self.children.push(value)
    }

    /// The finished mapping, as a node.
    #[inline(always)]
    pub(super) fn finish(
        self,
        signing: &mut KeySigning<'_, 'input>,
    ) -> Result<Node<'input>, OutOfMemory> {
        // The pairs move on into the node, so the error-path drop below has
        // nothing to do. Skipping it keeps that drop off the hot path, where
        // every finished collection would otherwise pay for it.
        let mut builder = std::mem::ManuallyDrop::new(self);
        let pairs = std::mem::take(&mut builder.pairs);
        let children = std::mem::take(&mut builder.children);
        builder.seen = None;
        signing.mapping(pairs, children)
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
    children: ChildSignatures,
}

impl<'input> SequenceBuilder<'input> {
    #[inline]
    pub(super) fn new() -> Self {
        Self {
            items: Vec::new(),
            children: ChildSignatures::default(),
        }
    }

    #[inline(always)]
    pub(super) fn push(&mut self, mut item: Node<'input>) -> Result<(), OutOfMemory> {
        let pushed = self
            .children
            .push(&item)
            .and_then(|()| fallible::make_room(&mut self.items));
        crate::stack::release_on_error(pushed, [&mut item.value])?;

        self.items.push(item.value);
        Ok(())
    }

    /// Take the last item back, for a flow pair that turns out to be its key
    /// (`[[a]: b]`).
    pub(super) fn pop(&mut self) -> Option<Node<'input>> {
        let value = self.items.pop()?;
        // Items carry signatures exactly inside a key, so the last signatures
        // are the last item's.
        let (signature, python_signature) = self.children.pop();
        Some(Node {
            value,
            signature,
            python_signature,
        })
    }

    /// The finished sequence, as a node.
    #[inline(always)]
    pub(super) fn finish(
        self,
        signing: &mut KeySigning<'_, 'input>,
    ) -> Result<Node<'input>, OutOfMemory> {
        // As for a mapping: the items move on into the node, so the error-path
        // drop below is skipped.
        let mut builder = std::mem::ManuallyDrop::new(self);
        let items = std::mem::take(&mut builder.items);
        let children = std::mem::take(&mut builder.children);
        signing.sequence(items, children)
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
                    assert!(
                        warnings[0].text(None).contains("duplicate"),
                        "{input}: {warnings:?}"
                    );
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
        // `depth * depth` collections here; signing each once, a few per level
        // (a mapping signs its pairs as well as itself).
        let depth = 200;
        for input in nested_keys(depth) {
            for (check, signed) in signed_by_each_check(&input).into_iter().enumerate() {
                assert!(
                    signed <= 8 * depth,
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

    #[test]
    fn a_nested_key_under_a_handled_tag_is_signed_once_per_collection() {
        // Inside a handled tag every node of a key is signed two ways, by
        // type for the key and as Python compares it for each mapping's own
        // check. Signing the mapping keys in there again at every level would
        // walk all the levels below, and the alias, `depth` times over.
        let depth = 200;
        let alias_items = 20;
        let anchor = format!("[{}]", vec!["[x]"; alias_items].join(", "));
        let input = format!(
            "a: &a {anchor}\n? !t [{}[*a]{}]\n: v\n",
            "{? ".repeat(depth),
            " : 1}".repeat(depth),
        );

        let before = collections_signed();
        let result = decode_collecting(
            &input,
            Schema::Yaml12,
            true,
            false,
            false,
            false,
            WarnOptions::default(),
            HandledTags::All,
        );
        let signed = collections_signed() - before;

        assert!(result.is_ok(), "{result:?}");
        assert!(
            signed <= 8 * (depth + alias_items),
            "signed {signed} collections at depth {depth}"
        );
    }
}
