//! A focused JSON Schema validator that runs against the round-trip AST.
//!
//! Validating the [`YamlNode`] tree (rather than the plain `Value` tree) lets
//! every error carry the source location of the offending node, so schema
//! failures report a precise line and column.
//!
//! A practical subset of JSON Schema (draft 7-ish) is supported: `type` (with a
//! whole-number float accepted as `integer`), `enum`, `const`, `properties`,
//! `patternProperties`, `required`, `additionalProperties` (boolean or schema),
//! `propertyNames`, `minProperties`/`maxProperties`, `dependencies` (property and
//! schema forms), `items` (single schema, or the draft-07 tuple form with
//! `additionalItems`), `contains`, `minItems`/`maxItems`, `uniqueItems`,
//! `minimum`/`maximum`, `exclusiveMinimum`/`exclusiveMaximum`, `multipleOf`,
//! `minLength`/`maxLength`, `pattern`, the `allOf`/`anyOf`/`oneOf`/`not`
//! combinators, and `$ref` to local `#/...` pointers (including `#/$defs/...`).
//! Remaining keywords (`format`, `if`/`then`/`else`, ...) are ignored. A
//! supported keyword with a value of the wrong shape is refused before any
//! document is read (see [`CheckedSchema`]); an unresolvable `$ref` and an
//! invalid `pattern` regex are errors for the document that reaches them.
//! Nothing is silently permissive.

mod check;
mod directive;
mod number;

pub use check::{CheckedSchema, MalformedSchema};
pub use directive::find_schema_ref;

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::decode::key_signature::{KeySignature, SeenKeys};
use crate::decode::{DecodeError, HandledTags, Value};
use crate::display::shown;
use crate::fallible::{self, OutOfMemory};
use crate::key_text::Reading;
use crate::limits::{MAX_REF_DEPTH, MAX_REF_FOLLOWS};
use crate::merge_plan::{Merge, MergeSource, MergeTree, SignedEntries, SourceOf};
use crate::resolver::ResolvedValue;
use crate::roundtrip::anchors::{build_anchor_map, AnchorMap};
use crate::roundtrip::composer::KeySigner;
use crate::roundtrip::{YamlNode, YamlNodeKind};
use crate::scanner::{ScalarStyle, Span};

/// Validation context threaded through the recursive walk: the root schema (for
/// resolving `#/...` `$ref` pointers, which are document-relative), the
/// document's anchors, what is known of its mappings and the scalar schema to
/// read it with, the current `$ref` chain depth, and a shared total-follow budget.
/// Cheap to copy (references plus two scalars); the budget is a shared cell so
/// every branch of the walk draws from one pool.
#[derive(Clone, Copy)]
struct Ctx<'a, 'v, 'd> {
    root: &'a Value<'v>,
    anchors: &'a AnchorMap<'d>,
    mappings: &'a RefCell<Mappings<'d>>,
    yaml_11: bool,
    ref_depth: usize,
    ref_budget: &'a Cell<usize>,
    /// Set once there was no memory left to read a part of the document. What
    /// the walk finds from there on counts for nothing.
    out_of_memory: &'a Cell<bool>,
}

impl<'a, 'v, 'd> Ctx<'a, 'v, 'd> {
    /// Context for validating a child node: the `$ref` chain depth resets because
    /// descending the document is finite progress, not a reference cycle. The
    /// shared follow budget carries over (it bounds total work, not depth).
    fn child(self) -> Self {
        Self {
            ref_depth: 0,
            ..self
        }
    }

    /// What was read, or `None` for lack of memory. The walk has no error of
    /// its own to stop at, so [`validate`] reports it at the end.
    fn read<T>(self, result: Result<T, OutOfMemory>) -> Option<T> {
        if result.is_err() {
            self.out_of_memory.set(true);
        }
        result.ok()
    }
}

/// What one validation knows of the document's mappings, so each is worked out
/// once however many schema branches visit it (see [`Data::entries`]). A
/// mapping is known by the address of its node, which stays put while the
/// document is borrowed.
struct Mappings<'d> {
    /// Signs the keys, to tell which ones the loaded data folds into one.
    keys: KeySigner<'d>,
    /// The mappings whose entries are what they write: no repeated key folds,
    /// and nothing merges.
    as_written: HashSet<*const YamlNode, ahash::RandomState>,
    /// The entries of the others.
    folded: HashMap<*const YamlNode, Entries<'d>>,
}

/// Whether keys that sign alike are one key in the loaded data. Data must not
/// go unchecked, so where it may keep them apart, each is checked.
#[derive(Clone, Copy, PartialEq)]
enum Folding {
    Always,
    /// Not when the mapping writes both. What a handled tag makes of each is
    /// up to the caller: two `!t a` keys stay two `YAMLRocksTag` keys under
    /// passthrough.
    NotWhenWritten,
    /// A `dict` holds as many NaNs as it is given, written or merged in.
    Never,
}

impl<'d> Mappings<'d> {
    fn new(root: &'d YamlNode, reading: Reading, handled: HandledTags<'d>) -> Self {
        let mut keys = KeySigner::new(reading.schema, reading.resolve_timestamps, handled);
        keys.start_document(root);
        Self {
            keys,
            as_written: HashSet::default(),
            folded: HashMap::new(),
        }
    }

    /// The signature of a mapping key: two keys are one key to `loads()`
    /// exactly when these are equal (`1` and `1.0` are, `1` and `"1"` not).
    fn sign(&mut self, key: &Data<'d>) -> Result<KeySignature, OutOfMemory> {
        match key {
            // However often a long key is aliased, it is signed once.
            Data::Node {
                node,
                aliased: true,
                ..
            } => self.keys.target_signature(node),
            Data::Node { node, .. } => self.keys.signature(node),
            Data::Text { text, .. } => self.keys.text_signature(text),
            Data::Kept { .. } => unreachable!("the leftovers of a merge are a value, not a key"),
        }
    }

    /// Whether the data folds `key` and another key that signs like it into
    /// one.
    fn folding(&mut self, key: &Data<'d>) -> Folding {
        let Data::Node { node, .. } = key else {
            return Folding::Always;
        };

        let traits = self.keys.key_traits(node);
        if traits.nan {
            Folding::Never
        } else if traits.handled_tag {
            Folding::NotWhenWritten
        } else {
            Folding::Always
        }
    }

    /// Whether a key of `entries` repeats an earlier one the loaded data folds
    /// it into.
    fn repeats_a_key(&mut self, entries: &[(Data<'d>, Data<'d>)]) -> Result<bool, OutOfMemory> {
        if entries.len() < 2 {
            return Ok(false);
        }

        let mut seen = SeenKeys::default();
        seen.try_reserve(entries.len())?;
        for (key, _) in entries {
            if !seen.insert(self.sign(key)?) && self.folding(key) == Folding::Always {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// A single schema validation failure.
pub struct SchemaError {
    pub message: String,
    pub span: Span,
    pub path: String,
    /// The schema is at fault, not the value: a `$ref` that leads nowhere or
    /// a `pattern` that does not compile. Such a branch says nothing about
    /// the value, so `not` and its kind may not read it as a mismatch.
    pub schema_fault: bool,
}

/// The alias copies one load may read while validating, over all the
/// documents it checks.
///
/// Validating reads an alias as the value it refers to, so a small document
/// can take long to check. Each document on its own budget would let a stream
/// of such documents multiply that time by their number.
///
/// The `$ref`s a schema follows are not in here. Those are bounded for each
/// document: how many a check follows is up to the schema, which is the
/// caller's own, and a stream of many small documents may well need more of
/// them than one document does.
pub struct Budget {
    /// The nodes the aliases may still repeat, as written out.
    nodes_left: usize,
}

impl Budget {
    /// The budget of one load: the fast path's `MAX_NODES`.
    pub fn new() -> Self {
        Self {
            nodes_left: crate::limits::MAX_NODES,
        }
    }
}

impl Default for Budget {
    fn default() -> Self {
        Self::new()
    }
}

/// Validate `node` against `schema`, returning all collected errors.
///
/// `reading` is how the load reads the scalars of the document, so a YAML 1.1
/// document is type-checked the way it actually parses (`yes` as a boolean,
/// `0777` as an octal int). `handled` are the custom tags the caller handles:
/// no handler runs here, but under one `!t a` and `a` are two keys.
///
/// The validator sees the data `loads()` returns: an alias reads as the value
/// it refers to, a `<<` merge key as the entries it brings in, and a repeated
/// key as one entry with its last value. Two things are read as written
/// instead, since JSON has no word for them: a property is named by the text
/// of its key (`on`, also where that is a boolean), and a timestamp is a
/// string, also where the load makes it a date. Aliases and merges are
/// read off the document as written, never copied, so validating an alias
/// costs time but no memory. The time is bounded up front: a document whose
/// aliases repeat more than the fast path's `MAX_NODES` nodes is refused with
/// the alias bomb error `loads()` raises, at the alias that crosses it. That
/// is the bound `loads()` holds a document to, and a node is counted no more
/// often than `loads()` counts it, so whatever `loads()` takes validates in
/// full.
///
/// `budget` is what the aliases take from. A caller that validates every
/// document of a stream passes the same one for each, so the stream as a whole
/// is held to the bound of one document.
pub fn validate(
    node: &YamlNode,
    schema: &CheckedSchema<'_>,
    reading: Reading,
    handled: HandledTags<'_>,
    budget: &mut Budget,
) -> Result<Vec<SchemaError>, DecodeError> {
    let roots = std::slice::from_ref(node);
    let anchors = build_anchor_map(roots);
    check_alias_copies(node, &anchors, &mut budget.nodes_left)?;

    let schema = schema.value();
    let mut errors = Vec::new();
    let ref_budget = Cell::new(MAX_REF_FOLLOWS);
    let out_of_memory = Cell::new(false);
    let mappings = RefCell::new(Mappings::new(node, reading, handled));
    let ctx = Ctx {
        root: schema,
        anchors: &anchors,
        mappings: &mappings,
        yaml_11: reading.schema.is_yaml_11(),
        ref_depth: 0,
        ref_budget: &ref_budget,
        out_of_memory: &out_of_memory,
    };
    validate_node(&Data::read(node, &anchors), schema, "$", ctx, &mut errors);
    if out_of_memory.get() {
        return Err(OutOfMemory.into());
    }
    Ok(errors)
}

/// Take what every alias in `node` repeats, as written out, from
/// `nodes_left`, in document order: the alias bomb error at the alias that
/// takes more than is left.
fn check_alias_copies(
    node: &YamlNode,
    anchors: &AnchorMap<'_>,
    nodes_left: &mut usize,
) -> Result<(), DecodeError> {
    // Nests as deep as the input does.
    crate::stack::guard(|| match &node.kind {
        YamlNodeKind::Alias(_) => match nodes_left.checked_sub(anchors.expanded_size(node)) {
            Some(left) => {
                *nodes_left = left;
                Ok(())
            }
            None => Err(crate::decode::too_many_nodes(node.span)),
        },
        YamlNodeKind::Sequence(items) => items
            .iter()
            .try_for_each(|item| check_alias_copies(item, anchors, nodes_left)),
        YamlNodeKind::Mapping(pairs) => pairs.iter().try_for_each(|(key, value)| {
            check_alias_copies(key, anchors, nodes_left)?;
            check_alias_copies(value, anchors, nodes_left)
        }),
        YamlNodeKind::Scalar(..) | YamlNodeKind::Null => Ok(()),
    })
}

/// The entries of a mapping, as `loads()` returns them.
type Entries<'d> = Rc<Vec<(Data<'d>, Data<'d>)>>;

/// A value the validator reads, as `loads()` would return it.
#[derive(Clone)]
enum Data<'d> {
    /// A node of the document, read at `span`: an alias is read as the
    /// definition it refers to, at the alias, and is `aliased`.
    Node {
        node: &'d YamlNode,
        span: Span,
        aliased: bool,
    },
    /// What the `<<` merges of a mapping keep under the literal `<<` key: the
    /// values that did not merge, in a list at the first one's `span`.
    Kept {
        span: Span,
        items: Rc<Leftovers<'d>>,
    },
    /// A string no node holds: a property name read as one, or the literal
    /// `<<` key a merge keeps its leftovers under.
    Text { text: Rc<str>, span: Span },
}

/// The items of a [`Data::Kept`]. A merge list nested in a merge list keeps
/// its leftovers in a list of their own, as deep as the input nests, so they
/// are freed without recursing.
#[derive(Clone)]
struct Leftovers<'d>(Vec<Data<'d>>);

impl Drop for Leftovers<'_> {
    fn drop(&mut self) {
        let mut pending = std::mem::take(&mut self.0);
        while let Some(item) = pending.pop() {
            // Only the last holder of a nested list frees it, so only that
            // one takes its items over.
            if let Data::Kept { items, .. } = item {
                if let Ok(mut nested) = Rc::try_unwrap(items) {
                    pending.append(&mut nested.0);
                }
            }
        }
    }
}

impl<'d> Data<'d> {
    /// `node` as the validator reads it: an alias as its definition.
    fn read(node: &'d YamlNode, anchors: &AnchorMap<'d>) -> Self {
        let (target, aliased) = match &node.kind {
            YamlNodeKind::Alias(_) => (anchors.definition(node).unwrap_or(node), true),
            _ => (node, false),
        };
        Data::Node {
            node: target,
            span: node.span,
            aliased,
        }
    }

    /// Where the value is, for an error about it.
    fn span(&self) -> Span {
        match self {
            Data::Node { span, .. } | Data::Kept { span, .. } | Data::Text { span, .. } => *span,
        }
    }

    /// The scalar text of the value, when it is a scalar.
    fn scalar_text(&self) -> Option<&str> {
        match self {
            Data::Node { node, .. } => match &node.kind {
                YamlNodeKind::Scalar(text, _) => Some(text),
                _ => None,
            },
            Data::Text { text, .. } => Some(text),
            Data::Kept { .. } => None,
        }
    }

    /// Whether the value is a merge key (`<<`), by the one rule the AST-based
    /// conversions share.
    fn is_merge_key(&self) -> bool {
        matches!(self, Data::Node { node, .. } if crate::roundtrip::value::is_written_merge_key(node))
    }

    /// The items of a sequence.
    fn items(&self, ctx: Ctx<'_, '_, 'd>) -> Option<Vec<Data<'d>>> {
        match self {
            Data::Node { node, .. } => match &node.kind {
                YamlNodeKind::Sequence(items) => {
                    let items = items.iter().map(|item| Ok(Data::read(item, ctx.anchors)));
                    ctx.read(fallible::collect(items))
                }
                _ => None,
            },
            Data::Kept { items, .. } => Some(items.0.clone()),
            Data::Text { .. } => None,
        }
    }

    /// The entries of a mapping as written, with no merge applied: what a
    /// mapping inside a key holds, where `<<` is a key like any other.
    fn written_entries(&self, ctx: Ctx<'_, '_, 'd>) -> Option<Entries<'d>> {
        let Data::Node { node, .. } = self else {
            return None;
        };
        let YamlNodeKind::Mapping(pairs) = &node.kind else {
            return None;
        };
        ctx.read(read_pairs(pairs, ctx.anchors)).map(Rc::new)
    }

    /// The entries of a mapping as `loads()` returns them, each key once: a
    /// repeated key keeps its first spelling and its last value, as in a
    /// `dict`, unless the data may keep the two apart ([`Folding`]).
    ///
    /// Its `<<` merge keys are applied by the one merge `loads()` applies too
    /// ([`crate::merge_plan`]): explicitly written keys win, and an earlier
    /// merge wins over a later one (only missing keys are pulled in). What does
    /// not merge stays under one literal `<<` key, as `loads()` keeps it.
    ///
    /// A mapping the validator reads, or one an alias brings in, is merged
    /// once per validation and `keep`s its entries, however many schema
    /// branches visit it or merges bring it in. So merging takes time linear
    /// in what the merges copy, which is no more than what aliases repeat
    /// ([`validate`] bounds that up front) plus the written document. A merge
    /// source written in place is read only by the merge that holds it, so
    /// its entries are not kept: a chain of them nested in one another holds
    /// one level in memory at a time, not every level at once.
    fn entries(&self, ctx: Ctx<'_, '_, 'd>, keep: bool) -> Option<Entries<'d>> {
        let Data::Node { node, .. } = self else {
            return None;
        };
        let YamlNodeKind::Mapping(pairs) = &node.kind else {
            return None;
        };
        let address: *const YamlNode = *node;
        if let Some(folded) = ctx.mappings.borrow().folded.get(&address) {
            return Some(Rc::clone(folded));
        }

        let written = ctx.read(read_pairs(pairs, ctx.anchors))?;
        if !written.iter().any(|(key, _)| key.is_merge_key()) {
            let mut mappings = ctx.mappings.borrow_mut();
            if mappings.as_written.contains(&address) {
                return Some(Rc::new(written));
            }
            if !ctx.read(mappings.repeats_a_key(&written))? {
                ctx.read(fallible::insert_item(&mut mappings.as_written, address))?;
                return Some(Rc::new(written));
            }
        }

        // A merged mapping merges its own merges first, as deep as merges
        // nest, which the input controls. See [`crate::stack`]. A `Data` is a
        // handle, so the copies the merge reads cost no more than a read.
        let folded = crate::stack::guard(|| {
            let mut tree = DataTree {
                ctx,
                entries: SignedEntries::with_capacity(written.len()),
                written: SeenKeys::default(),
            };

            let mut merge = Merge::new(&mut tree);
            for (key, value) in written {
                if !key.is_merge_key() {
                    merge.write(key, value)?;
                    continue;
                }

                let literal = || {
                    Ok(Data::Text {
                        text: Rc::from("<<"),
                        span: key.span(),
                    })
                };
                merge.merge(value, literal)?;
            }

            let (entries, complete) = tree.entries.into_entries();
            complete.map(|()| entries)
        });

        let folded = Rc::new(ctx.read(folded)?);
        if keep {
            let mut mappings = ctx.mappings.borrow_mut();
            let kept = fallible::insert(&mut mappings.folded, address, Rc::clone(&folded));
            ctx.read(kept)?;
        }
        Some(folded)
    }
}

/// The entries `pairs` of a mapping, as the validator reads each.
fn read_pairs<'d>(
    pairs: &'d [(YamlNode, YamlNode)],
    anchors: &AnchorMap<'d>,
) -> Result<Vec<(Data<'d>, Data<'d>)>, OutOfMemory> {
    let pairs = pairs.iter();
    fallible::collect(
        pairs.map(|(key, value)| Ok((Data::read(key, anchors), Data::read(value, anchors)))),
    )
}

/// The entries of a mapping merge source, read off the list its mapping
/// shares (an aliased mapping keeps one for the whole validation), one handle
/// at a time instead of copying the list.
struct SharedEntries<'d> {
    entries: Entries<'d>,
    next: usize,
}

impl<'d> Iterator for SharedEntries<'d> {
    type Item = (Data<'d>, Data<'d>);

    fn next(&mut self) -> Option<Self::Item> {
        let entry = self.entries.get(self.next)?.clone();
        self.next += 1;
        Some(entry)
    }
}

/// The document as a merge reads it (see [`crate::merge_plan`]): a node is a
/// [`Data`] handle, so the merge copies nothing out of the document.
struct DataTree<'a, 'v, 'd> {
    ctx: Ctx<'a, 'v, 'd>,
    /// The entries of the merged mapping so far.
    entries: SignedEntries<KeySignature, Data<'d>>,
    /// The keys the mapping writes itself so far.
    written: SeenKeys,
}

impl<'d> DataTree<'_, '_, 'd> {
    fn sign(&mut self, key: &Data<'d>) -> Result<KeySignature, OutOfMemory> {
        self.ctx.mappings.borrow_mut().sign(key)
    }
}

impl<'d> MergeTree for DataTree<'_, '_, 'd> {
    type Node = Data<'d>;
    type Entries = SharedEntries<'d>;
    type Items = Vec<Data<'d>>;
    type Place = Span;
    type Error = OutOfMemory;

    /// A mapping merges by its entries, its own merges applied. An alias is
    /// read as its definition. A null contributes nothing, written
    /// (`<<: null`, `<<: ~`) or empty, as `loads()` drops it. A tag can make
    /// either a value (`<<: !!str` is the empty string), and a quoted
    /// `"null"` is a string: those cannot be merged, and are kept as they
    /// are (with their span and tag) under `<<`.
    fn source(&mut self, value: Data<'d>) -> Result<SourceOf<Self>, OutOfMemory> {
        let aliased = matches!(value, Data::Node { aliased: true, .. });
        if let Some(entries) = value.entries(self.ctx, aliased) {
            self.entries.start_source(entries.len());
            return Ok(MergeSource::Mapping(SharedEntries { entries, next: 0 }));
        }

        let Data::Node { node, span, .. } = value else {
            return Ok(MergeSource::Unmergeable(value));
        };
        let source = match &node.kind {
            YamlNodeKind::Sequence(items) => {
                // The items of a list an alias brings in come in as often as
                // the list does, so each keeps its merged entries as an
                // aliased mapping would.
                let items = items
                    .iter()
                    .map(|item| {
                        let mut item = Data::read(item, self.ctx.anchors);
                        if let Data::Node {
                            aliased: item_aliased,
                            ..
                        } = &mut item
                        {
                            *item_aliased |= aliased;
                        }
                        item
                    })
                    .collect();
                MergeSource::List { items, place: span }
            }
            // A mapping merged above. An alias to no anchor reads as null.
            YamlNodeKind::Mapping(_) | YamlNodeKind::Alias(_) => MergeSource::Nothing,
            YamlNodeKind::Null | YamlNodeKind::Scalar(..) => {
                match resolve(&value, self.ctx.yaml_11) {
                    Value::Null => MergeSource::Nothing,
                    _ => MergeSource::Unmergeable(value),
                }
            }
        };
        Ok(source)
    }

    fn next_entry(
        &mut self,
        entries: &mut SharedEntries<'d>,
    ) -> Result<Option<(Data<'d>, Data<'d>)>, OutOfMemory> {
        Ok(entries.next())
    }

    fn put(&mut self, key: Data<'d>, value: Data<'d>) -> Result<(), OutOfMemory> {
        let signature = self.sign(&key)?;
        let repeats_written = !fallible::insert_item(&mut self.written, signature)?;
        if self.entries.holds(&signature) {
            let folds = match self.ctx.mappings.borrow_mut().folding(&key) {
                Folding::Always => true,
                Folding::NotWhenWritten => !repeats_written,
                Folding::Never => false,
            };
            if !folds {
                self.entries.push(key, value);
                return Ok(());
            }
        }

        // A `Data` is a handle, so what is left out needs no care.
        drop(self.entries.put(signature, key, value));
        Ok(())
    }

    fn add(&mut self, key: Data<'d>, value: Data<'d>) -> Result<(), OutOfMemory> {
        let signature = self.sign(&key)?;
        if self.entries.holds(&signature) {
            let folding = self.ctx.mappings.borrow_mut().folding(&key);
            if folding == Folding::Never {
                self.entries.push(key, value);
                return Ok(());
            }
        }

        drop(self.entries.add(signature, key, value));
        Ok(())
    }

    fn add_if_absent(&mut self, key: Data<'d>, value: Data<'d>) -> Result<bool, OutOfMemory> {
        let signature = self.sign(&key)?;
        Ok(self.entries.add_if_absent(signature, key, value).is_none())
    }

    fn is_same_key(&mut self, one: &Data<'d>, other: &Data<'d>) -> Result<bool, OutOfMemory> {
        Ok(self.sign(one)? == self.sign(other)?)
    }

    fn leftover_list(
        &mut self,
        items: Vec<Data<'d>>,
        place: Span,
    ) -> Result<Data<'d>, OutOfMemory> {
        Ok(Data::Kept {
            span: place,
            items: Rc::new(Leftovers(items)),
        })
    }

    fn join_leftovers(&mut self, literal: &Data<'d>, more: Data<'d>) -> Result<(), OutOfMemory> {
        let signature = self.sign(literal)?;
        let kept = self
            .entries
            .value_mut(&signature)
            .expect("the literal `<<` key holds the leftovers");
        if !matches!(kept, Data::Kept { .. }) {
            let first = kept.clone();
            *kept = Data::Kept {
                span: first.span(),
                items: Rc::new(Leftovers(vec![first])),
            };
        }
        if let Data::Kept { items, .. } = kept {
            let items = &mut Rc::make_mut(items).0;
            match more {
                Data::Kept { items: more, .. } => items.extend(more.0.iter().cloned()),
                other => items.push(other),
            }
        }
        Ok(())
    }
}

fn validate_node<'d>(
    node: &Data<'d>,
    schema: &Value,
    path: &str,
    ctx: Ctx<'_, '_, 'd>,
    errors: &mut Vec<SchemaError>,
) {
    // Grow the native stack on demand so validating a deeply nested document
    // cannot overflow a small thread stack; the recursion re-enters here per
    // level. See [`crate::stack`].
    crate::stack::guard(|| validate_node_inner(node, schema, path, ctx, errors))
}

fn validate_node_inner<'d>(
    node: &Data<'d>,
    schema: &Value,
    path: &str,
    ctx: Ctx<'_, '_, 'd>,
    errors: &mut Vec<SchemaError>,
) {
    // A boolean schema: `true` accepts anything, `false` rejects everything.
    if let Value::Bool(accept) = schema {
        if !*accept {
            errors.push(err(node, path, "value is not allowed (schema is false)"));
        }
        return;
    }

    let Value::Mapping(_) = schema else {
        // Never met: the up-front check takes a schema as a mapping or a
        // boolean only, here and behind every `$ref`.
        return;
    };

    // `$ref`: resolve the `#/...` pointer against the root schema and validate
    // against the target. Draft-07 semantics: a `$ref` ignores any sibling
    // keywords, so this returns afterward. An unresolvable reference is an error
    // (not silently permissive). A straight `$ref` cycle is cut by the per-chain
    // depth bound; a cycle that branches through a combinator is cut by the
    // shared total-follow budget, which a depth cap alone cannot bound.
    if let Some(Value::String(reference)) = get(schema, "$ref") {
        if ctx.ref_depth >= MAX_REF_DEPTH || ctx.ref_budget.get() == 0 {
            errors.push(schema_fault(
                node,
                path,
                "schema $ref nesting too deep (cyclic reference?)",
            ));
            return;
        }
        ctx.ref_budget.set(ctx.ref_budget.get() - 1);
        match resolve_ref(ctx.root, reference) {
            Some(target) => {
                let next = Ctx {
                    ref_depth: ctx.ref_depth + 1,
                    ..ctx
                };
                validate_node(node, target, path, next, errors);
            }
            None => errors.push(schema_fault(
                node,
                path,
                &format!("unresolvable schema $ref '{reference}'"),
            )),
        }
        return;
    }

    let resolved = resolve(node, ctx.yaml_11);

    if let Some(type_schema) = get(schema, "type") {
        check_type(node, &resolved, type_schema, path, errors);
    }
    // `enum`/`const` compare the *whole* value, nested containers included, so
    // they need the fully resolved structure. The shallow `resolved` above keeps
    // every sequence/mapping empty (enough for `type`/numeric/string checks but
    // not for equality), so resolve deeply here, only when one is present. The
    // deep tree is dropped iteratively (`drop_value_tree`): its depth is bounded
    // only by `MAX_DEPTH` over untrusted input, so a recursive teardown could
    // overflow a small thread stack and kill the interpreter.
    if let Some(Value::Sequence(options)) = get(schema, "enum") {
        let value = resolve_deep(node, ctx);
        // One comparison for all options, so the value is hashed once and not
        // once for each option it is held against.
        let comparison = Comparison::default();
        if !options.iter().any(|opt| comparison.equal(opt, &value)) {
            errors.push(err(
                node,
                path,
                "value is not one of the allowed enum values",
            ));
        }
        crate::stack::drop_value_tree(value);
    }
    if let Some(const_schema) = get(schema, "const") {
        let value = resolve_deep(node, ctx);
        if !value_eq(const_schema, &value) {
            errors.push(err(node, path, "value does not equal the required const"));
        }
        crate::stack::drop_value_tree(value);
    }

    check_numeric(node, &resolved, schema, path, errors);
    check_string(node, &resolved, schema, path, errors);
    check_object(node, schema, path, ctx, errors);
    check_array(node, schema, path, ctx, errors);
    check_combinators(node, schema, path, ctx, errors);
}

fn check_type(
    node: &Data<'_>,
    resolved: &Value,
    type_schema: &Value,
    path: &str,
    errors: &mut Vec<SchemaError>,
) {
    let matches = match type_schema {
        Value::String(t) => type_matches(t, resolved),
        Value::Sequence(types) => types
            .iter()
            .any(|t| matches!(t, Value::String(name) if type_matches(name, resolved))),
        _ => true,
    };
    if !matches {
        let expected = match type_schema {
            Value::String(t) => t.to_string(),
            Value::Sequence(types) => types
                .iter()
                .filter_map(|t| match t {
                    Value::String(s) => Some(s.as_ref()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" | "),
            _ => "?".to_owned(),
        };
        errors.push(err(
            node,
            path,
            &format!("expected type {expected}, found {}", type_name(resolved)),
        ));
    }
}

fn type_matches(name: &str, value: &Value) -> bool {
    match name {
        "null" => matches!(value, Value::Null),
        "boolean" => matches!(value, Value::Bool(_)),
        // `BigInt` is an integer too large for `i64`; it is still an integer (and
        // a number) for schema typing. Per JSON Schema draft-07 a float with a
        // zero fractional part is also an integer (`1.0`, `100.0`, `1e2`), so a
        // YAML scalar written that way validates against `integer` (matching the
        // `jsonschema` reference); a non-integral float like `2.5` does not.
        "integer" => match value {
            Value::Int(_) | Value::BigInt(_) => true,
            Value::Float(f) => f.is_finite() && f.fract() == 0.0,
            _ => false,
        },
        "number" => matches!(value, Value::Int(_) | Value::Float(_) | Value::BigInt(_)),
        "string" => matches!(value, Value::String(_)),
        "array" => matches!(value, Value::Sequence(_)),
        "object" => matches!(value, Value::Mapping(_)),
        _ => true,
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Int(_) | Value::BigInt(_) => "integer",
        Value::Float(_) => "number",
        Value::String(_) | Value::PlainTimestamp(_) => "string",
        // A resolved timestamp has no JSON Schema type of its own; treat it as a
        // string (its ISO form), the JSON projection of a date/datetime.
        Value::Timestamp(_) => "string",
        Value::Sequence(_) => "array",
        Value::Mapping(_) => "object",
        Value::Tagged(_, inner) => type_name(inner),
        // The schema and the values it checks are built from Python objects
        // and composed nodes, so this is never met; it reads as its node.
        Value::Shared(shared) => type_name(shared.value()),
    }
}

fn check_numeric(
    node: &Data<'_>,
    resolved: &Value,
    schema: &Value,
    path: &str,
    errors: &mut Vec<SchemaError>,
) {
    let Some(num) = as_f64(resolved) else { return };
    let value = shown_number(resolved);

    // Each bound, with the orderings of the value against it that it accepts
    // and what the value is when it has another one. A NaN orders with
    // nothing, so it is within no bound.
    let bounds: [(&str, &[Ordering], &str); 4] = [
        (
            "minimum",
            &[Ordering::Greater, Ordering::Equal],
            "is less than minimum",
        ),
        (
            "maximum",
            &[Ordering::Less, Ordering::Equal],
            "is greater than maximum",
        ),
        (
            "exclusiveMinimum",
            &[Ordering::Greater],
            "is not greater than",
        ),
        ("exclusiveMaximum", &[Ordering::Less], "is not less than"),
    ];
    for (keyword, accepted, failure) in bounds {
        let Some(bound) = get(schema, keyword).filter(|bound| as_f64(bound).is_some()) else {
            continue;
        };
        let bound_shown = shown_number(bound);
        let message = match number::compare(resolved, bound) {
            Some(ordering) if accepted.contains(&ordering) => continue,
            Some(_) => format!("value {value} {failure} {bound_shown}"),
            None => format!("value {value} cannot be compared with {keyword} {bound_shown}"),
        };
        errors.push(err(node, path, &message));
    }

    if let Some(mult_value) = get(schema, "multipleOf") {
        if let Some(mult) = as_f64(mult_value) {
            if mult > 0.0 && !is_multiple_of(resolved, mult_value, num, mult) {
                let mult = shown_number(mult_value);
                errors.push(err(
                    node,
                    path,
                    &format!("value {value} is not a multiple of {mult}"),
                ));
            }
        }
    }
}

/// A number as an error message shows it: an integer by its own digits, which
/// a float would round past 2^53, and cut short when it is very long.
fn shown_number(value: &Value) -> String {
    match value {
        Value::Int(int) => int.to_string(),
        Value::BigInt(literal) => shown(literal).into_owned(),
        _ => as_f64(value).map_or_else(String::new, |float| float.to_string()),
    }
}

/// A value's exact integer form, if it has one: a plain `Int`, or a `BigInt`
/// whose digits fit `i128` (which covers every realistic integer). Used for an
/// exact `multipleOf` check that a lossy `f64` conversion would get wrong.
fn as_i128(value: &Value) -> Option<i128> {
    match value {
        Value::Int(i) => Some(*i as i128),
        Value::BigInt(s) => crate::resolver::bigint::to_i128(s),
        _ => None,
    }
}

/// Whether `value` is an integer multiple of `mult_value`.
///
/// When both operands are integers the check is exact (integer modulo), so a
/// large integer like `10000000000000001` is not mistaken for a multiple of `2`
/// after losing precision as an `f64`. When either operand is a float the check
/// is best-effort within floating-point precision: the value must sit within a
/// few ULPs of the nearest multiple, so `0.3` counts as a multiple of `0.1`
/// (binary rounding) while `3.0000001` does not. `mult` is positive (the caller
/// guards `mult > 0`, per the JSON Schema requirement).
fn is_multiple_of(value: &Value, mult_value: &Value, num: f64, mult: f64) -> bool {
    if let (Some(v), Some(m)) = (as_i128(value), as_i128(mult_value)) {
        return m != 0 && v % m == 0;
    }
    let nearest = (num / mult).round() * mult;
    (num - nearest).abs() <= num.abs().max(mult) * f64::EPSILON * 8.0
}

fn check_string(
    node: &Data<'_>,
    resolved: &Value,
    schema: &Value,
    path: &str,
    errors: &mut Vec<SchemaError>,
) {
    let Value::String(s) = resolved else { return };
    let len = s.chars().count() as i64;
    if let Some(min) = get(schema, "minLength").and_then(as_count_bound) {
        if len < min {
            errors.push(err(
                node,
                path,
                &format!("string is shorter than minLength {min}"),
            ));
        }
    }
    if let Some(max) = get(schema, "maxLength").and_then(as_count_bound) {
        if len > max {
            errors.push(err(
                node,
                path,
                &format!("string is longer than maxLength {max}"),
            ));
        }
    }
    if let Some(Value::String(pattern)) = get(schema, "pattern") {
        match compile_pattern(pattern) {
            Ok(re) if !re.is_match(s) => errors.push(err(
                node,
                path,
                &format!("string does not match pattern /{pattern}/"),
            )),
            Err(message) => errors.push(schema_fault(node, path, &message)),
            _ => {}
        }
    }
}

/// Compile a JSON Schema `pattern` into a `regex::Regex`. JSON Schema patterns
/// are unanchored (a match anywhere satisfies them), which is the crate's default.
/// An invalid pattern is surfaced as a schema error rather than silently ignored.
fn compile_pattern(pattern: &str) -> Result<regex::Regex, String> {
    regex::Regex::new(pattern)
        .map_err(|_| format!("schema has an invalid regex pattern /{pattern}/"))
}

fn check_object<'d>(
    node: &Data<'d>,
    schema: &Value,
    path: &str,
    ctx: Ctx<'_, '_, 'd>,
    errors: &mut Vec<SchemaError>,
) {
    let Some(pairs) = node.entries(ctx, true) else {
        return;
    };

    let properties = get(schema, "properties");

    // required
    if let Some(Value::Sequence(required)) = get(schema, "required") {
        for req in required {
            if let Value::String(name) = req {
                if !pairs.iter().any(|(k, _)| scalar_key_eq(k, name)) {
                    errors.push(err(
                        node,
                        path,
                        &format!("missing required property '{name}'"),
                    ));
                }
            }
        }
    }

    // properties + patternProperties + additionalProperties
    let additional = get(schema, "additionalProperties");
    let pattern_properties = match get(schema, "patternProperties") {
        Some(Value::Mapping(entries)) => entries.as_slice(),
        _ => &[],
    };
    // Compile each `patternProperties` regex once, up front, and reuse it across
    // every key: compilation is far costlier than matching, so recompiling per
    // key would be O(keys x patterns). An invalid pattern is reported once here,
    // not once per key.
    let compiled_patterns: Vec<(Result<regex::Regex, String>, &Value)> = pattern_properties
        .iter()
        .filter_map(|(pat, subschema)| match pat {
            Value::String(pattern) => Some((compile_pattern(pattern), subschema)),
            _ => None,
        })
        .collect();
    for (compiled, _) in &compiled_patterns {
        if let Err(message) = compiled {
            errors.push(schema_fault(node, path, message));
        }
    }
    for (key, val) in pairs.iter() {
        let Some(key_name) = scalar_key_name(key) else {
            continue;
        };
        let child_path = format!("{path}.{key_name}");
        let mut matched = false;
        if let Some(props) = properties {
            if let Some(subschema) = get(props, &key_name) {
                matched = true;
                validate_node(val, subschema, &child_path, ctx.child(), errors);
            }
        }
        // patternProperties: a key matching a pattern is validated against that
        // pattern's schema, and (like `properties`) is no longer "additional".
        for (compiled, subschema) in &compiled_patterns {
            if let Ok(re) = compiled {
                if re.is_match(&key_name) {
                    matched = true;
                    validate_node(val, subschema, &child_path, ctx.child(), errors);
                }
            }
        }
        if !matched {
            match additional {
                Some(Value::Bool(false)) => errors.push(err(
                    val,
                    &child_path,
                    &format!("additional property '{}' is not allowed", shown(&key_name)),
                )),
                Some(sub @ Value::Mapping(_)) => {
                    validate_node(val, sub, &child_path, ctx.child(), errors)
                }
                _ => {}
            }
        }
    }

    // minProperties / maxProperties
    let count = pairs.len() as i64;
    if let Some(min) = get(schema, "minProperties").and_then(as_count_bound) {
        if count < min {
            errors.push(err(
                node,
                path,
                &format!("object has fewer than minProperties {min}"),
            ));
        }
    }
    if let Some(max) = get(schema, "maxProperties").and_then(as_count_bound) {
        if count > max {
            errors.push(err(
                node,
                path,
                &format!("object has more than maxProperties {max}"),
            ));
        }
    }

    // propertyNames: every key must validate against the subschema *as a string*.
    // JSON Schema always treats a property name as a string, so validate the raw
    // key lexeme wrapped in a string node rather than the resolved key (a `123:`
    // key is the name "123", not the integer 123, so `type: string` passes and a
    // `pattern` is actually applied to it).
    if let Some(names_schema) = get(schema, "propertyNames") {
        for (key, _) in pairs.iter() {
            if let Some(name) = scalar_key_name(key) {
                let child_path = format!("{path}.{name}");
                let name_node = Data::Text {
                    text: Rc::from(name),
                    span: key.span(),
                };
                validate_node(&name_node, names_schema, &child_path, ctx.child(), errors);
            }
        }
    }

    // dependencies: a present property can require sibling properties (an array of
    // names) or that the whole object validate against a schema (a schema
    // dependency), per draft-07.
    if let Some(Value::Mapping(deps)) = get(schema, "dependencies") {
        for (dep_key, dep_val) in deps {
            let Value::String(trigger) = dep_key else {
                continue;
            };
            if !pairs.iter().any(|(k, _)| scalar_key_eq(k, trigger)) {
                continue;
            }
            match dep_val {
                // Property dependency: each named sibling must also be present.
                Value::Sequence(required) => {
                    for req in required {
                        if let Value::String(name) = req {
                            if !pairs.iter().any(|(k, _)| scalar_key_eq(k, name)) {
                                errors.push(err(
                                    node,
                                    path,
                                    &format!(
                                        "property '{trigger}' requires '{name}' to also be present"
                                    ),
                                ));
                            }
                        }
                    }
                }
                // Schema dependency: the whole object must match the schema.
                Value::Mapping(_) | Value::Bool(_) => {
                    validate_node(node, dep_val, path, ctx.child(), errors);
                }
                _ => {}
            }
        }
    }
}

fn check_array<'d>(
    node: &Data<'d>,
    schema: &Value,
    path: &str,
    ctx: Ctx<'_, '_, 'd>,
    errors: &mut Vec<SchemaError>,
) {
    let Some(items) = node.items(ctx) else {
        return;
    };
    let len = items.len() as i64;

    if let Some(min) = get(schema, "minItems").and_then(as_count_bound) {
        if len < min {
            errors.push(err(
                node,
                path,
                &format!("array has fewer than minItems {min}"),
            ));
        }
    }
    if let Some(max) = get(schema, "maxItems").and_then(as_count_bound) {
        if len > max {
            errors.push(err(
                node,
                path,
                &format!("array has more than maxItems {max}"),
            ));
        }
    }
    match get(schema, "items") {
        // Tuple form: `items` is an array of schemas validated positionally
        // (draft-07). Element `i` is checked against `items[i]`; elements past
        // the tuple are checked against `additionalItems` (a schema to apply, or
        // `false` to forbid extras), and allowed when it is absent.
        Some(Value::Sequence(schemas)) => {
            let additional = get(schema, "additionalItems");
            for (i, item) in items.iter().enumerate() {
                let child_path = format!("{path}[{i}]");
                if let Some(subschema) = schemas.get(i) {
                    validate_node(item, subschema, &child_path, ctx.child(), errors);
                } else {
                    match additional {
                        Some(Value::Bool(false)) => errors.push(err(
                            item,
                            &child_path,
                            &format!("array has more items than the {} allowed", schemas.len()),
                        )),
                        Some(sub @ (Value::Mapping(_) | Value::Bool(true))) => {
                            validate_node(item, sub, &child_path, ctx.child(), errors)
                        }
                        _ => {}
                    }
                }
            }
        }
        // Single-schema form: every element is validated against the one schema.
        Some(items_schema) => {
            for (i, item) in items.iter().enumerate() {
                let child_path = format!("{path}[{i}]");
                validate_node(item, items_schema, &child_path, ctx.child(), errors);
            }
        }
        None => {}
    }

    // uniqueItems: no two elements may be equal. Elements are compared with
    // `value_eq`, the same equality `enum`/`const` use (and the `jsonschema`
    // reference): `1` equals `1.0`, and objects compare order-independently, so
    // `[1, 1.0]` and `[{a: 1, b: 2}, {b: 2, a: 1}]` are flagged as duplicates. The
    // resolved values are dropped iteratively to keep a deep tree from
    // overflowing the stack on teardown. An untrusted document decides how many
    // items there are, so they are not compared pair by pair (see
    // [`has_equal_values`]).
    if matches!(get(schema, "uniqueItems"), Some(Value::Bool(true))) {
        let resolved: Vec<Value> = items.iter().map(|item| resolve_deep(item, ctx)).collect();
        let duplicate = has_equal_values(&resolved);
        for value in resolved {
            crate::stack::drop_value_tree(value);
        }
        if duplicate {
            errors.push(err(node, path, "array items are not unique"));
        }
    }

    // contains: at least one element must validate against the subschema.
    if let Some(contains) = get(schema, "contains") {
        let any = items
            .iter()
            .any(|item| matches(item, contains, path, ctx.child(), errors));
        if !any {
            errors.push(err(
                node,
                path,
                "no array item matches the 'contains' schema",
            ));
        }
    }
}

fn check_combinators<'d>(
    node: &Data<'d>,
    schema: &Value,
    path: &str,
    ctx: Ctx<'_, '_, 'd>,
    errors: &mut Vec<SchemaError>,
) {
    // Combinator sub-schemas apply to the *same* node, so `ctx` passes through
    // unchanged: the `$ref` depth is not reset (a sub-schema that is itself a
    // `$ref` still counts toward the cycle bound) and not incremented here (the
    // increment happens in `validate_node_inner` when a `$ref` is actually
    // followed).
    if let Some(Value::Sequence(subs)) = get(schema, "allOf") {
        for sub in subs {
            validate_node(node, sub, path, ctx, errors);
        }
    }
    if let Some(Value::Sequence(subs)) = get(schema, "anyOf") {
        let any = subs.iter().any(|sub| matches(node, sub, path, ctx, errors));
        if !any {
            errors.push(err(
                node,
                path,
                "value does not match any of the anyOf schemas",
            ));
        }
    }
    if let Some(Value::Sequence(subs)) = get(schema, "oneOf") {
        let count = subs
            .iter()
            .filter(|sub| matches(node, sub, path, ctx, errors))
            .count();
        if count != 1 {
            errors.push(err(
                node,
                path,
                &format!("value matches {count} of the oneOf schemas (exactly one required)"),
            ));
        }
    }
    if let Some(sub) = get(schema, "not") {
        if matches(node, sub, path, ctx, errors) {
            errors.push(err(node, path, "value must not match the 'not' schema"));
        }
    }
}

// -- Helpers --

/// Whether `node` matches `schema`, for a keyword that only asks (`anyOf`,
/// `oneOf`, `not`, `contains`). What the node fails on stays out of `errors`.
/// A fault in the schema itself is passed on: a broken branch is no mismatch,
/// and read as one, `not` would turn it into a pass.
fn matches<'d>(
    node: &Data<'d>,
    schema: &Value,
    path: &str,
    ctx: Ctx<'_, '_, 'd>,
    errors: &mut Vec<SchemaError>,
) -> bool {
    let mut probe = Vec::new();
    validate_node(node, schema, path, ctx, &mut probe);

    let matched = probe.is_empty();
    errors.extend(probe.into_iter().filter(|error| error.schema_fault));
    matched
}

/// Resolve a value to a plain `Value` for comparison and type checks. Schema
/// validation uses the spec schema (1.1 or 1.2); the PyYAML-compat bool variant
/// is a parse-time interop concern and does not affect type validation here.
fn resolve(data: &Data<'_>, yaml_11: bool) -> Value<'static> {
    let node = match data {
        Data::Node { node, .. } => node,
        Data::Kept { .. } => return Value::Sequence(Vec::new()),
        Data::Text { text, .. } => return Value::String(text.to_string().into()),
    };
    let (text, style) = match &node.kind {
        YamlNodeKind::Scalar(text, style) => (text.as_str(), *style),
        // An empty node under a tag resolves that tag against empty content,
        // as loading does: `key: !!str` is the empty string, not null.
        YamlNodeKind::Null if node.tag().is_some() => ("", ScalarStyle::Plain),
        YamlNodeKind::Null | YamlNodeKind::Alias(_) => return Value::Null,
        YamlNodeKind::Sequence(_) => return Value::Sequence(Vec::new()),
        YamlNodeKind::Mapping(_) => return Value::Mapping(Vec::new()),
    };

    let schema = crate::resolver::Schema::new(yaml_11, false);
    match schema.resolve(text, style, node.resolved_tag()) {
        ResolvedValue::Null => Value::Null,
        ResolvedValue::Bool(b) => Value::Bool(b),
        ResolvedValue::Int(i) => Value::Int(i),
        ResolvedValue::BigInt(s) => Value::BigInt(s.into()),
        ResolvedValue::Float(f) => Value::Float(f),
        ResolvedValue::String(s) => Value::String(s.into()),
    }
}

/// Like [`resolve`], but recurses into sequences and mappings so the full nested
/// structure is materialized. Used only by `enum`/`const`, which compare the
/// whole value; the shallow [`resolve`] leaves containers empty, which would make
/// `const {}` match any mapping and a non-empty `const`/`enum` match nothing.
///
/// Incomplete when there was no memory left for all of it, which `ctx` records.
fn resolve_deep<'d>(data: &Data<'d>, ctx: Ctx<'_, '_, 'd>) -> Value<'static> {
    resolve_tree(data, ctx, true)
}

/// [`resolve_deep`], applying the `<<` merge keys of mappings when `merging`.
/// Nothing merges inside a mapping key: a `<<` there is a key like any other,
/// as `loads()` reads it.
fn resolve_tree<'d>(data: &Data<'d>, ctx: Ctx<'_, '_, 'd>, merging: bool) -> Value<'static> {
    // Grow the native stack on demand: this recurses once per nesting level over
    // the (depth-bounded) AST, matching `validate_node`. See [`crate::stack`].
    crate::stack::guard(|| {
        if let Some(items) = data.items(ctx) {
            return Value::Sequence(
                items
                    .iter()
                    .map(|item| resolve_tree(item, ctx, merging))
                    .collect(),
            );
        }
        let entries = if merging {
            data.entries(ctx, true)
        } else {
            data.written_entries(ctx)
        };
        if let Some(entries) = entries {
            return Value::Mapping(
                entries
                    .iter()
                    .map(|(key, value)| {
                        (
                            resolve_tree(key, ctx, false),
                            resolve_tree(value, ctx, merging),
                        )
                    })
                    .collect(),
            );
        }
        resolve(data, ctx.yaml_11)
    })
}

/// Resolve a JSON Schema `$ref` against the root schema. Only local pointers are
/// supported: a `#` fragment naming a path within the same document (the common
/// `#/$defs/name` / `#/definitions/name` form, or any deeper path). Returns the
/// referenced subschema, or `None` for a remote reference (one not starting with
/// `#`, which would need a network or external resolver) or a pointer that does
/// not exist. `None` is reported by the validator as an error, never silently
/// treated as a permissive schema.
fn resolve_ref<'a, 'v>(root: &'a Value<'v>, reference: &str) -> Option<&'a Value<'v>> {
    resolve_ref_with(root, reference, get)
}

/// [`resolve_ref`], with the lookup of a key in a mapping left to `lookup`.
fn resolve_ref_with<'a, 'v>(
    root: &'a Value<'v>,
    reference: &str,
    mut lookup: impl FnMut(&'a Value<'v>, &str) -> Option<&'a Value<'v>>,
) -> Option<&'a Value<'v>> {
    let pointer = reference.strip_prefix('#')?;
    if pointer.is_empty() {
        return Some(root); // `#` is the whole schema
    }
    // A non-empty fragment must be a JSON Pointer (`#/...`).
    let pointer = pointer.strip_prefix('/')?;
    let mut current = root;
    for raw in pointer.split('/') {
        // JSON Pointer unescaping: `~1` -> `/`, then `~0` -> `~` (RFC 6901).
        let token = raw.replace("~1", "/").replace("~0", "~");
        current = match current {
            Value::Mapping(_) => lookup(current, &token)?,
            Value::Sequence(items) => items.get(token.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

/// Look up a key in an object schema.
fn get<'a, 'v>(schema: &'a Value<'v>, key: &str) -> Option<&'a Value<'v>> {
    match schema {
        Value::Mapping(pairs) => pairs
            .iter()
            .find(|(k, _)| matches!(k, Value::String(s) if s.as_ref() == key))
            .map(|(_, v)| v),
        _ => None,
    }
}

fn as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Int(i) => Some(*i as f64),
        Value::Float(f) => Some(*f),
        // The nearest float, which says a big integer is a number. The bound
        // checks compare it exactly, see [`number::compare`].
        Value::BigInt(s) => Some(crate::resolver::bigint::to_f64(s)),
        _ => None,
    }
}

/// A count bound (`minLength`/`maxItems` and friends), accepting an integer or an
/// integer-valued float, as JSON Schema permits either spelling. One beyond `i64`
/// reads as the nearest `i64`, which no count gets past either.
fn as_count_bound(value: &Value) -> Option<i64> {
    match value {
        Value::Int(i) => Some(*i),
        Value::Float(f) if f.fract() == 0.0 && f.is_finite() => Some(*f as i64),
        Value::BigInt(s) => Some(crate::resolver::bigint::to_f64(s) as i64),
        _ => None,
    }
}

/// Whether `a` and `b` are equal as `enum`, `const` and `uniqueItems` see it.
fn value_eq(a: &Value, b: &Value) -> bool {
    Comparison::default().equal(a, b)
}

/// Whether two of `values` are equal, by [`value_eq`].
///
/// Only values with the same hash are compared, so this takes time in line
/// with how much there is to look at, not with the number of pairs of values.
fn has_equal_values(values: &[Value]) -> bool {
    let comparison = Comparison::default();
    let mut seen: HashMap<u64, Vec<&Value>, ahash::RandomState> = HashMap::default();
    for value in values {
        let same_hash = seen.entry(comparison.hash(value)).or_default();
        if same_hash
            .iter()
            .any(|earlier| comparison.equal(earlier, value))
        {
            return true;
        }
        same_hash.push(value);
    }

    false
}

/// The integer the float `number` is exactly, if it is one an `i64` holds.
///
/// An integer equals a float only when they are the same number. Above 2^53 a
/// float cannot hold every integer, so converting the integer to a float
/// instead would make `9007199254740993` equal `9007199254740992.0`, and equal
/// to every other integer that rounds to that float.
fn integer_of(number: f64) -> Option<i64> {
    // Both bounds are exact as floats: -2^63 is an `i64`, 2^63 is one past
    // the last.
    const FIRST: f64 = i64::MIN as f64;
    const PAST_LAST: f64 = -FIRST;

    let is_integer = number.fract() == 0.0 && (FIRST..PAST_LAST).contains(&number);
    is_integer.then_some(number as i64)
}

/// The fewest pairs of a mapping that are found by their hash. Below it,
/// comparing them all is cheaper than hashing them.
const HASHED_PAIRS: usize = 16;

/// One comparison of values, of two or of all items of an array.
///
/// It hashes values so that two that are equal have the same hash, seeded at
/// random, so a document cannot be written to make its values collide. Two
/// collections are only compared piece by piece when their hashes agree.
///
/// The hash of a collection is kept, by the address of the value. A document
/// nests as deep as it likes, and without that each level would hash
/// everything below it again. So the values compared must stay where they are
/// for as long as this lives.
#[derive(Default)]
struct Comparison {
    state: ahash::RandomState,
    /// How many NaNs were hashed. A NaN equals nothing, itself included, and
    /// neither does anything that holds one. Each gets a hash of its own, or
    /// a sequence of them would all be compared with each other for nothing.
    nans: std::cell::Cell<u64>,
    /// The hash of each collection hashed so far, by its address.
    collections: RefCell<HashMap<usize, u64, ahash::RandomState>>,
}

impl Comparison {
    fn equal(&self, a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Int(i), Value::Float(f)) | (Value::Float(f), Value::Int(i)) => {
                integer_of(*f) == Some(*i)
            }
            // A big integer keeps the radix it was written in, so two spellings
            // of one value (`18446744073709551616`, `0x10000000000000000`)
            // differ as text and are compared by value.
            (Value::BigInt(x), Value::BigInt(y)) => {
                crate::resolver::bigint::identity(x) == crate::resolver::bigint::identity(y)
            }
            (Value::Int(i), Value::BigInt(big)) | (Value::BigInt(big), Value::Int(i)) => {
                crate::resolver::bigint::to_i64(big) == Some(*i)
            }
            // The lowest `i64` is read as a big integer, and equals the float
            // it is like any other integer does.
            (Value::Float(f), Value::BigInt(big)) | (Value::BigInt(big), Value::Float(f)) => {
                let integer = crate::resolver::bigint::to_i64(big);
                integer.is_some() && integer == integer_of(*f)
            }
            // Arrays are equal element-wise, in order. Both sides can be
            // document values (`uniqueItems` compares two items), as deep as
            // the input nests, so each collection level grows the stack on
            // demand. See [`crate::stack`].
            (Value::Sequence(xs), Value::Sequence(ys)) => crate::stack::guard(|| {
                xs.len() == ys.len()
                    && self.hash(a) == self.hash(b)
                    && xs.iter().zip(ys).all(|(x, y)| self.equal(x, y))
            }),
            // Objects are equal when they hold the same pairs: order does not
            // matter, and each pair on one side has an equal pair of its own
            // on the other. A mapping inside a key keeps a pair it repeats, so
            // `{a: 1, a: 1, b: 2}` is not `{a: 1, b: 2, b: 2}`.
            (Value::Mapping(xs), Value::Mapping(ys)) => crate::stack::guard(|| {
                xs.len() == ys.len() && self.hash(a) == self.hash(b) && self.has_every_pair(ys, xs)
            }),
            _ => a == b,
        }
    }

    /// Whether the mapping `pairs` has a pair of its own for each one of
    /// `wanted`, equal to it. No pair of `pairs` counts for two of `wanted`.
    fn has_every_pair(&self, pairs: &[(Value, Value)], wanted: &[(Value, Value)]) -> bool {
        let is_pair = |(key, value): &(Value, Value),
                       (wanted_key, wanted_value): &(Value, Value)| {
            self.equal(key, wanted_key) && self.equal(value, wanted_value)
        };

        // Equality is transitive, so taking the first free pair that is equal
        // never leaves a later one of `wanted` without its match.
        //
        // The hashes go first here too. A key that is a collection can repeat
        // with another value each time, and without them every pair that has
        // it would be walked through before its value turned it down.
        if pairs.len() < HASHED_PAIRS {
            let hashes: Vec<u64> = pairs.iter().map(|pair| self.pair(pair)).collect();
            let mut taken = vec![false; pairs.len()];
            return wanted.iter().all(|wanted| {
                let hash = self.pair(wanted);
                let free = (0..pairs.len())
                    .find(|&at| !taken[at] && hashes[at] == hash && is_pair(&pairs[at], wanted));
                free.is_some_and(|at| {
                    taken[at] = true;
                    true
                })
            });
        }

        // Two large mappings can be written in any order, so each pair is
        // found by its hash instead of by going over all of the other mapping.
        // By the hash of the whole pair, and a pair leaves once it is taken: a
        // mapping inside a key can repeat one key, or one pair, any number of
        // times, and neither may make a lookup go over the repeats.
        let mut free: HashMap<u64, Vec<&(Value, Value)>, ahash::RandomState> = HashMap::default();
        for pair in pairs {
            free.entry(self.pair(pair)).or_default().push(pair);
        }

        wanted.iter().all(|wanted| {
            let Some(same_hash) = free.get_mut(&self.pair(wanted)) else {
                return false;
            };
            let equal = same_hash.iter().position(|pair| is_pair(pair, wanted));
            equal.is_some_and(|at| {
                same_hash.swap_remove(at);
                true
            })
        })
    }

    /// A hash of `value` that every value equal to it has too.
    fn hash(&self, value: &Value) -> u64 {
        let value = value.resolved();
        match value {
            Value::Null => self.state.hash_one(0u8),
            Value::Bool(flag) => self.state.hash_one((1u8, flag)),
            // `1` equals `1.0`, so a float that is an integer is hashed as it.
            Value::Int(number) => self.integer(*number),
            Value::Float(number) => match integer_of(*number) {
                Some(integer) => self.integer(integer),
                None => self.float(*number),
            },
            // A big integer equals an `i64` of its value, and another spelling
            // of itself.
            Value::BigInt(literal) => match crate::resolver::bigint::to_i64(literal) {
                Some(number) => self.integer(number),
                None => self
                    .state
                    .hash_one((3u8, crate::resolver::bigint::identity(literal))),
            },
            Value::String(text) | Value::PlainTimestamp(text) => {
                self.state.hash_one((4u8, text.as_ref()))
            }
            Value::Timestamp(timestamp) => self.state.hash_one((5u8, format!("{timestamp:?}"))),
            Value::Sequence(items) => self.collection(value, || {
                items
                    .iter()
                    .fold(self.state.hash_one((6u8, items.len())), |hash, item| {
                        self.state.hash_one((hash, self.hash(item)))
                    })
            }),
            // Added up, as the pairs of two equal mappings can come in any order.
            Value::Mapping(pairs) => self.collection(value, || {
                pairs
                    .iter()
                    .fold(self.state.hash_one((7u8, pairs.len())), |hash, pair| {
                        hash.wrapping_add(self.pair(pair))
                    })
            }),
            Value::Tagged(tag, tagged) => self.state.hash_one((8u8, tag, self.hash(tagged))),
            // `resolved()` never gives a shared node.
            Value::Shared(_) => self.state.hash_one(9u8),
        }
    }

    /// The hash of the collection `value`, which `compute` works out the first
    /// time it is asked for.
    fn collection(&self, value: &Value, compute: impl FnOnce() -> u64) -> u64 {
        let address = std::ptr::from_ref(value).addr();
        if let Some(&hash) = self.collections.borrow().get(&address) {
            return hash;
        }

        // As deep as the document nests, so the stack grows on demand, as it
        // does in `equal`.
        let hash = crate::stack::guard(compute);
        self.collections.borrow_mut().insert(address, hash);
        hash
    }

    /// The hash of a pair of a mapping.
    fn pair(&self, (key, value): &(Value, Value)) -> u64 {
        self.state.hash_one((self.hash(key), self.hash(value)))
    }

    fn integer(&self, number: i64) -> u64 {
        self.state.hash_one((2u8, number))
    }

    /// The hash of a float that is no integer an `i64` holds.
    fn float(&self, number: f64) -> u64 {
        if number.is_nan() {
            self.nans.set(self.nans.get() + 1);
            return self.state.hash_one((10u8, self.nans.get()));
        }

        self.state.hash_one((11u8, number.to_bits()))
    }
}

fn scalar_key_eq(key: &Data<'_>, name: &str) -> bool {
    key.scalar_text() == Some(name)
}

fn scalar_key_name(key: &Data<'_>) -> Option<String> {
    key.scalar_text().map(str::to_owned)
}

fn err(node: &Data<'_>, path: &str, message: &str) -> SchemaError {
    SchemaError {
        message: message.to_owned(),
        span: node.span(),
        path: path.to_owned(),
        schema_fault: false,
    }
}

/// An error for a part of the schema the validator cannot use, met at `node`.
fn schema_fault(node: &Data<'_>, path: &str, message: &str) -> SchemaError {
    SchemaError {
        schema_fault: true,
        ..err(node, path, message)
    }
}

#[cfg(test)]
mod tests {
    use super::{CheckedSchema, SchemaError};
    use crate::decode::{DecodeError, HandledTags, Value};
    use crate::key_text::Reading;
    use crate::roundtrip::composer::compose;
    use crate::roundtrip::YamlNode;

    fn node(src: &str) -> YamlNode {
        compose(src).unwrap().into_iter().next().unwrap()
    }
    fn s(text: &str) -> Value<'static> {
        Value::String(text.to_owned().into())
    }
    fn obj(pairs: Vec<(&str, Value<'static>)>) -> Value<'static> {
        Value::Mapping(pairs.into_iter().map(|(k, v)| (s(k), v)).collect())
    }
    fn validate(node: &YamlNode, schema: &Value) -> Result<Vec<SchemaError>, DecodeError> {
        let schema = CheckedSchema::new(schema.clone()).expect("a well-formed schema");
        super::validate(
            node,
            &schema,
            Reading::default(),
            HandledTags::None,
            &mut super::Budget::new(),
        )
    }
    fn errors(src: &str, schema: &Value) -> usize {
        validate(&node(src), schema).expect("no alias bomb").len()
    }

    #[test]
    fn type_check() {
        let schema = obj(vec![("type", s("integer"))]);
        assert_eq!(errors("42", &schema), 0);
        assert!(errors("hello", &schema) > 0);
    }

    #[test]
    fn required_keys() {
        let schema = obj(vec![
            ("type", s("object")),
            ("required", Value::Sequence(vec![s("a")])),
        ]);
        assert_eq!(errors("a: 1\n", &schema), 0);
        assert!(errors("b: 1\n", &schema) > 0);
    }

    #[test]
    fn enum_membership() {
        let schema = obj(vec![("enum", Value::Sequence(vec![s("debug"), s("info")]))]);
        assert_eq!(errors("info", &schema), 0);
        assert!(errors("verbose", &schema) > 0);
    }

    #[test]
    fn numeric_bounds() {
        let schema = obj(vec![("type", s("integer")), ("maximum", Value::Int(100))]);
        assert_eq!(errors("50", &schema), 0);
        assert!(errors("200", &schema) > 0);
    }

    #[test]
    fn nested_property_error_reports_json_path() {
        let schema = obj(vec![
            ("type", s("object")),
            (
                "properties",
                obj(vec![("port", obj(vec![("type", s("integer"))]))]),
            ),
        ]);
        let report = validate(&node("port: not_an_int\n"), &schema).expect("no alias bomb");
        assert_eq!(report.len(), 1);
        assert_eq!(report[0].path, "$.port");
    }

    #[test]
    fn additional_properties_false() {
        let schema = obj(vec![
            ("type", s("object")),
            (
                "properties",
                obj(vec![("a", obj(vec![("type", s("integer"))]))]),
            ),
            ("additionalProperties", Value::Bool(false)),
        ]);
        assert_eq!(errors("a: 1\n", &schema), 0);
        assert!(errors("a: 1\nb: 2\n", &schema) > 0);
    }

    #[test]
    fn anyof_combinator() {
        let schema = obj(vec![(
            "anyOf",
            Value::Sequence(vec![
                obj(vec![("type", s("string"))]),
                obj(vec![("type", s("integer"))]),
            ]),
        )]);
        assert_eq!(errors("7", &schema), 0); // integer branch
        assert_eq!(errors("hello", &schema), 0); // string branch
        assert!(errors("1.5", &schema) > 0); // a float matches neither
    }

    #[test]
    fn aliases_are_resolved_before_validation() {
        // The aliased value must validate as the integer it refers to, not null.
        let schema = obj(vec![
            ("type", s("object")),
            (
                "properties",
                obj(vec![("use", obj(vec![("type", s("integer"))]))]),
            ),
        ]);
        assert_eq!(errors("base: &a 7\nuse: *a\n", &schema), 0);
    }

    #[test]
    fn an_alias_bomb_is_refused_at_the_alias_that_crosses_the_budget() {
        // Nine aliases of the level before, nine levels deep: 9^9 nodes. Read
        // in place it would take minutes, so it is refused before validating.
        let mut source = format!("a0: &a0 [{}]\n", ["x"; 9].join(", "));
        for level in 1..9 {
            let aliases = vec![format!("*a{}", level - 1); 9].join(", ");
            source.push_str(&format!("a{level}: &a{level} [{aliases}]\n"));
        }
        source.push_str("top: *a8\n");

        let error = validate(&node(&source), &obj(vec![]))
            .err()
            .expect("an alias bomb");
        assert_eq!(
            error.message,
            "document expands to too many nodes (possible alias bomb)"
        );
        // The aliases of `a1` to `a6` repeat some six million nodes, and the
        // first `*a6` in `a7` five million more.
        assert_eq!((error.span.line, error.span.column), (7, 9));
    }

    #[test]
    fn merge_leftovers_validate_under_the_literal_merge_key() {
        // What does not merge stays under `<<`, as `loads()` keeps it.
        let schema = obj(vec![(
            "properties",
            obj(vec![(
                "m",
                obj(vec![(
                    "properties",
                    obj(vec![(
                        "<<",
                        obj(vec![("items", obj(vec![("type", s("integer"))]))]),
                    )]),
                )]),
            )]),
        )]);
        assert_eq!(errors("l: &l [1, {k: v}]\nm: {<<: *l}\n", &schema), 0);
        assert_eq!(errors("l: &l [x, {k: v}]\nm: {<<: *l}\n", &schema), 1);
    }

    #[test]
    fn merge_keys_are_applied_before_validation() {
        // A `<<` merge must be resolved so the validator checks the merged shape
        // `loads()` returns, not the literal `<<` key.
        let prod = obj(vec![(
            "properties",
            obj(vec![("port", obj(vec![("type", s("integer"))]))]),
        )]);
        let schema = obj(vec![
            ("type", s("object")),
            ("properties", obj(vec![("prod", prod)])),
        ]);
        // A violation carried in via the merge is caught.
        assert!(errors("d: &d\n  port: bad\nprod:\n  <<: *d\n", &schema) > 0);
        // An explicit key overrides the merged one (explicit wins).
        assert_eq!(
            errors("d: &d\n  port: bad\nprod:\n  <<: *d\n  port: 5\n", &schema),
            0
        );

        // `required` satisfied only through the merge is accepted, and the `<<`
        // key itself is not flagged as an additional property.
        let prod_req = obj(vec![
            ("required", Value::Sequence(vec![s("a")])),
            ("additionalProperties", Value::Bool(false)),
            (
                "properties",
                obj(vec![("a", obj(vec![("type", s("integer"))]))]),
            ),
        ]);
        let schema2 = obj(vec![("properties", obj(vec![("prod", prod_req)]))]);
        assert_eq!(errors("d: &d\n  a: 1\nprod:\n  <<: *d\n", &schema2), 0);
        // A quoted "<<" is a literal key, not a merge, so it stays and trips
        // additionalProperties: false.
        assert!(errors("prod:\n  \"<<\": 1\n", &schema2) > 0);
    }

    #[test]
    fn tuple_items_validate_positionally() {
        // `items` as an array checks element i against schema i (draft-07 tuple).
        let schema = obj(vec![
            ("type", s("array")),
            (
                "items",
                Value::Sequence(vec![
                    obj(vec![("type", s("integer"))]),
                    obj(vec![("type", s("string"))]),
                ]),
            ),
        ]);
        assert_eq!(errors("[1, two]\n", &schema), 0);
        assert!(errors("[one, two]\n", &schema) > 0); // first must be an integer

        // Extra items are allowed when `additionalItems` is absent.
        assert_eq!(errors("[1, two, 3]\n", &schema), 0);

        // `additionalItems: false` forbids elements past the tuple.
        let strict = obj(vec![
            ("type", s("array")),
            (
                "items",
                Value::Sequence(vec![obj(vec![("type", s("integer"))])]),
            ),
            ("additionalItems", Value::Bool(false)),
        ]);
        assert_eq!(errors("[1]\n", &strict), 0);
        assert!(errors("[1, 2]\n", &strict) > 0);
    }
}
