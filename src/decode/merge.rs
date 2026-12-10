//! YAML merge-key (`<<`) resolution for the fast decode path.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use super::key_signature::{KeySignature, KeySignatures};
use super::{HandledTags, Shared, Value};
use crate::merge_plan::{merge_mapping, MergeSource, MergeTree};
use crate::scalar_key::KeyEquality;

/// The resolved tag of a YAML merge key. A *plain* `<<` scalar resolves to this
/// (`ScalarKind::Merge`); a quoted `"<<"` is an ordinary string and never does.
///
/// The fast-path `Value` tree carries no scalar style, so a bare `String("<<")`
/// cannot say whether it came from a plain `<<` (a merge directive) or a quoted
/// `"<<"` (a literal key). The decoder therefore marks a *real* merge key by
/// wrapping it as a [`Value::Tagged`] under this tag, which is exactly the type a
/// plain `<<` resolves to. Merge detection then keys off the tag, not the text,
/// so a quoted `"<<"` is never mistaken for a merge directive.
pub(super) const MERGE_TAG: &str = "tag:yaml.org,2002:merge";

/// The `Value` a real (plain) `<<` merge key decodes to: the tagged marker, not a
/// bare `String("<<")` (which a quoted `"<<"` also produces).
pub(crate) fn merge_key_marker() -> Value<'static> {
    Value::Tagged(MERGE_TAG.to_owned(), Box::new(literal_merge_key()))
}

/// The literal string a `<<` key falls back to when it is not consumed as a merge
/// directive (its value cannot be merged, or the marker turned up outside key
/// position), so the key survives as ordinary data rather than vanishing.
fn literal_merge_key() -> Value<'static> {
    Value::String(Cow::Borrowed("<<"))
}

/// A `Value` tree as a merge reads it (see [`crate::merge_plan`]). The merge
/// moves the nodes it keeps and frees the rest.
///
/// Keys compare as the duplicate-key check compares them, through
/// [`KeySignatures`]: as Python's `dict` will, since the mapping becomes one.
/// `true`, `1` and `1.0` are one key there, so a merged `1.0` must not count
/// as new next to an explicit `1` (the `dict` would then overwrite the
/// explicit value). `1` and `"1"` stay two keys.
///
/// A custom tag nothing handles is transparent, so `!t a` and `a` are one key,
/// as they are once the mapping is a `dict`. A handled tag stays part of the
/// key, and what it tags compares by type and value, before its handler runs.
struct ValueTree<'i, 'h> {
    handled: HandledTags<'h>,
    signatures: KeySignatures<'i>,
}

impl<'i> MergeTree for ValueTree<'i, '_> {
    type Node = Value<'i>;
    type Entries = Vec<(Value<'i>, Value<'i>)>;
    type Place = ();

    fn is_merge_key(&self, key: &Value<'i>) -> bool {
        is_merge_key(key)
    }

    fn sign(&mut self, key: &Value<'i>) -> KeySignature {
        self.signatures
            .value(key, self.handled, KeyEquality::Python)
    }

    /// A mapping merges by its pairs, already merged themselves (the walk
    /// merges a value before the mapping holding it). An alias merges as the
    /// node it names, its pairs moved out or copied as the merge takes them.
    /// A custom tag nothing handles is transparent; a source under a
    /// `handled` tag stays under `<<` for the caller's handler.
    fn source(&mut self, mut value: Value<'i>) -> MergeSource<Value<'i>, Self::Entries, ()> {
        loop {
            value = match value {
                Value::Shared(shared) => Shared::into_value(shared),
                Value::Tagged(tag, inner) if self.handled.is_transparent(&tag) => *inner,
                Value::Mapping(pairs) => return MergeSource::Mapping(pairs),
                Value::Sequence(items) => return MergeSource::List { items, place: () },
                Value::Null => return MergeSource::Nothing,
                other => return MergeSource::Unmergeable(other),
            };
        }
    }

    fn literal_merge_key(&mut self, _merge_key: &Value<'i>) -> Value<'i> {
        literal_merge_key()
    }

    fn leftover_list(&mut self, items: Vec<Value<'i>>, _place: ()) -> Value<'i> {
        Value::Sequence(items)
    }

    /// Nothing is merged here: the leftovers are deferred (a custom tag the
    /// host resolves), so they are only gathered for the host to apply its
    /// own merge semantics over the list, every value instead of just one.
    fn join_leftovers(&mut self, kept: &mut Value<'i>, more: Value<'i>) {
        let mut items = match std::mem::replace(kept, Value::Null) {
            Value::Sequence(items) => items,
            other => vec![other],
        };
        match more {
            Value::Sequence(more) => items.extend(more),
            other => items.push(other),
        }
        *kept = Value::Sequence(items);
    }

    fn discard(&mut self, node: Value<'i>) {
        crate::stack::drop_value_tree(node);
    }
}

/// Resolve YAML merge keys (`<<`) in place, matching PyYAML/ruamel behavior:
/// the mapping(s) referenced by a `<<` key are merged in, with explicitly
/// written keys taking precedence and earlier merges winning over later ones.
///
/// A merge source under a custom tag merges as it would untagged, unless the
/// tag is one of the `handled` ones: that source stays under `<<` for the
/// caller's handler to turn into a value (see [`HandledTags`]).
pub(crate) fn apply_merge_keys(value: &mut Value<'_>, handled: HandledTags<'_>) {
    let mut pass = MergePass {
        handled,
        merged: HashMap::default(),
    };
    pass.apply(value);
}

/// Replace every internal merge marker in `value` with the literal string `<<`,
/// without applying any merge semantics. A marker is only a merge directive when
/// it is a *direct* key of a mapping; one that turns up elsewhere (nested inside a
/// complex mapping/sequence key) is ordinary data, and it must never reach the
/// FFI layer, where it would surface as a bogus `!!merge` tag.
fn strip_merge_markers(value: &mut Value<'_>) {
    // A complex key can nest as deep as the nesting cap, so each level grows
    // the stack on demand (see [`crate::stack`]).
    crate::stack::guard(|| match value {
        // A shared node without a marker has nothing to strip; one with a
        // marker is unshared first, as stripping changes it.
        Value::Shared(shared) if !shared.has_merge() => {}
        Value::Shared(_) => {
            value.unshare();
            strip_merge_markers(value);
        }
        Value::Tagged(tag, inner) => {
            if tag.as_str() == MERGE_TAG {
                *value = literal_merge_key();
            } else {
                strip_merge_markers(inner);
            }
        }
        Value::Sequence(items) => items.iter_mut().for_each(strip_merge_markers),
        Value::Mapping(pairs) => {
            for (key, val) in pairs.iter_mut() {
                strip_merge_markers(key);
                strip_merge_markers(val);
            }
        }
        _ => {}
    })
}

/// One merge pass over a document.
///
/// A shared node with a merge in it is merged once, and every place that
/// holds it takes that one result. Merging it again for each holder is what
/// an anchor chain (`&b {<<: *a, ...}`, `&c {<<: *b, ...}`, and on) punishes:
/// each link would re-merge every link below it, cubic in the length of the
/// chain, with every alias used once. The node budget charges each alias for
/// everything it expands to, which bounds what the merges produce; merged
/// once, the work they take is bounded by that as well.
struct MergePass<'i, 'h> {
    handled: HandledTags<'h>,
    /// The merged result of each shared node merged so far, by the address
    /// of that node. The entry holds the node, so no other node can take its
    /// address while the pass runs.
    merged: HashMap<*const Shared<'i>, MergedShared<'i>, ahash::RandomState>,
}

/// A shared node with a merge in it, and that node merged.
struct MergedShared<'i> {
    original: Arc<Shared<'i>>,
    merged: Arc<Shared<'i>>,
}

impl<'i> MergePass<'i, '_> {
    /// Merge the merge keys in `value`. Each level grows the native stack on
    /// demand, so walking a deeply nested tree (bounded by `MAX_DEPTH`) cannot
    /// overflow a small thread stack. See [`crate::stack`].
    fn apply(&mut self, value: &mut Value<'i>) {
        crate::stack::guard(|| self.apply_inner(value))
    }

    fn apply_inner(&mut self, value: &mut Value<'i>) {
        match value {
            Value::Mapping(pairs) => {
                for (key, val) in pairs.iter_mut() {
                    // A *direct* `<<` marker key is a merge directive, resolved
                    // below. A marker nested inside a complex (mapping/sequence)
                    // key is just the literal string `<<`, so strip it here so it
                    // never escapes. A scalar key holds no marker, so the common
                    // key skips the walk.
                    let complex = matches!(
                        key,
                        Value::Sequence(_)
                            | Value::Mapping(_)
                            | Value::Tagged(..)
                            | Value::Shared(_)
                    );
                    if complex && !is_merge_key(key) {
                        strip_merge_markers(key);
                    }
                    self.apply(val);
                }
                if !pairs.iter().any(|(k, _)| is_merge_key(k)) {
                    return;
                }

                // Rebuild the mapping in source order, so the fast path's key
                // order matches the annotated and round-trip paths, which build
                // the same shape through Python dict insertion. A value that is
                // not a mapping (or list of mappings) the parser can fold, such
                // as `<<: !include other.yaml` (a deferred marker resolved by the
                // host), stays under the literal `<<` key rather than being
                // dropped, so the host can run its own merge pass.
                let mut tree = ValueTree {
                    handled: self.handled,
                    signatures: KeySignatures::default(),
                };
                *pairs = merge_mapping(&mut tree, std::mem::take(pairs).into_iter());
            }
            Value::Sequence(items) => {
                for item in items {
                    self.apply(item);
                }
            }
            Value::Tagged(tag, inner) => {
                if tag.as_str() == MERGE_TAG {
                    // A merge marker that survived outside key position (e.g. an
                    // anchored plain `<<` aliased into a value) is just the
                    // literal string `<<`, so normalize it before it reaches the
                    // FFI layer.
                    *value = literal_merge_key();
                } else {
                    self.apply(inner);
                }
            }
            // A shared node (an anchor or an alias) without a marker in it has
            // nothing to merge, and stays shared.
            Value::Shared(shared) if !shared.has_merge() => {}
            Value::Shared(_) => {
                let Value::Shared(shared) = std::mem::replace(value, Value::Null) else {
                    unreachable!("checked to be shared above");
                };
                *value = self.merge_shared(shared);
            }
            _ => {}
        }
    }

    /// The shared node `shared`, which holds a marker, merged. The merge
    /// changes it, so it is merged as a node of its own: every other holder
    /// would otherwise see the change too. The merged node is shared in turn,
    /// and the next holder of `shared` takes it as it is.
    fn merge_shared(&mut self, shared: Arc<Shared<'i>>) -> Value<'i> {
        // Held nowhere else, so no one else asks for it: merge it in place
        // rather than copy it.
        if Arc::strong_count(&shared) == 1 {
            let mut value = Shared::into_value(shared);
            self.apply_inner(&mut value);
            return value;
        }

        let address = Arc::as_ptr(&shared);
        if let Some(done) = self.merged.get(&address) {
            let merged = Arc::clone(&done.merged);
            Shared::release(shared);
            return Value::Shared(merged);
        }

        let mut value = Shared::into_value(Arc::clone(&shared));
        self.apply_inner(&mut value);

        // Merged, the node holds no marker any more.
        let merged = Arc::new(Shared::new(value, false));
        self.merged.insert(
            address,
            MergedShared {
                original: shared,
                merged: Arc::clone(&merged),
            },
        );
        Value::Shared(merged)
    }
}

impl Drop for MergePass<'_, '_> {
    /// A shared node can be as deep as the nesting cap, and the pass can hold
    /// the last reference to one, so each leaves through the stack-safe drop.
    fn drop(&mut self) {
        for (_, done) in self.merged.drain() {
            Shared::release(done.original);
            Shared::release(done.merged);
        }
    }
}

pub(super) fn is_merge_key(key: &Value<'_>) -> bool {
    matches!(key.resolved(), Value::Tagged(tag, _) if tag == MERGE_TAG)
}

#[cfg(test)]
mod tests {
    use super::apply_merge_keys;
    use crate::decode::{HandledTags, Value};
    use std::borrow::Cow;
    use std::collections::HashSet;

    fn s(text: &'static str) -> Value<'static> {
        Value::String(Cow::Borrowed(text))
    }

    fn merge_key() -> Value<'static> {
        super::merge_key_marker()
    }

    /// Look up a key in a mapping value, for assertions.
    fn get<'a>(value: &'a Value<'static>, key: &str) -> Option<&'a Value<'static>> {
        match value {
            Value::Mapping(pairs) => pairs
                .iter()
                .find(|(k, _)| matches!(k, Value::String(t) if t.as_ref() == key))
                .map(|(_, v)| v),
            _ => None,
        }
    }

    #[test]
    fn merges_a_single_mapping_without_overriding_explicit_keys() {
        let base = Value::Mapping(vec![(s("a"), Value::Int(1)), (s("b"), Value::Int(2))]);
        let mut doc = Value::Mapping(vec![
            (merge_key(), base),
            (s("b"), Value::Int(20)),
            (s("c"), Value::Int(3)),
        ]);
        apply_merge_keys(&mut doc, HandledTags::None);
        // Explicit `b` wins; `a` is pulled in from the merge; `c` stays.
        assert_eq!(get(&doc, "a"), Some(&Value::Int(1)));
        assert_eq!(get(&doc, "b"), Some(&Value::Int(20)));
        assert_eq!(get(&doc, "c"), Some(&Value::Int(3)));
        // The `<<` key itself is consumed.
        assert_eq!(get(&doc, "<<"), None);
    }

    #[test]
    fn repeated_unmergeable_merge_keys_collect_into_a_sequence() {
        // Two `<<` whose values cannot be folded (a deferred tag, a scalar)
        // collapse to one `<<` slot; keep both as a sequence in document order
        // rather than dropping all but the first.
        let mut doc = Value::Mapping(vec![(merge_key(), s("a")), (merge_key(), s("b"))]);
        apply_merge_keys(&mut doc, HandledTags::None);
        assert_eq!(
            get(&doc, "<<"),
            Some(&Value::Sequence(vec![s("a"), s("b")]))
        );
    }

    #[test]
    fn explicit_quoted_merge_key_wins_over_a_preserved_merge() {
        // A quoted `"<<"` is a literal string key, not a merge marker. It must
        // never be rewritten into a preserved-merge sequence: the explicit data
        // wins and the (unmergeable) merge is dropped, whichever order they
        // appear in, so the literal value is never corrupted.
        let tagged = || Value::Tagged("!t".to_owned(), Box::new(s("x")));
        // Explicit first, then a deferred merge.
        let mut doc = Value::Mapping(vec![(s("<<"), Value::Int(1)), (merge_key(), tagged())]);
        apply_merge_keys(&mut doc, HandledTags::None);
        assert_eq!(get(&doc, "<<"), Some(&Value::Int(1)));
        // Deferred merge first, then the explicit key overwrites it.
        let mut doc = Value::Mapping(vec![(merge_key(), tagged()), (s("<<"), Value::Int(1))]);
        apply_merge_keys(&mut doc, HandledTags::None);
        assert_eq!(get(&doc, "<<"), Some(&Value::Int(1)));
    }

    #[test]
    fn repeated_merge_flattens_a_preserved_sequence_one_level() {
        // A `<<` sequence's leftovers meeting a later `<<` flatten into the same
        // sequence, matching the shape the `<<: [a, b]` form already produces.
        let mut doc = Value::Mapping(vec![
            (merge_key(), Value::Sequence(vec![s("a"), s("b")])),
            (merge_key(), s("c")),
        ]);
        apply_merge_keys(&mut doc, HandledTags::None);
        assert_eq!(
            get(&doc, "<<"),
            Some(&Value::Sequence(vec![s("a"), s("b"), s("c")]))
        );
    }

    #[test]
    fn merges_a_sequence_of_mappings_earlier_winning() {
        // `<<: [first, second]`: earlier mappings win over later ones.
        let first = Value::Mapping(vec![(s("a"), Value::Int(1))]);
        let second = Value::Mapping(vec![(s("a"), Value::Int(99)), (s("b"), Value::Int(2))]);
        let mut doc = Value::Mapping(vec![(merge_key(), Value::Sequence(vec![first, second]))]);
        apply_merge_keys(&mut doc, HandledTags::None);
        assert_eq!(get(&doc, "a"), Some(&Value::Int(1)));
        assert_eq!(get(&doc, "b"), Some(&Value::Int(2)));
    }

    #[test]
    fn preserves_non_mapping_merge_value() {
        // A `<<` whose value is under a handled tag (or any non-mapping) is
        // preserved under `<<`, not dropped, so a host can resolve it later.
        let tagged = Value::Tagged("!t".to_owned(), Box::new(s("foo")));
        let mut doc = Value::Mapping(vec![(s("existing"), s("value")), (merge_key(), tagged)]);
        apply_merge_keys(&mut doc, HandledTags::All);
        assert_eq!(get(&doc, "existing"), Some(&s("value")));
        match get(&doc, "<<") {
            Some(Value::Tagged(tag, _)) => assert_eq!(tag, "!t"),
            other => panic!("expected the << key preserved with its tag, got {other:?}"),
        }
    }

    #[test]
    fn merges_through_a_transparent_tag_only() {
        // A tag is transparent to structure: `<<: !t {a: 1}` merges like
        // `<<: {a: 1}`. A tag the caller handles keeps the source under `<<`
        // for its handler.
        let source = || {
            let base = Value::Mapping(vec![(s("a"), Value::Int(1))]);
            Value::Tagged("!t".to_owned(), Box::new(base))
        };
        let handled_tags = HashSet::from(["!t".to_owned()]);

        let nothing_handled = HashSet::new();
        for handled in [HandledTags::None, HandledTags::Some(&nothing_handled)] {
            let mut doc = Value::Mapping(vec![(merge_key(), source())]);
            apply_merge_keys(&mut doc, handled);
            assert_eq!(get(&doc, "a"), Some(&Value::Int(1)), "{handled:?}");
            assert_eq!(get(&doc, "<<"), None, "{handled:?}");
        }

        for handled in [HandledTags::All, HandledTags::Some(&handled_tags)] {
            let mut doc = Value::Mapping(vec![(merge_key(), source())]);
            apply_merge_keys(&mut doc, handled);
            assert_eq!(get(&doc, "a"), None, "{handled:?}");
            assert!(
                matches!(get(&doc, "<<"), Some(Value::Tagged(..))),
                "{handled:?}"
            );
        }
    }

    #[test]
    fn an_explicit_key_under_a_transparent_tag_wins_over_a_merged_one() {
        // `!t a: 2` is the key `a` once the tag is dropped, so it wins over the
        // `a` a later merge brings in, as an untagged `a` does.
        let tagged_key = Value::Tagged("!t".to_owned(), Box::new(s("a")));
        let base = Value::Mapping(vec![(s("a"), Value::Int(1)), (s("b"), Value::Int(2))]);
        let mut doc = Value::Mapping(vec![(tagged_key, Value::Int(2)), (merge_key(), base)]);
        apply_merge_keys(&mut doc, HandledTags::None);

        let Value::Mapping(pairs) = &doc else {
            panic!("expected a mapping, got {doc:?}");
        };
        assert_eq!(pairs.len(), 2, "{pairs:?}");
        assert_eq!(pairs[0].1, Value::Int(2));
        assert_eq!(get(&doc, "b"), Some(&Value::Int(2)));
    }

    #[test]
    fn a_shared_node_with_a_merge_is_merged_once_for_every_holder() {
        // `b` is held by its own key and by both aliases. Merged once, all
        // three hold the one merged node, rather than a merge each.
        let source = "a: &a {x: 1}\nb: &b {<<: *a, y: 2}\nc: [*b, *b]\n";
        let documents =
            crate::decode::decode_with(source, crate::resolver::Schema::Yaml12, false, false)
                .expect("a valid document");

        let doc = &documents[0];
        let Some(Value::Shared(merged)) = get(doc, "b") else {
            panic!("expected `b` shared, got {doc:?}");
        };
        assert!(!merged.has_merge());
        assert_eq!(
            merged.value(),
            &Value::Mapping(vec![(s("x"), Value::Int(1)), (s("y"), Value::Int(2))])
        );

        let Some(Value::Sequence(aliases)) = get(doc, "c") else {
            panic!("expected `c` a sequence, got {doc:?}");
        };
        for alias in aliases {
            let Value::Shared(shared) = alias else {
                panic!("expected an alias shared, got {alias:?}");
            };
            assert!(std::sync::Arc::ptr_eq(shared, merged));
        }
    }

    #[test]
    fn empty_merge_value_is_dropped() {
        // An empty `<<:` (null) contributes nothing and leaves no `<<` key.
        let mut doc = Value::Mapping(vec![(s("a"), Value::Int(1)), (merge_key(), Value::Null)]);
        apply_merge_keys(&mut doc, HandledTags::None);
        assert_eq!(get(&doc, "a"), Some(&Value::Int(1)));
        assert_eq!(get(&doc, "<<"), None);
    }

    #[test]
    fn recurses_into_sequence_items() {
        // A merge nested inside a sequence element must still be resolved.
        let base = Value::Mapping(vec![(s("a"), Value::Int(1))]);
        let nested = Value::Mapping(vec![(merge_key(), base)]);
        let mut doc = Value::Sequence(vec![nested]);
        apply_merge_keys(&mut doc, HandledTags::None);
        match &doc {
            Value::Sequence(items) => {
                assert_eq!(get(&items[0], "a"), Some(&Value::Int(1)));
                assert_eq!(get(&items[0], "<<"), None);
            }
            other => panic!("expected sequence, got {other:?}"),
        }
    }

    #[test]
    fn recurses_into_tagged_values() {
        // A merge nested inside a tagged value must still be resolved.
        let base = Value::Mapping(vec![(s("a"), Value::Int(1))]);
        let inner = Value::Mapping(vec![(merge_key(), base)]);
        let mut doc = Value::Tagged("!custom".to_owned(), Box::new(inner));
        apply_merge_keys(&mut doc, HandledTags::None);
        match &doc {
            Value::Tagged(_, inner) => {
                assert_eq!(get(inner, "a"), Some(&Value::Int(1)));
                assert_eq!(get(inner, "<<"), None);
            }
            other => panic!("expected tagged value, got {other:?}"),
        }
    }
}
