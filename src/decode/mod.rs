//! The fast decoder: YAML text to a [`Value`] tree per document, the path
//! behind `loads` and `loads_all`.
//!
//! The [decoder](decoder) reads the [parser](crate::parser)'s events one at a
//! time and builds values as it goes, with nothing buffered. The grammar and
//! the stream rules are the parser's; what is here is building the values and
//! the rules a load opts into. This module holds what that needs and what the
//! round-trip composer shares with it: the [`Value`] tree, the errors, scalar
//! resolution, the anchor table, the key rules, and merge keys.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

mod decoder;
pub(crate) mod key_signature;
pub(crate) mod merge;

pub(crate) use decoder::decode_collecting;

use crate::display::{shown, shown_path};
use crate::fallible::{self, OutOfMemory};
use crate::resolver::{ScalarKind, Schema};
use crate::scanner::{ScalarStyle, ScanError, ScanErrorKind, Span};
use key_signature::{KeySignature, SeenKeys};
use merge::is_merge_key;

/// Decode `input` under `schema`, with every opt-in check and diagnostic off
/// but the two named here: the documents only, for a test that has no use for
/// the warnings.
#[cfg(test)]
pub(crate) fn decode_with(
    input: &str,
    schema: Schema,
    duplicate_keys_error: bool,
    reject_complex_keys: bool,
) -> Result<Vec<Value<'_>>, DecodeError> {
    decode_collecting(
        input,
        schema,
        duplicate_keys_error,
        reject_complex_keys,
        false,
        false,
        WarnOptions::default(),
        HandledTags::None,
    )
    .map(|(documents, _)| documents)
}

/// Which non-fatal diagnostics the decoder should collect for the caller to log.
/// Each is off by default and has no effect on the returned values, only on the
/// accompanying warning list.
#[derive(Clone, Copy, Debug, Default)]
pub struct WarnOptions {
    /// Report each repeated mapping key (last value still wins).
    pub duplicate_keys: bool,
    /// Report each plain scalar whose type differs between YAML 1.1 and 1.2
    /// (the 1.1-only constructs a migration to 1.2 needs to find).
    pub yaml_1_1: bool,
}

/// A non-fatal diagnostic about something at `span`, for the caller to log.
#[derive(Debug)]
pub struct LoadWarning {
    /// What is there, as it reads before the location.
    subject: String,
    pub span: Span,
    /// What the load does about it, as it reads after the location.
    outcome: &'static str,
}

impl LoadWarning {
    /// The mapping key `name` repeats an earlier one.
    pub fn duplicate_key(name: &str, span: Span) -> Self {
        Self {
            subject: format!("duplicate mapping key '{name}'"),
            span,
            outcome: "; keeping the last value",
        }
    }

    /// The scalar `text` is of type `t11` in YAML 1.1 and `t12` in 1.2.
    pub fn yaml_11(text: &str, t11: &str, t12: &str, span: Span) -> Self {
        Self {
            subject: format!(
                "YAML 1.1 syntax '{}' resolves as {t11} in 1.1 but {t12} in 1.2",
                shown(text)
            ),
            span,
            outcome: "",
        }
    }

    /// The `logger` entry of a `secrets.yaml` has a value other than `debug`,
    /// the only one it takes. The value is deliberately not echoed: it is
    /// content from a secrets file, and logs may be less protected than that.
    pub fn secrets_logger(span: Span) -> Self {
        Self {
            subject: "secrets.yaml: 'logger: debug' expected, but a different value was found"
                .to_owned(),
            span,
            outcome: "",
        }
    }

    /// The whole message. `file` is the one the position is in, and the
    /// location reads as it does in an exception (`YAMLRocksError.__str__`).
    pub fn text(&self, file: Option<&Path>) -> String {
        let place = match file {
            Some(file) => format!("in \"{}\",", shown_path(file)),
            None => "at".to_owned(),
        };
        format!(
            "{} {place} line {}, column {}{}",
            self.subject,
            self.span.line + 1,
            self.span.column + 1,
            self.outcome
        )
    }
}

/// Whether a tag is an application-defined (custom) tag rather than one of the
/// YAML core-schema tags. The core tags are the secondary shorthand (`!!str`)
/// and the `tag:yaml.org,2002:` URIs; a local `!foo` tag or any other URI (such
/// as one a `%TAG` directive expands to) is application-defined.
pub fn is_custom_tag(tag: &str) -> bool {
    !(tag.starts_with("!!") || tag.starts_with("tag:yaml.org,2002:"))
}

/// Canonicalize a verbatim tag `!<uri>` to the bare `uri` it names, so a tag
/// handler or the passthrough `YAMLRocksTag` sees the resolved URI
/// (`tag:example.com,2020:foo`) rather than the `!<...>` wrapper. This matches
/// how a `%TAG`-shorthand tag is already expanded, so the two spellings of the
/// same tag reach the caller identically. Any non-verbatim tag is unchanged.
pub(crate) fn canonical_tag(tag: &str) -> &str {
    tag.strip_prefix("!<")
        .and_then(|inner| inner.strip_suffix('>'))
        .unwrap_or(tag)
}

/// The custom tags the caller turns into values of its own: through a tag
/// handler, a `tags` registry, or `OPT_PASSTHROUGH_TAG`. Any other custom tag
/// is transparent to structure, so its node reads as it would untagged.
///
/// Of the handled tags, only those a handler or the registry resolves can
/// become data, such as a mapping a merge takes in (see
/// [`HandledTags::resolves`]). Passthrough keeps the rest as `YAMLRocksTag`
/// objects.
///
/// A merge looks through a transparent tag, so `<<: !t {a: 1}` merges like
/// `<<: {a: 1}`, and so does the duplicate-key check, so `!t a` repeats `a`.
/// Both leave a handled tag alone: what that node is depends on what the
/// caller makes of it, which is not known until the value reaches Python.
#[derive(Clone, Copy, Default)]
pub enum HandledTags<'a> {
    /// No custom tag is handled; every one is transparent.
    #[default]
    None,
    /// Every custom tag, resolved by a tag handler.
    All,
    /// The tags a lookup names, such as a `tags` registry. It is asked only
    /// for a tag that turns up where the answer matters, so a load that meets
    /// none never pays for it.
    Some(&'a dyn TagLookup),
    /// Every custom tag, under passthrough: the tags `resolved` names (a
    /// `tags` registry) resolve, and the rest stay `YAMLRocksTag` objects.
    Passthrough { resolved: Option<&'a dyn TagLookup> },
}

impl HandledTags<'_> {
    /// Whether the caller handles the custom `tag`, rather than reading
    /// through it.
    pub fn handles(self, tag: &str) -> bool {
        match self {
            Self::None => false,
            Self::All | Self::Passthrough { .. } => true,
            Self::Some(lookup) => lookup.handles(canonical_tag(tag)),
        }
    }

    /// Whether a handler resolves the custom `tag`, so what its node becomes
    /// is up to that handler: a tag passthrough only wraps is handled, but
    /// never resolved.
    pub fn resolves(self, tag: &str) -> bool {
        match self {
            Self::None | Self::Passthrough { resolved: None } => false,
            Self::All => true,
            Self::Some(lookup)
            | Self::Passthrough {
                resolved: Some(lookup),
            } => lookup.handles(canonical_tag(tag)),
        }
    }

    /// Whether `tag` is a custom tag nothing handles, one to read through. A
    /// core tag (`!!str`) always counts: it decides what the node is.
    pub fn is_transparent(self, tag: &str) -> bool {
        is_custom_tag(tag) && !self.handles(tag)
    }
}

impl std::fmt::Debug for HandledTags<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::None => "None",
            Self::All => "All",
            Self::Some(_) => "Some(..)",
            Self::Passthrough { .. } => "Passthrough",
        })
    }
}

/// Answers whether the caller handles a custom tag, given in its canonical
/// spelling (see [`canonical_tag`]). The decoder reads with Python detached,
/// so a lookup that needs Python attaches for the answer itself.
pub trait TagLookup: Sync {
    /// Whether the caller handles `tag`.
    fn handles(&self, tag: &str) -> bool;
}

/// A set of tag names handles exactly the tags it holds.
impl TagLookup for HashSet<String> {
    fn handles(&self, tag: &str) -> bool {
        self.contains(tag)
    }
}

/// How far a value tree reaches: its node count, which bounds alias
/// expansion, and its height, which decides how a [`Shared`] node is copied
/// and dropped. Both count a shared node as everything it expands to.
#[derive(Clone, Copy, Debug)]
struct Extent {
    nodes: usize,
    height: usize,
}

impl Extent {
    /// The extent of no nodes at all, to add siblings to.
    const EMPTY: Self = Self {
        nodes: 0,
        height: 0,
    };

    /// The extent of two sibling trees together. Nested aliases can add up
    /// to more nodes than a `usize` holds, long after the node budget refused
    /// them, so the count saturates.
    fn and(self, other: Self) -> Self {
        Self {
            nodes: self.nodes.saturating_add(other.nodes),
            height: self.height.max(other.height),
        }
    }
}

/// Measure the [`Extent`] of a value tree. A shared node was measured when
/// its anchor bound, so the walk stops at one and takes its stored extent:
/// nested anchors cost one walk of the input in all, not one per level.
///
/// The tree is bounded by `MAX_DEPTH`, but a thread with a small stack could
/// still overflow at that depth, so each level grows the native stack on
/// demand (see [`crate::stack`]).
fn measure(value: &Value<'_>) -> Extent {
    crate::stack::guard(|| {
        let children = match value {
            Value::Shared(shared) => return shared.extent,
            Value::Sequence(items) => items.iter().map(measure).fold(Extent::EMPTY, Extent::and),
            Value::Mapping(pairs) => pairs
                .iter()
                .map(|(key, val)| measure(key).and(measure(val)))
                .fold(Extent::EMPTY, Extent::and),
            Value::Tagged(_, inner) => measure(inner),
            _ => Extent::EMPTY,
        };

        Extent {
            nodes: children.nodes.saturating_add(1),
            height: 1 + children.height,
        }
    })
}

/// The height up to which a [`Shared`] node is copied and dropped with the
/// derived, recursive `clone` and drop. That many levels fit easily in the
/// headroom the decoder's stack guard leaves, and a typical anchored block is
/// far shallower; a deeper node takes the stack-safe walks instead, which
/// are slower.
const RECURSIVE_HEIGHT: usize = 32;

/// An anchored node, shared between the tree it is written in, every alias to
/// it, and the decoder's anchor table.
///
/// Sharing keeps binding an anchor and expanding an alias O(1). Copying the
/// node into the table on every bind, and again on every alias, would cost a
/// full copy per level of nested anchors even with no alias anywhere, so a
/// 2 MB document could take gigabytes. The node budget still charges an alias
/// for every node it expands to (see
/// [`MAX_NODES`](crate::limits::MAX_NODES)), so sharing does not let an alias
/// bomb past it.
///
/// The sharing ends at the value tree: every alias still converts to a
/// Python object of its own.
#[derive(Debug)]
pub struct Shared<'input> {
    /// The anchored node. Never a shared node itself: an alias cannot carry
    /// an anchor.
    value: Value<'input>,
    extent: Extent,
    /// Whether the node holds a merge key marker, written in it or brought in
    /// by an alias. Only those need the merge post-pass; it leaves any other
    /// shared node shared.
    has_merge: bool,
}

impl<'input> Shared<'input> {
    /// Share `value`, measured once here. `has_merge` says whether it holds a
    /// merge key marker.
    fn new(value: Value<'input>, has_merge: bool) -> Self {
        Self {
            extent: measure(&value),
            value,
            has_merge,
        }
    }

    /// The anchored node.
    pub(crate) fn value(&self) -> &Value<'input> {
        &self.value
    }

    /// How many nodes the anchored node expands to, which an alias to it
    /// charges to the node budget.
    pub(crate) fn nodes(&self) -> usize {
        self.extent.nodes
    }

    /// Whether the node holds a merge key marker for the merge post-pass.
    pub(crate) fn has_merge(&self) -> bool {
        self.has_merge
    }

    /// The anchored node, once nothing else holds it.
    pub(crate) fn into_inner(self) -> Value<'input> {
        self.value
    }

    /// The anchored node as a value of its own: moved out when nothing else
    /// holds it, copied otherwise. A copy shares the shared nodes inside it.
    pub(crate) fn into_value(shared: Arc<Self>) -> Value<'input> {
        match Arc::try_unwrap(shared) {
            Ok(shared) => shared.value,
            Err(shared) if shared.extent.height <= RECURSIVE_HEIGHT => shared.value.clone(),
            Err(shared) => crate::stack::clone_value_tree(&shared.value),
        }
    }

    /// Let go of one hold on `shared`. The last one drops the node, with the
    /// stack-safe walk when it is deep.
    fn release(shared: Arc<Self>) {
        if shared.extent.height <= RECURSIVE_HEIGHT {
            drop(shared);
        } else {
            crate::stack::drop_value_tree(Value::Shared(shared));
        }
    }
}

/// The anchors of the document being decoded, each bound to its [`Shared`]
/// node, so an alias is an O(1) budget check and an O(1) reference instead of
/// a walk and a copy of the subtree.
///
/// An anchored node can be as deep as `MAX_DEPTH`, and the derived drop of a
/// [`Value`] recurses once per level with no stack check. The table holds the
/// last reference to a node when the tree around it was let go of on an
/// error, so a deep node leaves the table (when its anchor is redefined, at
/// the end of a document, and with the decoder itself) through
/// [`drop_value_tree`](crate::stack::drop_value_tree).
#[derive(Default)]
pub(crate) struct Anchors<'input> {
    table: HashMap<String, Arc<Shared<'input>>>,
}

impl<'input> Anchors<'input> {
    /// Bind `name` to `value`, replacing an earlier anchor of the same name,
    /// and hand back the shared node that takes the place of `value` in the
    /// tree. `has_merge` says whether `value` holds a merge key marker.
    pub(crate) fn bind(
        &mut self,
        name: String,
        value: Value<'input>,
        has_merge: bool,
    ) -> Value<'input> {
        let shared = Arc::new(Shared::new(value, has_merge));

        if let Some(replaced) = self.table.insert(name, Arc::clone(&shared)) {
            Shared::release(replaced);
        }
        Value::Shared(shared)
    }

    /// The node bound to `name`, or `None` when no such anchor is bound.
    pub(crate) fn get(&self, name: &str) -> Option<&Arc<Shared<'input>>> {
        self.table.get(name)
    }

    /// Forget every anchor, at the end of a document.
    pub(crate) fn clear(&mut self) {
        // Most documents have no anchors; skip setting up the drain for them.
        if self.table.is_empty() {
            return;
        }

        for (_, shared) in self.table.drain() {
            Shared::release(shared);
        }
    }
}

impl Drop for Anchors<'_> {
    fn drop(&mut self) {
        self.clear();
    }
}

/// A decoded YAML value.
///
/// String scalars hold a [`Cow`] that borrows directly from the input on the
/// fast path (single-line plain scalars) and is owned only when the scanner had
/// to transform the text. Values built from Python objects (the `dumps` path)
/// borrow their strings from the Python `str` objects, which an `ObjectArena`
/// keeps alive.
///
/// Two values are equal when they hold the same data: a [`Value::Shared`]
/// node equals the node it shares.
#[derive(Debug, Clone)]
pub enum Value<'input> {
    Null,
    Bool(bool),
    Int(i64),
    /// An integer too large to fit in `i64`, carried as its literal text:
    /// decimal, or hex, octal or binary as written (see
    /// [`crate::resolver::bigint`]). Python and YAML integers are both
    /// arbitrary precision.
    BigInt(Cow<'input, str>),
    Float(f64),
    String(Cow<'input, str>),
    /// A PyYAML-style date/datetime, produced only on the fast path when
    /// timestamp resolution is enabled (`OPT_TIMESTAMPS` or `OPT_PYYAML_COMPAT`).
    Timestamp(crate::resolver::timestamp::Timestamp),
    /// The finished text of a Python `date`/`datetime`, for a `dumps` whose
    /// readers tell a plain one from a string. It is written plain, where a
    /// [`Value::String`] of the same text is quoted. Only `dumps` makes one;
    /// anywhere else it counts as that string.
    PlainTimestamp(Cow<'input, str>),
    Sequence(Vec<Value<'input>>),
    Mapping(Vec<(Value<'input>, Value<'input>)>),
    Tagged(String, Box<TaggedNode<'input>>),
    /// An anchored node, and every alias to it, in a decoded tree (see
    /// [`Shared`]). Only the decoder makes one: a tree built from Python
    /// objects never holds one.
    Shared(Arc<Shared<'input>>),
}

/// The node a custom tag is on.
#[derive(Debug, Clone)]
pub struct TaggedNode<'input> {
    /// The node itself, without its tag.
    pub value: Value<'input>,
    /// Where the node starts, at its anchor or tag, to place an error its tag
    /// handler raises. `None` for one that was not read from a document.
    pub start: Option<Span>,
}

impl<'input> std::ops::Deref for TaggedNode<'input> {
    type Target = Value<'input>;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl std::ops::DerefMut for TaggedNode<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

impl<'input> Value<'input> {
    /// `value` under the custom tag `tag`, with no place in a document.
    pub fn tagged(tag: String, value: Self) -> Self {
        Self::Tagged(tag, Box::new(TaggedNode { value, start: None }))
    }

    /// The node this value stands for: the node a [`Value::Shared`] shares,
    /// and any other value itself. Code that reads a decoded tree looks
    /// through a shared node with this before it matches on the value.
    #[inline]
    pub(crate) fn resolved(&self) -> &Self {
        match self {
            Value::Shared(shared) => shared.value(),
            value => value,
        }
    }

    /// Turn a [`Value::Shared`] into the node it shares, to change it in
    /// place: moved out when nothing else holds it, copied otherwise (see
    /// [`Shared::into_value`]). Any other value is left as it is.
    pub(crate) fn unshare(&mut self) {
        if let Value::Shared(_) = self {
            let Value::Shared(shared) = std::mem::replace(self, Value::Null) else {
                unreachable!("checked to be shared above");
            };
            *self = Shared::into_value(shared);
        }
    }
}

impl PartialEq for Value<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self.resolved(), other.resolved()) {
            (Value::Null, Value::Null) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::BigInt(a), Value::BigInt(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => a == b,
            (Value::String(a), Value::String(b)) => a == b,
            (Value::Timestamp(a), Value::Timestamp(b)) => a == b,
            (Value::PlainTimestamp(a), Value::PlainTimestamp(b)) => a == b,
            (Value::Sequence(a), Value::Sequence(b)) => a == b,
            (Value::Mapping(a), Value::Mapping(b)) => a == b,
            (Value::Tagged(tag_a, a), Value::Tagged(tag_b, b)) => {
                tag_a == tag_b && a.value == b.value
            }
            _ => false,
        }
    }
}

/// What kind of decode failure occurred, so the FFI layer can raise a precise
/// Python exception (a duplicate key versus a generic syntax error).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DecodeErrorKind {
    /// Malformed YAML: the catch-all for scanner/parser/resolver failures.
    #[default]
    Parse,
    /// A duplicate mapping key while `OPT_DUPLICATE_KEYS_ERROR` is set.
    DuplicateKey,
    /// A collection (mapping or sequence) used as a mapping key while
    /// `OPT_REJECT_COMPLEX_KEYS` is set. Such a key is valid YAML and is
    /// converted to a hashable Python value by default; this kind is produced
    /// only when the caller opts into rejecting it instead.
    ComplexKey,
    /// A second document in a single-document load (`OPT_PYYAML_COMPAT`). It
    /// surfaces as a plain parse error; the separate kind only lets a caller
    /// that runs the decoder purely as this check tell it apart from the rest.
    ExtraDocument,
    /// There was no memory left to decode into. Has no message or position.
    OutOfMemory,
}

/// The error for a second document in a single-document load. It mirrors
/// PyYAML's wording, so code ported from `safe_load` keeps recognizing it.
const EXTRA_DOCUMENT_MESSAGE: &str =
    "expected a single document in the stream, but found another document";

/// Whether `input` has a line starting with a document marker (`---` or
/// `...`). Every document after the first is introduced by one, so without such
/// a line the stream holds at most one document. A cheap pre-check that lets a
/// caller skip a full decode for the common markerless config. A lone `\r` is a
/// line break too (the scanner treats it as one), so lines split on both.
pub fn has_document_marker(input: &str) -> bool {
    input
        .split(['\n', '\r'])
        .any(|line| line.starts_with("---") || line.starts_with("..."))
}

/// Error during decoding.
#[derive(Debug, Clone)]
pub struct DecodeError {
    pub kind: DecodeErrorKind,
    pub message: String,
    pub span: Span,
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} at line {}, column {}",
            self.message,
            self.span.line + 1,
            self.span.column + 1
        )
    }
}

impl std::error::Error for DecodeError {}

/// A scanner, parser or stream-rule error is malformed YAML, unless there was
/// no memory left to read it.
impl From<ScanError> for DecodeError {
    fn from(error: ScanError) -> Self {
        Self {
            kind: match error.kind {
                ScanErrorKind::Syntax => DecodeErrorKind::Parse,
                ScanErrorKind::OutOfMemory => DecodeErrorKind::OutOfMemory,
            },
            message: error.message,
            span: error.span,
        }
    }
}

impl From<OutOfMemory> for DecodeError {
    fn from(error: OutOfMemory) -> Self {
        ScanError::from(error).into()
    }
}

/// What a document whose aliases expand past [`MAX_NODES`](crate::limits::MAX_NODES) raises.
pub(crate) const TOO_MANY_NODES: &str = "document expands to too many nodes (possible alias bomb)";

/// The error for a stream whose aliases expand past [`MAX_NODES`](crate::limits::MAX_NODES).
pub(crate) fn too_many_nodes(span: Span) -> DecodeError {
    DecodeError {
        kind: DecodeErrorKind::Parse,
        message: TOO_MANY_NODES.to_owned(),
        span,
    }
}

/// The error for a collection used as a mapping key under
/// `OPT_REJECT_COMPLEX_KEYS`. `collection` names it: "a mapping" or "a
/// sequence".
pub(crate) fn complex_key(collection: &str, span: Span) -> DecodeError {
    DecodeError {
        kind: DecodeErrorKind::ComplexKey,
        message: format!("complex mapping key ({collection} used as a key)"),
        span,
    }
}

/// The error for an alias whose anchor is not defined (yet) in its document.
fn unknown_alias(name: &str, span: Span) -> DecodeError {
    DecodeError {
        kind: DecodeErrorKind::Parse,
        message: format!("unknown alias: *{}", shown(name)),
        span,
    }
}

/// The error for a second document in a single-document load, at `span`,
/// where that document starts.
fn extra_document(span: Span) -> DecodeError {
    DecodeError {
        kind: DecodeErrorKind::ExtraDocument,
        message: EXTRA_DOCUMENT_MESSAGE.to_owned(),
        span,
    }
}

/// The value of an empty node with a `tag` (`foo: !!str,`, `!!str : bar`): an
/// empty scalar under that tag, so `!!str` yields "" and the others null.
/// `saw_merge` is set when the tag is `!!merge`.
fn tagged_empty_node(schema: Schema, tag: &str, saw_merge: &mut bool) -> Value<'static> {
    let resolved = match schema.classify("", ScalarStyle::Plain, Some(tag)) {
        ScalarKind::Null => Value::Null,
        ScalarKind::Bool(b) => Value::Bool(b),
        ScalarKind::Int(i) => Value::Int(i),
        // Unreachable for the empty value, but kept for exhaustiveness.
        ScalarKind::BigInt => Value::String(Cow::Borrowed("")),
        ScalarKind::Float(f) => Value::Float(f),
        ScalarKind::Str => Value::String(Cow::Borrowed("")),
        // An empty node tagged `!!merge` is a merge marker, so record it for
        // the merge post-pass just like the plain `<<`.
        ScalarKind::Merge => {
            *saw_merge = true;
            merge::merge_key_marker()
        }
    };
    with_custom_tag(Some(tag), resolved)
}

/// The diagnostic for a scalar whose type differs between YAML 1.1 and 1.2,
/// if `text` is one, for a migration to find.
fn yaml_11_warning(
    schema: Schema,
    text: &str,
    style: ScalarStyle,
    tag: Option<&str>,
    span: Span,
) -> Option<LoadWarning> {
    let (t11, t12) = crate::resolver::yaml_11_divergence(schema, text, style, tag)?;
    Some(LoadWarning::yaml_11(text, t11, t12, span))
}

/// Resolve a scalar's text, written in `style` under the expanded `tag`, to
/// its value. The text moves into the value instead of being copied. A plain,
/// untagged string becomes a date or datetime when `resolve_timestamps` is
/// on, and `saw_merge` is set when the scalar is a merge key.
fn resolve_scalar<'input>(
    schema: Schema,
    resolve_timestamps: bool,
    text: Cow<'input, str>,
    style: ScalarStyle,
    tag: Option<&str>,
    saw_merge: &mut bool,
) -> Value<'input> {
    let value = match schema.classify(&text, style, tag) {
        ScalarKind::Null => Value::Null,
        ScalarKind::Bool(b) => Value::Bool(b),
        ScalarKind::Int(i) => Value::Int(i),
        // A big integer keeps its radix (see `resolver::bigint`), so the text
        // moves in as is unless a sign, separators or a C-style octal need
        // rewriting into the literal form.
        ScalarKind::BigInt => match crate::resolver::bigint::normalized(&text) {
            Some(literal) => Value::BigInt(Cow::Owned(literal)),
            None => Value::BigInt(text),
        },
        ScalarKind::Float(f) => Value::Float(f),
        // A plain, untagged string resolves to a date/datetime when timestamp
        // resolution is on (PyYAML compat, or the explicit opt-in). A quoted
        // scalar or a tagged one keeps its string form, matching PyYAML
        // (quoting means "explicitly a string").
        ScalarKind::Str if resolve_timestamps && style == ScalarStyle::Plain && tag.is_none() => {
            match crate::resolver::timestamp::parse(&text) {
                Some(ts) => Value::Timestamp(ts),
                None => Value::String(text),
            }
        }
        ScalarKind::Str => Value::String(text),
        ScalarKind::Merge => {
            *saw_merge = true;
            merge::merge_key_marker()
        }
    };

    // Preserve custom (application) tags so the FFI layer can apply a tag
    // handler or pass them through as `YAMLRocksTag` objects.
    with_custom_tag(tag, value)
}

/// Wrap a value in its tag when the tag is a custom (application) one. A
/// core-schema tag has already done its work (or, on a collection, has none
/// to do), so the value stays bare.
fn with_custom_tag<'input>(tag: Option<&str>, value: Value<'input>) -> Value<'input> {
    match tag {
        Some(tag) if is_custom_tag(tag) => Value::tagged(tag.to_owned(), value),
        _ => value,
    }
}

/// The rules a decoder holds each mapping key to on top of the grammar: the
/// opt-in duplicate-key and complex-key checks.
#[derive(Clone, Copy, Default)]
struct KeyRules {
    /// How the document's scalars read, which a repeated key's message quotes
    /// its strings by: a bare `y` reads back as a bool under 1.1, and a bare
    /// `2024-01-15` as a date when timestamps resolve.
    reading: crate::key_text::Reading,
    /// Reject a mapping that repeats a key, rather than keeping the last value.
    duplicate_keys_error: bool,
    /// Collect a non-fatal diagnostic for each repeated key (last value still
    /// wins), for the caller to log. Mutually meaningful only when
    /// `duplicate_keys_error` is off.
    duplicate_keys_warn: bool,
    /// Reject a collection (mapping or sequence) used as a mapping key, rather
    /// than converting it to a hashable Python value (`OPT_REJECT_COMPLEX_KEYS`).
    reject_complex_keys: bool,
}

impl KeyRules {
    /// Whether keys are checked for duplicates, in either reporting mode.
    pub(super) fn checks_duplicates(self) -> bool {
        self.duplicate_keys_error || self.duplicate_keys_warn
    }

    /// If duplicate-key checking is enabled, error when `key` was already seen
    /// in this mapping, or in warn mode add a diagnostic to `warnings`. The
    /// decoder signed `key` as it decoded it (see [`KeySigning`]), and `seen`
    /// holds the signature of every prior key, so membership is O(1) (a linear
    /// scan made a large mapping quadratic). The merge key `<<` is exempt:
    /// repeating it is how multiple mappings are merged.
    fn check_duplicate_key(
        self,
        seen: &mut SeenKeys,
        key: &Value<'_>,
        signature: KeySignature,
        span: Span,
        warnings: &mut Vec<LoadWarning>,
    ) -> Result<(), DecodeError> {
        if is_merge_key(key) {
            return Ok(());
        }
        // `insert` returns true when the key is new; a false means a duplicate.
        // The signature follows Python equality, so `1`/`1.0`/`True` collide the
        // way they will once the mapping is a `dict`.
        if fallible::insert_item(seen, signature)? {
            return Ok(());
        }
        let name = crate::key_text::value_key_text(key, self.reading);
        if self.duplicate_keys_error {
            return Err(DecodeError {
                kind: DecodeErrorKind::DuplicateKey,
                message: format!("duplicate mapping key: {name}"),
                span,
            });
        }
        // Warn mode: keep last-wins but record a diagnostic for the caller to log.
        warnings.push(LoadWarning::duplicate_key(&name, span));
        Ok(())
    }

    /// When `OPT_REJECT_COMPLEX_KEYS` is set, reject a collection (mapping or
    /// sequence) used as a mapping key with a located [`DecodeErrorKind::ComplexKey`]
    /// error, instead of letting the FFI layer convert it to a hashable Python
    /// value. A complex key is valid YAML (so this is off by default), but a
    /// consumer whose data model is scalar-keyed (such as a config loader) can opt
    /// in to catch it early, with a precise location, and render its own message.
    /// The most common trigger is an unquoted whole-value template like
    /// `key: {{ x }}`, which YAML reads as a mapping-with-a-mapping-key.
    ///
    /// The check looks through a custom tag: a tag is transparent to
    /// structure, so `? !t [a]` is a sequence key, whatever a tag handler
    /// later turns it into.
    ///
    /// A rejected pair is released here, as it can be as deep as the nesting
    /// cap and the caller's `?` would drop it recursively.
    fn reject_complex_key<'input>(
        self,
        key: &mut Value<'input>,
        value: &mut Value<'input>,
        span: Span,
    ) -> Result<(), DecodeError> {
        if !self.reject_complex_keys {
            return Ok(());
        }

        // A node carries at most one tag, so looking through one is enough.
        let node = match key.resolved() {
            Value::Tagged(_, inner) => inner.resolved(),
            node => node,
        };
        let kind = match node {
            Value::Mapping(_) => "a mapping",
            Value::Sequence(_) => "a sequence",
            _ => return Ok(()),
        };
        crate::stack::release_on_error(Err(complex_key(kind, span)), [key, value])
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_with, has_document_marker, DecodeError, DecodeErrorKind, Value};
    use crate::resolver::Schema;

    fn decode(input: &str) -> Vec<Value<'_>> {
        decode_with(input, Schema::Yaml12, false, false).expect("valid YAML")
    }

    fn s(text: &str) -> Value<'static> {
        Value::String(text.to_owned().into())
    }

    #[test]
    fn scalars() {
        assert_eq!(decode("42"), vec![Value::Int(42)]);
        assert_eq!(decode("true"), vec![Value::Bool(true)]);
        assert_eq!(decode("~"), vec![Value::Null]);
        assert_eq!(decode("hello"), vec![s("hello")]);
    }

    #[test]
    fn sequence_and_mapping() {
        assert_eq!(
            decode("- 1\n- 2\n"),
            vec![Value::Sequence(vec![Value::Int(1), Value::Int(2)])]
        );
        assert_eq!(
            decode("a: 1\nb: two\n"),
            vec![Value::Mapping(vec![
                (s("a"), Value::Int(1)),
                (s("b"), s("two"))
            ])]
        );
    }

    #[test]
    fn multiple_documents() {
        assert_eq!(decode("---\na: 1\n---\nb: 2\n").len(), 2);
    }

    #[test]
    fn empty_indentless_entry_before_an_empty_key_is_null() {
        // The empty key `: v` has no `Key` token, so the bare `-` dedents
        // straight to its `Value`. The entry is still a null of its own.
        assert_eq!(
            decode("k:\n- a\n-\n: v\n"),
            vec![Value::Mapping(vec![
                (s("k"), Value::Sequence(vec![s("a"), Value::Null])),
                (Value::Null, s("v")),
            ])]
        );
        assert_eq!(
            decode("k:\n-\n: v\n"),
            vec![Value::Mapping(vec![
                (s("k"), Value::Sequence(vec![Value::Null])),
                (Value::Null, s("v")),
            ])]
        );
    }

    #[test]
    fn sequence_value_at_mapping_key_indent() {
        // A block sequence value indented level with the mapping key shares the
        // mapping's block level; the following sibling entry must still parse as
        // a new sequence item, not be mis-read as a key. Regression pin for the
        // implicit-sequence BlockEnd handling.
        let out = decode("items:\n  - k:\n    - a\n    - b\n  - k2: v\n");
        let Value::Mapping(top) = &out[0] else {
            panic!("expected a mapping");
        };
        let Value::Sequence(items) = &top[0].1 else {
            panic!("expected a sequence");
        };
        assert_eq!(items.len(), 2, "both sibling entries are items");
        assert_eq!(
            items[0],
            Value::Mapping(vec![(s("k"), Value::Sequence(vec![s("a"), s("b")]))])
        );
        assert_eq!(items[1], Value::Mapping(vec![(s("k2"), s("v"))]));
    }

    #[test]
    fn tag_on_sequence_at_key_indent_is_kept() {
        // A custom tag before a sequence written at its key's own column
        // (CloudFormation style `!Sub` over a list) must wrap the sequence,
        // exactly like the indented spelling does.
        let tagged =
            |tag: &str| Value::tagged(tag.to_owned(), Value::Sequence(vec![s("a"), s("b")]));
        for (indentless, indented) in [
            ("k: !t\n- a\n- b\n", "k: !t\n  - a\n  - b\n"),
            ("k: !t &x\n- a\n- b\n", "k: !t &x\n  - a\n  - b\n"),
            ("k: &x !t\n- a\n- b\n", "k: &x !t\n  - a\n  - b\n"),
            ("k: !t # c\n\n- a\n- b\n", "k: !t # c\n\n  - a\n  - b\n"),
        ] {
            assert_eq!(decode(indentless), decode(indented), "{indentless:?}");
            assert_eq!(
                decode(indentless),
                vec![Value::Mapping(vec![(s("k"), tagged("!t"))])],
                "{indentless:?}"
            );
        }

        // The anchor binds the tagged sequence, so an alias repeats the tag.
        assert_eq!(
            decode("k: !t &x\n- a\n- b\nj: *x\n"),
            vec![Value::Mapping(vec![
                (s("k"), tagged("!t")),
                (s("j"), tagged("!t")),
            ])]
        );

        // A core-schema tag is applied, not wrapped, on either spelling.
        assert_eq!(decode("k: !!seq\n- a\n"), decode("k: !!seq\n  - a\n"));
    }

    #[test]
    fn duplicate_keys_warn_collects_without_erroring() {
        // Warn mode keeps last-wins and records a diagnostic per repeat.
        let warn = super::WarnOptions {
            duplicate_keys: true,
            ..Default::default()
        };
        let (documents, warnings) = super::decode_collecting(
            "a: 1\nb: 2\na: 3\n",
            Schema::Yaml12,
            false,
            false,
            false,
            false,
            warn,
            super::HandledTags::None,
        )
        .unwrap();
        assert_eq!(
            documents[0],
            Value::Mapping(vec![
                (s("a"), Value::Int(1)),
                (s("b"), Value::Int(2)),
                (s("a"), Value::Int(3)),
            ])
        );
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].text(None).contains("duplicate mapping key 'a'"),
            "{warnings:?}"
        );
    }

    /// Decode `input` as a single-document load, the way `OPT_PYYAML_COMPAT`
    /// does.
    fn decode_single(input: &str) -> Result<Vec<Value<'_>>, DecodeError> {
        super::decode_collecting(
            input,
            Schema::Yaml12,
            false,
            false,
            false,
            true,
            super::WarnOptions::default(),
            super::HandledTags::None,
        )
        .map(|(documents, _)| documents)
    }

    #[test]
    fn single_document_rejects_a_second_document_at_its_marker() {
        // The error points at what opens the second document: its `---`, the
        // directive in front of it, or a bare document's content after `...`.
        for (input, line, column) in [
            ("a: 1\n---\nb: 2\n", 1, 0),
            ("a: 1\n---\n", 1, 0),
            ("a\n...\n%YAML 1.2\n---\nb\n", 2, 0),
            ("a\n...\nb\n", 2, 0),
        ] {
            let err = decode_single(input).unwrap_err();
            assert_eq!(err.kind, DecodeErrorKind::ExtraDocument, "{input:?}");
            assert_eq!(
                (err.span.line, err.span.column),
                (line, column),
                "{input:?}"
            );
        }
    }

    #[test]
    fn single_document_reports_the_extra_document_before_errors_inside_it() {
        // A scan error (unclosed flow, unterminated quote) or a decode error
        // (unknown alias) inside the second document must not hide it.
        for (input, line) in [
            ("a: 1\n---\n[unterminated\n", 1),
            ("a: 1\n---\nb: 'x\n", 1),
            ("a: 1\n--- 'x\n", 1),
            ("a\n...\n*missing\n", 2),
        ] {
            let err = decode_single(input).unwrap_err();
            assert_eq!(err.kind, DecodeErrorKind::ExtraDocument, "{input:?}");
            assert_eq!(err.span.line, line, "{input:?}");
        }

        // A scan error inside the first document is still reported as itself.
        let err = decode_single("a: 'x\n---\nb\n").unwrap_err();
        assert_eq!(err.kind, DecodeErrorKind::Parse);
    }

    #[test]
    fn single_document_accepts_one_document() {
        for input in [
            "",
            "a: 1\n",
            "---\na: 1\n",
            "a: 1\n...\n",
            "a\n...\n# done\n",
        ] {
            assert!(decode_single(input).is_ok(), "{input:?}");
        }
    }

    #[test]
    fn document_marker_precheck() {
        assert!(has_document_marker("a: 1\n---\nb: 2\n"));
        assert!(has_document_marker("a: 1\n...\n"));
        assert!(has_document_marker("a: 1\r---\rb: 2\r"));
        // A marker must start its line; indented or embedded dashes are content.
        assert!(!has_document_marker("a: 1\nb: ---\n  --- c\n"));
    }

    #[test]
    fn no_duplicate_warnings_without_the_flag() {
        let (_, warnings) = super::decode_collecting(
            "a: 1\na: 2\n",
            Schema::Yaml12,
            false,
            false,
            false,
            false,
            super::WarnOptions::default(),
            super::HandledTags::None,
        )
        .unwrap();
        assert!(warnings.is_empty());
    }

    #[test]
    fn yaml_11_warn_flags_one_one_only_syntax() {
        // Read as 1.1; flag the scalars 1.2 would type differently.
        let warn = super::WarnOptions {
            yaml_1_1: true,
            ..Default::default()
        };
        let (documents, warnings) = super::decode_collecting(
            "a: yes\nb: 0777\nc: 42\nd: hello\n",
            Schema::Yaml11,
            false,
            false,
            false,
            false,
            warn,
            super::HandledTags::None,
        )
        .unwrap();
        assert_eq!(
            documents[0],
            Value::Mapping(vec![
                (s("a"), Value::Bool(true)),
                (s("b"), Value::Int(511)),
                (s("c"), Value::Int(42)),
                (s("d"), s("hello")),
            ])
        );
        // Only `yes` and `0777` diverge from 1.2; `42` and `hello` agree.
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        let texts: Vec<_> = warnings.iter().map(|warning| warning.text(None)).collect();
        assert!(texts[0].contains("'yes'") && texts[0].contains("bool in 1.1"));
        assert!(texts[1].contains("'0777'") && texts[1].contains("int in 1.1"));
    }

    #[test]
    fn merge_keys_are_resolved() {
        let out = decode("base: &b\n  x: 1\nuse:\n  <<: *b\n  y: 2\n");
        let Value::Mapping(top) = &out[0] else {
            panic!("expected a mapping");
        };
        let used = &top.iter().find(|(k, _)| *k == s("use")).unwrap().1;
        let Value::Mapping(inner) = used else {
            panic!("expected a mapping");
        };
        assert!(inner.iter().any(|(k, _)| *k == s("x")), "merged key x");
        assert!(inner.iter().any(|(k, _)| *k == s("y")), "own key y");
    }

    #[test]
    fn yaml_11_mode_changes_boolean_resolution() {
        assert_eq!(
            decode_with("v: yes\n", Schema::Yaml11, false, false).unwrap(),
            vec![Value::Mapping(vec![(s("v"), Value::Bool(true))])]
        );
        // The default (1.2) keeps `yes` a string.
        assert_eq!(
            decode("v: yes\n"),
            vec![Value::Mapping(vec![(s("v"), s("yes"))])]
        );
    }

    #[test]
    fn duplicate_key_under_flag_is_its_own_kind() {
        let err = decode_with("a: 1\na: 2\n", Schema::Yaml12, true, false).unwrap_err();
        assert_eq!(err.kind, DecodeErrorKind::DuplicateKey);
        // Without the flag, duplicates are tolerated (no error).
        assert!(decode_with("a: 1\na: 2\n", Schema::Yaml12, false, false).is_ok());
    }

    #[test]
    fn syntax_error_is_a_parse_kind_with_a_message() {
        let err = decode_with("a: 'unterminated", Schema::Yaml12, false, false).unwrap_err();
        assert_eq!(err.kind, DecodeErrorKind::Parse);
        assert!(!err.message.is_empty());
    }

    #[test]
    fn block_mapping_entry_without_colon_is_rejected() {
        // Spans are zero-based: each of these points at the start of line 2.
        for (src, line, column) in [
            ("a: 1\n{{ if .X }}\nb: 2\n", 1, 0),
            ("a: 1\n[x]\n", 1, 0),
            ("a: 1\n!!keep: |+\n x\n", 1, 0),
            ("a: 1\n|\n x\n: v\n", 1, 0),
            ("a: &x 1\n*x\n", 1, 0),
            ("? a\nb\n", 1, 0),
            ("x:\n  a: 1\n  [b]\n", 2, 2),
            // A `:` that closes no real key: `*a ?` is two nodes, and in `{}::`
            // the second `:` is no node at all (PyYAML rejects both).
            (": &a\n*a ?:\n", 1, 3),
            ("{}::\n", 0, 2),
        ] {
            let err = decode_with(src, Schema::Yaml12, false, false).unwrap_err();
            assert_eq!(err.kind, DecodeErrorKind::Parse, "{src:?}");
            assert_eq!(err.message, "expected ':' after mapping key", "{src:?}");
            assert_eq!((err.span.line, err.span.column), (line, column), "{src:?}");
        }
    }

    #[test]
    fn empty_and_flow_keys_without_colon_still_load() {
        let null = Value::Null;
        assert_eq!(
            decode("a: 1\n: v\n"),
            vec![Value::Mapping(vec![
                (s("a"), Value::Int(1)),
                (null.clone(), s("v"))
            ])]
        );
        assert_eq!(
            decode("{a, b}\n"),
            vec![Value::Mapping(vec![(s("a"), null.clone()), (s("b"), null)])]
        );
    }

    #[test]
    fn indentless_sequence_as_explicit_key() {
        // Test-suite case 6PBE: both sequences sit at the indent of `?` and `:`.
        let seq = |items: &[&str]| Value::Sequence(items.iter().map(|item| s(item)).collect());
        assert_eq!(
            decode("---\n?\n- a\n- b\n:\n- c\n- d\n"),
            vec![Value::Mapping(vec![(seq(&["a", "b"]), seq(&["c", "d"]))])]
        );
    }

    #[test]
    fn deep_nesting_is_bounded_not_a_stack_overflow() {
        let err = decode_with(&"[".repeat(5000), Schema::Yaml12, false, false).unwrap_err();
        assert_eq!(err.kind, DecodeErrorKind::Parse);
    }

    /// Decode streams that anchor a value nested to the depth cap, on a
    /// thread with a 128 KiB stack (musl's default), and check each decodes
    /// or fails as it should instead of overflowing the stack. Such an anchor
    /// is shared between the tree, its aliases and the anchor table, and
    /// whichever lets go of it last drops it: the tree, the anchor table, a
    /// collection cut short by an error, or the merge post-pass, which also
    /// copies one that holds a merge key. Every one of those steps is covered.
    /// So is
    /// every error that leaves a deep key or value in the decoder's hands: a
    /// value that fails, a refused key, and the single-document probe.
    #[test]
    fn deep_anchors_decode_on_a_small_stack() {
        let deep = format!("{}{}", "[".repeat(997), "]".repeat(997));
        let block = (1..998).fold(String::new(), |block, level| {
            block + &"  ".repeat(level) + "k:\n"
        });
        // Two levels shallower, to sit inside a mapping inside the anchor.
        let nested = format!("{}{}", "[".repeat(995), "]".repeat(995));
        let plain = [
            (format!("a: &x {deep}\nb: *x\n"), true),
            (format!("a: &x {deep}\nb: *x\nc: *x\n"), true),
            (format!("a: &x {deep}\nb: 1\n"), true),
            (format!("a: &x {deep}\nb: &x 1\nc: *x\n"), true),
            (format!("a: &x !t {deep}\nb: *x\n"), true),
            (format!("a: &x {deep}\n? *x\n: 1\n"), true),
            (format!("a: &x\n{block}b: *x\n"), true),
            (format!("--- &x {deep}\n--- &y {deep}\n--- 1\n"), true),
            (format!("--- &x {deep}\n--- &y {deep}\n--- *y\n"), false),
            (format!("a: &x {deep}\nb: *x\nc: *missing\n"), false),
            (format!("- &x {deep}\n- [*x, *missing]\n"), false),
            (
                format!("b: &b {{k: {nested}}}\nm: {{<<: *b, k: 1}}\n"),
                true,
            ),
            (
                format!("b: &b {{k: {nested}}}\nm: {{k: 1, <<: *b}}\n"),
                true,
            ),
            (
                format!("b: &b {{k: {nested}, k: 1}}\nm: {{<<: *b}}\n"),
                true,
            ),
            (format!("b: &b {{? {nested} : 1}}\nm: {{<<: *b}}\n"), true),
            (format!("b: &b [{nested}]\nm: {{<<: *b}}\n"), true),
            // A deep anchor holding a merge key, which the merge post-pass
            // copies for each alias, and deep anchors inside one another.
            (
                format!("b: &b {{<<: {{z: 1}}, k: {nested}}}\nm: *b\nn: *b\n"),
                true,
            ),
            (format!("a: &x [&y [{nested}]]\nb: *y\nc: *x\n"), true),
            (
                format!("a: &x [&y [{nested}]]\nb: *y\nc: *missing\n"),
                false,
            ),
            // An explicit key overriding a merged one, and a merge source that
            // repeats a key, each leave a deep key unused.
            (
                format!("b: &b {{? {nested} : 1}}\nm: {{<<: *b, ? {nested} : 2}}\n"),
                true,
            ),
            (
                format!("b: &b {{? {nested} : 1, ? {nested} : 2}}\nm: {{<<: *b}}\n"),
                true,
            ),
            // A key held while its value fails to decode.
            (format!("? {deep}\n: *missing\n"), false),
            (format!("[? {nested} : *missing]\n"), false),
            (format!("[{nested} : *missing]\n"), false),
        ];
        // The opt-in checks a stream decodes under, as (duplicate keys are an
        // error, complex keys are rejected, a single document).
        let none = (false, false, false);
        let duplicates = (true, false, false);
        let complex = (false, true, false);
        let single = (false, false, true);
        let mut streams = plain
            .into_iter()
            .map(|(stream, valid)| (stream, none, valid))
            .collect::<Vec<_>>();
        // Each check refuses a pair while it holds deep values. A repeated
        // key also renders into the error message. The last stream fails to
        // scan after a deep document, which the single-document probe reads.
        streams.extend([
            (format!("a: 1\na: &x {deep}\n"), duplicates, false),
            (format!("? {deep}\n: 1\n? {deep}\n: 2\n"), duplicates, false),
            (format!("? {deep}\n: 1\n"), complex, false),
            (format!("? [1]\n: {deep}\n"), complex, false),
            (format!("- [? {nested} : 1]\n"), complex, false),
            (format!("- [{nested} : 1]\n"), complex, false),
            (format!("--- {deep}\n... @\n"), single, false),
        ]);

        let mismatches = std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                let warn = super::WarnOptions::default();
                streams
                    .iter()
                    .enumerate()
                    .filter(|(_, (stream, (duplicates, complex, single), valid))| {
                        match super::decode_collecting(
                            stream,
                            Schema::Yaml12,
                            *duplicates,
                            *complex,
                            false,
                            *single,
                            warn,
                            super::HandledTags::None,
                        ) {
                            Ok((documents, _)) => {
                                documents
                                    .into_iter()
                                    .for_each(crate::stack::drop_value_tree);
                                !valid
                            }
                            Err(_) => *valid,
                        }
                    })
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>()
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(mismatches.is_empty(), "streams {mismatches:?}");
    }

    #[test]
    fn reject_complex_keys_flag_rejects_collection_keys() {
        // Off by default: a complex key is accepted (FFI converts it later).
        assert!(decode_with("{a: 1}: b\n", Schema::Yaml12, false, false).is_ok());
        assert!(decode_with("[1, 2]: b\n", Schema::Yaml12, false, false).is_ok());
        // On: both mapping and sequence keys are rejected with the ComplexKey kind.
        for src in [
            "{a: 1}: b\n",
            "[1, 2]: b\n",
            "? {a: 1}\n: v\n",
            "[{a: 1}: v]\n",
        ] {
            let err = decode_with(src, Schema::Yaml12, false, true).unwrap_err();
            assert_eq!(err.kind, DecodeErrorKind::ComplexKey, "{src:?}");
        }
        // Scalar keys are unaffected even with the flag on.
        assert!(decode_with("k: v\n1: a\n", Schema::Yaml12, false, true).is_ok());
    }

    #[test]
    fn reject_complex_keys_looks_through_a_tag() {
        // A tag is transparent to structure: a tagged collection is still a
        // collection key, written in place or through an alias.
        for src in [
            "!t {a: 1}: b\n",
            "? !t [a]\n: v\n",
            "k: !t &x\n  - a\n? *x\n: v\n",
            "? !<tag:example.com,2000:x> [a]\n: v\n",
        ] {
            assert!(
                decode_with(src, Schema::Yaml12, false, false).is_ok(),
                "{src:?}"
            );
            let err = decode_with(src, Schema::Yaml12, false, true).unwrap_err();
            assert_eq!(err.kind, DecodeErrorKind::ComplexKey, "{src:?}");
        }

        // A tagged scalar is still a scalar key.
        assert!(decode_with("!t k: v\n", Schema::Yaml12, false, true).is_ok());
    }

    /// Whether `input` repeats a mapping key, by the decoder's duplicate-key
    /// check, in error mode and in warn mode. Both must agree.
    fn repeats_a_key(input: &str, schema: Schema) -> bool {
        let decode = super::decode_collecting;
        let warn = super::WarnOptions {
            duplicate_keys: true,
            ..Default::default()
        };

        let rejected = match decode(
            input,
            schema,
            true,
            false,
            true,
            false,
            warn,
            super::HandledTags::None,
        ) {
            Ok(_) => false,
            Err(error) if error.kind == DecodeErrorKind::DuplicateKey => true,
            Err(error) => panic!("{input:?} failed to decode: {error:?}"),
        };
        let (_, warnings) = decode(
            input,
            schema,
            false,
            false,
            true,
            false,
            warn,
            super::HandledTags::None,
        )
        .unwrap_or_else(|error| panic!("{input:?} failed to decode: {error:?}"));

        assert_eq!(
            rejected,
            !warnings.is_empty(),
            "{input:?}: error and warn mode disagree"
        );
        rejected
    }

    #[test]
    fn a_handled_tag_stays_part_of_a_key() {
        // A tag the caller handles decides what the key becomes, so `!t [a]`
        // and `[a]` are only one key when nothing handles `!t`.
        let handled_tags = std::collections::HashSet::from(["!t".to_owned()]);
        let input = "? !t [a]\n: 1\n? [a]\n: 2\n";
        let decode = |handled| {
            super::decode_collecting(
                input,
                Schema::Yaml12,
                true,
                false,
                false,
                false,
                super::WarnOptions::default(),
                handled,
            )
        };

        let error = decode(super::HandledTags::None).expect_err("the key repeats");
        assert_eq!(error.kind, DecodeErrorKind::DuplicateKey);
        assert!(decode(super::HandledTags::Some(&handled_tags)).is_ok());
        assert!(decode(super::HandledTags::All).is_ok());
    }

    #[test]
    fn duplicate_keys_compare_the_way_python_dict_keys_do() {
        let repeated = [
            "a: 1\na: 2\n",
            "'a': 1\n\"a\": 2\n",
            "null: a\n~: b\n",
            ": a\n: b\n",
            "?\n: a\n?\n: b\n",
            "{: a, : b}\n",
            "1: a\n1.0: b\n",
            "1: a\n0x1: b\n",
            "1000: a\n1e3: b\n",
            "0: a\n-0.0: b\n",
            "1: a\ntrue: b\n",
            "0: a\nfalse: b\n",
            "1.5: a\n1.50: b\n",
            ".nan: a\n.NaN: b\n",
            "123456789012345678901234567890: a\n123456789012345678901234567890: b\n",
            "2001-12-14: a\n2001-12-14: b\n",
            "!t 1: a\n!t 1: b\n",
            // A custom tag nothing handles is dropped, so it is no part of
            // the key.
            "!t 1: a\n!u 1: b\n",
            "!t [1]: a\n!u [1]: b\n",
            "!t [1]: a\n[1]: b\n",
            "[1, 2]: a\n[1, 2.0]: b\n",
            "{a: 1}: x\n{a: true}: y\n",
            // A mapping is the tuple of its pairs to the `dict`.
            "[]: a\n{}: b\n",
            "{a: 1, b: {}}: x\n[[a, 1], [b, []]]: y\n",
            "[[1], {k: [2]}]: a\n[[1], {k: [2]}]: b\n",
            "!t [1]: a\n!t [1.0]: b\n",
            "? !t {a: [1]}\n: x\n? !t {a: [1]}\n: y\n",
            "&x [1, 2]: a\n*x : b\n",
            "&x {k: [1]}: a\n? {k: [1]}\n: b\n",
            "? ? ? k\n: 1\n? ? ? k\n: 2\n",
            "? - ? - k\n: 1\n? - ? - k\n: 2\n",
            "{{{k: 1}: 2}: 3}: a\n{{{k: 1}: 2}: 3}: b\n",
            "[[a: b]]: 1\n[[a: b]]: 2\n",
            "outer:\n  ? [x, {y: 1}]\n  : 1\n  ? [x, {y: 1}]\n  : 2\n",
            "? {a: 1, a: 2}\n: x\n? {a: 1, a: 2}\n: y\n",
        ];
        for input in repeated {
            assert!(repeats_a_key(input, Schema::Yaml12), "{input:?}");
        }

        let distinct = [
            "a: 1\nb: 2\n",
            "1: a\n'1': b\n",
            "'': a\n~: b\n",
            "1.1: a\n'1.1': b\n",
            ".nan: a\n.inf: b\n",
            ".inf: a\n-.inf: b\n",
            "true: a\n'true': b\n",
            "2: a\ntrue: b\n",
            "!!str 1: a\n1: b\n",
            // A custom tag reads its scalar as a string, so `!t 1` is the
            // string "1", not the integer.
            "!t 1: a\n1: b\n",
            "2001-12-14: a\n'2001-12-14': b\n",
            "[1, 2]: a\n[2, 1]: b\n",
            "[1]: a\n{1: null}: b\n",
            "[a, 1]: x\n{a: 1}: y\n",
            "{a: 1, b: 2}: x\n{b: 2, a: 1}: y\n",
            "[a, b]: 1\n['a, b']: 2\n",
            "[[a]]: 1\n[a]: 2\n",
            "? ? ? k\n: 1\n? ? ? j\n: 2\n",
            "? ? ? k\n: 1\n? ? k\n: 2\n",
            "{{{k: 1}: 2}: 3}: a\n{{{k: 1}: 2}: 4}: b\n",
            "a: 1\n<<: {b: 2}\n<<: {c: 3}\n",
            "b: &m {x: 1}\n<<: *m\n<<: *m\n",
        ];
        for input in distinct {
            assert!(!repeats_a_key(input, Schema::Yaml12), "{input:?}");
        }

        // YAML 1.1 reads more words as booleans, so more keys collide.
        for input in ["yes: a\ntrue: b\n", "on: a\n1: b\n", "off: a\n0: b\n"] {
            assert!(repeats_a_key(input, Schema::Yaml11), "{input:?}");
            assert!(!repeats_a_key(input, Schema::Yaml12), "{input:?}");
        }
    }

    #[test]
    fn a_repeated_collection_key_reports_where_it_repeats() {
        let input = "? [1, {a: 1}]\n: x\n? [1.0, {a: true}]\n: y\n";
        let warn = super::WarnOptions {
            duplicate_keys: true,
            ..Default::default()
        };
        let decode = super::decode_collecting;
        let error = decode(
            input,
            Schema::Yaml12,
            true,
            false,
            false,
            false,
            warn,
            super::HandledTags::None,
        )
        .expect_err("the key repeats");
        assert_eq!(error.kind, DecodeErrorKind::DuplicateKey);
        assert_eq!(error.message, "duplicate mapping key: [1.0, {a: true}]");
        assert_eq!((error.span.line, error.span.column), (2, 0));

        // Warn mode keeps both pairs, so the last value wins in the dict.
        let (documents, warnings) = decode(
            input,
            Schema::Yaml12,
            false,
            false,
            false,
            false,
            warn,
            super::HandledTags::None,
        )
        .expect("warn mode loads it");
        let texts: Vec<_> = warnings.iter().map(|warning| warning.text(None)).collect();
        assert_eq!(
            texts,
            [
                "duplicate mapping key '[1.0, {a: true}]' at line 3, column 1; \
                 keeping the last value"
            ]
        );
        let Value::Mapping(pairs) = &documents[0] else {
            panic!("{documents:?}");
        };
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[1].1, s("y"));
    }

    #[test]
    fn alias_bomb_is_rejected() {
        let mut src = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n");
        for i in 1..9 {
            let refs = vec![format!("*a{}", i - 1); 10].join(", ");
            src.push_str(&format!("a{i}: &a{i} [{refs}]\n"));
        }
        assert!(decode_with(&src, Schema::Yaml12, false, false).is_err());
    }
}
