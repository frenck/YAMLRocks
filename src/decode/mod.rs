use std::borrow::Cow;
use std::collections::HashMap;

pub(crate) mod key_signature;
pub(crate) mod merge;
pub(crate) mod pull;

use crate::parser::validate::{self, MAX_DEPTH};
use crate::parser::{Event, EventKind, ParseOptions, Parser};
use crate::resolver::{ScalarKind, Schema};
use crate::scanner::{ScalarStyle, ScanError, Span};
use key_signature::{KeySignature, KeySigning, MappingBuilder, Node, SeenKeys, SequenceBuilder};
use merge::{apply_merge_keys, is_merge_key};

/// Decode YAML input into a nested Rust value tree.
///
/// This is the "fast path": events are converted directly to `Value` nodes
/// without building a full AST, which the Python FFI layer then converts to
/// Python objects. When `duplicate_keys_error` is set, a mapping containing the
/// same key twice is rejected with a [`DecodeError`] instead of silently
/// keeping the last value.
pub fn decode_with(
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

/// Like [`decode_with`], but also returns the non-fatal diagnostics selected by
/// `warn` (duplicate keys, 1.1-only syntax), for the caller to emit through
/// Python logging. The warning list is empty unless a `warn` field is set.
///
/// With `single_document` set, a stream holding more than one document is
/// rejected at the start of the second one, the way PyYAML's `safe_load` does,
/// instead of the extra documents being decoded and then silently ignored.
pub fn decode_collecting(
    input: &str,
    schema: Schema,
    duplicate_keys_error: bool,
    reject_complex_keys: bool,
    resolve_timestamps: bool,
    single_document: bool,
    warn: WarnOptions,
) -> Result<(Vec<Value<'_>>, Vec<String>), DecodeError> {
    let mut parser = Parser::new(input).with_options(ParseOptions::for_schema(schema));
    let mut events = match parser.parse_all() {
        Ok(events) => events,
        Err(e) => {
            let scan_error = DecodeError::from(e);
            return Err(if single_document {
                extra_document_before(input, schema, scan_error)
            } else {
                scan_error
            });
        }
    };

    let mut decoder = Decoder::new(schema);
    decoder.key_rules = KeyRules {
        duplicate_keys_error,
        duplicate_keys_warn: warn.duplicate_keys,
        reject_complex_keys,
    };
    decoder.signing = KeySigning::new(decoder.key_rules.checks_duplicates());
    decoder.resolve_timestamps = resolve_timestamps;
    decoder.single_document = single_document;
    decoder.yaml_11_warn = warn.yaml_1_1;
    // The decoder moves each scalar's text straight out of its event into the
    // value tree as it goes, so it borrows the events mutably; there is no
    // separate pre-pass copying scalar texts into a side table.
    let mut documents = decoder.decode_stream(&mut events)?;
    // The merge post-pass walks the whole tree; skip it unless a `<<` was seen.
    if decoder.saw_merge {
        for document in &mut documents {
            apply_merge_keys(document);
        }
    }
    Ok((documents, decoder.warnings))
}

/// The error a single-document load reports when the scan failed: the extra
/// document, if one started before the scan error, otherwise the scan error.
///
/// The stream is scanned in full before it is decoded, so a syntax error inside
/// a second document would otherwise win over the extra-document error. PyYAML
/// reads lazily and stops at the second document. To match it, decode just the
/// events that scanned cleanly (closed with a stream end where the error hit)
/// and let the decoder's own boundary logic decide. Only runs on this error
/// path, so a successful load pays nothing for it.
fn extra_document_before(input: &str, schema: Schema, scan_error: DecodeError) -> DecodeError {
    let mut parser = Parser::new(input).with_options(ParseOptions::for_schema(schema));
    let mut events = Vec::new();
    while let Ok(event) = parser.next_event() {
        events.push(event);
    }
    events.push(Event::new(EventKind::StreamEnd, scan_error.span));

    let mut decoder = Decoder::new(schema);
    decoder.single_document = true;
    match decoder.decode_stream(&mut events) {
        Err(error) if error.kind == DecodeErrorKind::ExtraDocument => error,
        Err(_) => scan_error,
        // Only the error counts. The document read on the way can be as deep
        // as the nesting cap, so it drops without recursing.
        Ok(documents) => {
            documents
                .into_iter()
                .for_each(crate::stack::drop_value_tree);
            scan_error
        }
    }
}

/// Whether an event opens a node (a scalar, alias, collection, or the tag or
/// anchor in front of one), as opposed to a structural marker.
fn starts_node(kind: &EventKind<'_>) -> bool {
    matches!(
        kind,
        EventKind::Scalar(..)
            | EventKind::Alias(_)
            | EventKind::Anchor(_)
            | EventKind::Tag(_)
            | EventKind::MappingStart { .. }
            | EventKind::SequenceStart { .. }
    )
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

/// Move ownership of the scalar text out of the `Scalar` event at `pos`, leaving
/// the event's text empty. The decoder calls this exactly once as it consumes a
/// scalar, handing the string straight to a `Value::String` without a copy.
///
/// The caller has just matched the event at `pos` as a scalar, so the non-scalar
/// arm is unreachable; it panics rather than returning an empty string, so a
/// future caller that breaks that invariant fails loudly instead of silently
/// decoding the wrong event as `""`.
fn take_scalar<'input>(events: &mut [Event<'input>], pos: usize) -> Cow<'input, str> {
    match &mut events[pos].kind {
        EventKind::Scalar(text, _) => std::mem::take(text),
        other => unreachable!("take_scalar called on a non-scalar event: {other:?}"),
    }
}

/// How far a value tree reaches: its node count, which bounds alias
/// expansion, and its height, which decides how the anchor table copies and
/// drops it (see [`Anchors`]).
#[derive(Clone, Copy)]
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

    /// The extent of two sibling trees together.
    fn and(self, other: Self) -> Self {
        Self {
            nodes: self.nodes + other.nodes,
            height: self.height.max(other.height),
        }
    }
}

/// Measure the [`Extent`] of a value tree. The tree is bounded by
/// `MAX_DEPTH`, but a thread with a small stack could still overflow at that
/// depth, so each level grows the native stack on demand (see
/// [`crate::stack`]).
fn measure(value: &Value<'_>) -> Extent {
    crate::stack::guard(|| {
        let children = match value {
            Value::Sequence(items) => items.iter().map(measure).fold(Extent::EMPTY, Extent::and),
            Value::Mapping(pairs) => pairs
                .iter()
                .map(|(key, val)| measure(key).and(measure(val)))
                .fold(Extent::EMPTY, Extent::and),
            Value::Tagged(_, inner) => measure(inner),
            _ => Extent::EMPTY,
        };

        Extent {
            nodes: 1 + children.nodes,
            height: 1 + children.height,
        }
    })
}

/// The height up to which the anchor table copies and drops a value with the
/// derived, recursive `clone` and drop. That many levels fit easily in the
/// headroom the decoder's stack guard leaves, and a typical anchored block is
/// far shallower; a deeper value takes the stack-safe walks instead, which
/// are slower.
const RECURSIVE_HEIGHT: usize = 32;

/// Copy `value`, `height` levels tall, with the derived `clone` when it is
/// shallow and the stack-safe walk otherwise.
fn copy_value<'input>(value: &Value<'input>, height: usize) -> Value<'input> {
    if height <= RECURSIVE_HEIGHT {
        value.clone()
    } else {
        crate::stack::clone_value_tree(value)
    }
}

/// An anchored value with its [`Extent`].
struct Anchored<'input> {
    value: Value<'input>,
    extent: Extent,
}

impl Anchored<'_> {
    /// Drop the value, with the stack-safe walk when it is deep.
    fn release(self) {
        if self.extent.height <= RECURSIVE_HEIGHT {
            drop(self.value);
        } else {
            crate::stack::drop_value_tree(self.value);
        }
    }
}

/// The anchors of the document being decoded, each with its value and node
/// count, so an alias is an O(1) budget check instead of a walk of the subtree
/// on every reference (which also speeds up rejecting an alias bomb).
///
/// An anchored value can be as deep as `MAX_DEPTH`, and the derived `clone` and
/// drop of a [`Value`] recurse once per level with no stack check. A deep
/// anchor is therefore copied in and out of the table with
/// [`clone_value_tree`](crate::stack::clone_value_tree), and let go of (when
/// it is redefined, at the end of a document, and with the decoder itself on
/// success or error) with [`drop_value_tree`](crate::stack::drop_value_tree),
/// so it cannot overflow a small thread stack outside the decoder's guarded
/// descent. A shallow one, the common case, keeps the faster derived ones.
#[derive(Default)]
pub(crate) struct Anchors<'input> {
    table: HashMap<String, Anchored<'input>>,
}

impl<'input> Anchors<'input> {
    /// Bind `name` to a copy of `value`, replacing an earlier anchor of the
    /// same name.
    pub(crate) fn bind(&mut self, name: String, value: &Value<'input>) {
        let extent = measure(value);
        let anchored = Anchored {
            value: copy_value(value, extent.height),
            extent,
        };

        if let Some(replaced) = self.table.insert(name, anchored) {
            replaced.release();
        }
    }

    /// How many nodes the anchor `name` expands to, or `None` when no such
    /// anchor is bound.
    pub(crate) fn size(&self, name: &str) -> Option<usize> {
        self.table.get(name).map(|anchored| anchored.extent.nodes)
    }

    /// A copy of the value bound to `name`, for an alias to it.
    pub(crate) fn copy(&self, name: &str) -> Option<Value<'input>> {
        self.table
            .get(name)
            .map(|anchored| copy_value(&anchored.value, anchored.extent.height))
    }

    /// Forget every anchor, at the end of a document.
    pub(crate) fn clear(&mut self) {
        // Most documents have no anchors; skip setting up the drain for them.
        if self.table.is_empty() {
            return;
        }

        for (_, anchored) in self.table.drain() {
            anchored.release();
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
/// are always owned, i.e. `Value<'static>`.
#[derive(Debug, Clone, PartialEq)]
pub enum Value<'input> {
    Null,
    Bool(bool),
    Int(i64),
    /// An integer too large to fit in `i64`, carried as its exact decimal text.
    /// Python and YAML integers are both arbitrary precision.
    BigInt(Cow<'input, str>),
    Float(f64),
    String(Cow<'input, str>),
    /// A PyYAML-style date/datetime, produced only on the fast path when
    /// timestamp resolution is enabled (`OPT_TIMESTAMPS` or `OPT_PYYAML_COMPAT`).
    Timestamp(crate::resolver::timestamp::Timestamp),
    Sequence(Vec<Value<'input>>),
    Mapping(Vec<(Value<'input>, Value<'input>)>),
    Tagged(String, Box<Value<'input>>),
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

/// A scanner, parser or stream-rule error is malformed YAML.
impl From<ScanError> for DecodeError {
    fn from(error: ScanError) -> Self {
        Self {
            kind: DecodeErrorKind::Parse,
            message: error.message,
            span: error.span,
        }
    }
}

/// Maximum number of value nodes a single document may expand to. Bounds alias
/// expansion ("billion laughs") so untrusted input cannot exhaust memory. Ten
/// million nodes is far more than any real document yet caps memory at a few
/// hundred megabytes. The composer holds a document it reads as data to the
/// same budget (see `roundtrip::data_rules`).
pub(crate) const MAX_NODES: usize = 10_000_000;

/// The error for a stream whose aliases expand past [`MAX_NODES`].
pub(crate) fn too_many_nodes(span: Span) -> DecodeError {
    DecodeError {
        kind: DecodeErrorKind::Parse,
        message: "document expands to too many nodes (possible alias bomb)".to_owned(),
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

/// Extract the (handle, prefix) a `%TAG` directive defines, if the text is a
/// well-formed `%TAG` directive. Returns `None` for any other directive.
pub(crate) fn tag_directive_handle(text: &str) -> Option<(String, String)> {
    let mut parts = text.split_whitespace();
    if parts.next() != Some("TAG") {
        return None;
    }
    let handle = parts.next()?;
    let prefix = parts.next()?;
    // A tag handle is `!`, `!!`, or `!name!`: it starts and ends with `!`.
    if handle.starts_with('!') && handle.ends_with('!') {
        Some((handle.to_owned(), prefix.to_owned()))
    } else {
        None
    }
}

/// The named handle a node tag uses (`!name!suffix` -> `!name!`), if any. The
/// default primary (`!`) and secondary (`!!`) handles and verbatim tags
/// (`!<...>`) are always resolvable and return `None`.
pub(crate) fn named_tag_handle(tag: &str) -> Option<&str> {
    let rest = tag.strip_prefix('!')?;
    // `!!...` is the secondary handle; `!<...>` is verbatim; neither is a named
    // handle needing a `%TAG` definition.
    if rest.starts_with('!') || rest.starts_with('<') {
        return None;
    }
    // A named handle has a closing `!` before the suffix (`!name!suffix`).
    let end = rest.find('!')?;
    Some(&tag[..end + 2])
}

/// The `%TAG` handles one document defines (`!`, `!!` or `!name!`), each to
/// the prefix it expands to. A handle is in scope for that document only.
pub(crate) type TagHandles = HashMap<String, String>;

/// Expand a tag as written against its document's `%TAG` handles, giving the
/// tag it names. This is the one rule both readers resolve a tag by.
///
/// The secondary handle `!!` expands to `tag:yaml.org,2002:` unless a
/// directive redefines it, so `!!int` is the core int tag normally but an
/// application tag under `%TAG !! tag:example.com,2000:`. A named handle
/// (`!e!int`) and the primary handle (`!int`) expand only when a directive
/// defines them. A verbatim `!<...>` tag, and anything no directive applies
/// to, comes back unchanged.
pub(crate) fn expand_tag(tag: &str, handles: &TagHandles) -> String {
    // Verbatim tags are already resolved.
    if tag.starts_with("!<") {
        return tag.to_owned();
    }
    if let Some(suffix) = tag.strip_prefix("!!") {
        return match handles.get("!!") {
            Some(prefix) => format!("{prefix}{suffix}"),
            None => format!("tag:yaml.org,2002:{suffix}"),
        };
    }
    if let Some(handle) = named_tag_handle(tag) {
        if let Some(prefix) = handles.get(handle) {
            let suffix = &tag[handle.len()..];
            return format!("{prefix}{suffix}");
        }
    }
    // A primary `!foo` tag expands only if `!` was redefined.
    if let Some(suffix) = tag.strip_prefix('!') {
        if let Some(prefix) = handles.get("!") {
            return format!("{prefix}{suffix}");
        }
    }
    tag.to_owned()
}

/// The error for an alias whose anchor is not defined (yet) in its document.
fn unknown_alias(name: &str, span: Span) -> DecodeError {
    DecodeError {
        kind: DecodeErrorKind::Parse,
        message: format!("unknown alias: *{name}"),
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
) -> Option<String> {
    let (t11, t12) = crate::resolver::yaml_11_divergence(schema, text, style, tag)?;
    Some(format!(
        "YAML 1.1 syntax '{text}' resolves as {t11} in 1.1 but {t12} in 1.2 \
         at line {}, column {}",
        span.line + 1,
        span.column + 1
    ))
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
        // A non-decimal big integer (`0xFF...`) is normalized to its decimal
        // text so the `BigInt` payload stays decimal for Python/JSON/emit; a
        // decimal one keeps its original text.
        ScalarKind::BigInt => match crate::resolver::big_int_to_decimal(&text) {
            Some(decimal) => Value::BigInt(Cow::Owned(decimal)),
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
        Some(tag) if is_custom_tag(tag) => Value::Tagged(tag.to_owned(), Box::new(value)),
        _ => value,
    }
}

/// The rules a decoder holds each mapping key to on top of the grammar: the
/// opt-in duplicate-key and complex-key checks.
#[derive(Clone, Copy, Default)]
struct KeyRules {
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
        warnings: &mut Vec<String>,
    ) -> Result<(), DecodeError> {
        if is_merge_key(key) {
            return Ok(());
        }
        // `insert` returns true when the key is new; a false means a duplicate.
        // The signature follows Python equality, so `1`/`1.0`/`True` collide the
        // way they will once the mapping is a `dict`.
        if seen.insert(signature) {
            return Ok(());
        }
        let name = match key {
            Value::String(s) => s.as_ref().to_owned(),
            // A collection key can be as deep as the nesting cap.
            other => crate::stack::debug_value_tree(other),
        };
        if self.duplicate_keys_error {
            return Err(DecodeError {
                kind: DecodeErrorKind::DuplicateKey,
                message: format!("duplicate mapping key: {name}"),
                span,
            });
        }
        // Warn mode: keep last-wins but record a diagnostic for the caller to log.
        warnings.push(format!(
            "duplicate mapping key '{name}' at line {}, column {}; keeping the last value",
            span.line + 1,
            span.column + 1
        ));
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
        let kind = match key {
            Value::Mapping(_) => "a mapping",
            Value::Sequence(_) => "a sequence",
            _ => return Ok(()),
        };
        crate::stack::release_on_error(Err(complex_key(kind, span)), [key, value])
    }
}

struct Decoder<'input> {
    /// The scalar-resolution schema (1.2, 1.1, or 1.1-PyYAML).
    schema: Schema,
    /// The anchors of the current document.
    anchors: Anchors<'input>,
    /// The opt-in duplicate-key and complex-key checks.
    key_rules: KeyRules,
    /// Signs the keys the duplicate-key check compares, as they are decoded.
    signing: KeySigning,
    /// Resolve a plain, untagged scalar matching a timestamp shape to a
    /// date/datetime (`OPT_TIMESTAMPS` or `OPT_PYYAML_COMPAT`), rather than a
    /// string. Off by default (YAML 1.2 has no implicit timestamp type).
    resolve_timestamps: bool,
    /// Reject a second document in the stream (`OPT_PYYAML_COMPAT`), rather than
    /// decoding it for a caller that only keeps the first.
    single_document: bool,
    /// Collect a diagnostic for each plain scalar whose 1.1 and 1.2 types differ
    /// (1.1-only syntax), for a migration to surface. Already gated on 1.1 mode
    /// by the caller.
    yaml_11_warn: bool,
    /// Non-fatal diagnostics gathered during decode (duplicate keys, 1.1-only
    /// syntax), surfaced to the caller to emit through Python logging.
    warnings: Vec<String>,
    /// Tag handles (`!`, `!!`, `!name!`) to their prefixes, as defined by `%TAG`
    /// directives for the document currently being decoded. Reset at each
    /// document boundary, since a directive applies only to the document it
    /// introduces. Used both to expand shorthand tags and to reject undefined
    /// named handles.
    tag_handles: TagHandles,
    /// Whether a merge key (`<<`) was produced anywhere in the stream. The merge
    /// post-pass walks the whole value tree, so skip it entirely when no document
    /// used a merge key, which is the common case.
    saw_merge: bool,
    pos: usize,
    depth: usize,
    nodes: usize,
}

impl<'input> Decoder<'input> {
    fn new(schema: Schema) -> Self {
        Self {
            schema,
            anchors: Anchors::default(),
            key_rules: KeyRules::default(),
            signing: KeySigning::default(),
            resolve_timestamps: false,
            single_document: false,
            yaml_11_warn: false,
            warnings: Vec::new(),
            tag_handles: HashMap::new(),
            saw_merge: false,
            pos: 0,
            depth: 0,
            nodes: 0,
        }
    }

    /// Add a pair to `mapping`, its key checked for a repeat. See
    /// [`MappingBuilder::push_checked`].
    #[inline]
    fn push_checked_pair(
        &mut self,
        mapping: &mut MappingBuilder<'input>,
        key: Node<'input>,
        value: Node<'input>,
        span: Span,
    ) -> Result<(), DecodeError> {
        mapping.push_checked(
            self.key_rules,
            &self.signing,
            key,
            value,
            span,
            &mut self.warnings,
        )
    }

    /// `node`, or a null one when the node is not written.
    #[inline(always)]
    fn or_null(&mut self, node: Option<Node<'input>>) -> Node<'input> {
        node.unwrap_or_else(|| self.signing.null())
    }

    /// Decode a mapping key the duplicate-key check compares, signed for it.
    #[inline(always)]
    fn decode_key(
        &mut self,
        events: &mut [Event<'input>],
        allow_indentless_seq: bool,
    ) -> Result<Node<'input>, DecodeError> {
        let outer = self.signing.start_key();
        // A key that is not written is null, signed as such while still
        // inside the key.
        let key = self
            .decode_node(events, allow_indentless_seq)
            .map(|key| self.or_null(key));
        self.signing.end_key(outer);
        key
    }

    /// See [`KeyRules::reject_complex_key`].
    fn reject_complex_key(
        &self,
        key: &mut Node<'input>,
        value: &mut Node<'input>,
        span: Span,
    ) -> Result<(), DecodeError> {
        self.key_rules
            .reject_complex_key(&mut key.value, &mut value.value, span)
    }

    /// Account for `count` newly created nodes, erroring if the budget is
    /// exceeded.
    fn charge_nodes(&mut self, count: usize, span: Span) -> Result<(), DecodeError> {
        self.nodes = self.nodes.saturating_add(count);
        if self.nodes > MAX_NODES {
            return Err(too_many_nodes(span));
        }
        Ok(())
    }

    fn decode_stream(
        &mut self,
        events: &mut [Event<'input>],
    ) -> Result<Vec<Value<'input>>, DecodeError> {
        let mut documents = Vec::new();
        match self.decode_documents(events, &mut documents) {
            Ok(()) => Ok(documents),
            Err(error) => {
                // A document decoded before the error can be as deep as the
                // nesting cap, and no guard covers the stack out here, so it
                // drops without recursing.
                documents
                    .into_iter()
                    .for_each(crate::stack::drop_value_tree);
                Err(error)
            }
        }
    }

    /// Decode each document of the stream into `documents`, up to the end or
    /// the first error.
    fn decode_documents(
        &mut self,
        events: &mut [Event<'input>],
        documents: &mut Vec<Value<'input>>,
    ) -> Result<(), DecodeError> {
        while self.pos < events.len() {
            let event = &events[self.pos];
            match &event.kind {
                EventKind::StreamStart => {
                    self.pos += 1;
                }
                EventKind::StreamEnd => {
                    self.pos += 1;
                }
                EventKind::DocumentEnd => {
                    self.pos += 1;
                }
                EventKind::DocumentStart => {
                    self.reject_another_document(documents, event.span)?;
                    self.pos += 1;
                    // An explicit `---` always introduces a document, even an
                    // empty one: a lone or trailing `---` yields a null document
                    // (matching PyYAML's `safe_load_all`), so document count is a
                    // reliable signal (e.g. distinguishing a config from
                    // frontmatter-plus-empty-config).
                    let value = self
                        .decode_node(events, false)?
                        .map_or(Value::Null, |node| node.value);
                    documents.push(value);
                    validate::expect_document_boundary(events, self.pos)?;
                    // A `%TAG` handle goes out of scope at the document's end.
                    self.tag_handles.clear();
                    // Anchors do not span documents: an `&a` defined in one
                    // document must not be resolvable by an `*a` in the next.
                    // Clearing here turns such a cross-document reference into the
                    // "unknown alias" error it should be (matching the spec).
                    self.anchors.clear();
                    // Skip DocumentEnd if present.
                    if self.pos < events.len()
                        && matches!(events[self.pos].kind, EventKind::DocumentEnd)
                    {
                        self.pos += 1;
                    }
                }
                EventKind::Directive(_) => {
                    // A directive run opens the next document, so that is where
                    // a single-document load reports the extra one.
                    self.reject_another_document(documents, event.span)?;
                    let run = validate::directive_run(events, self.pos)?;
                    self.tag_handles = run.tag_handles;
                    self.pos = run.end;
                }
                _ => {
                    // Implicit document.
                    let start_pos = self.pos;
                    // A bare document after a `...` marker. Checked before its
                    // content is decoded, so an error inside it (an unknown
                    // alias, say) cannot win over the extra-document error.
                    if starts_node(&events[start_pos].kind) {
                        self.reject_another_document(documents, events[start_pos].span)?;
                    }
                    if let Some(node) = self.decode_node(events, false)? {
                        documents.push(node.value);
                        validate::expect_document_boundary(events, self.pos)?;
                    }
                    self.tag_handles.clear();
                    // Anchors do not span documents (same as the explicit `---`
                    // arm above): an `&a` in this implicit document must not be
                    // resolvable by an `*a` in the next, or a cross-document
                    // reference silently resolves instead of raising.
                    self.anchors.clear();
                    // `decode_node` returns `None` without consuming on a bare
                    // terminator (e.g. a leading `...`); force progress so the
                    // stream loop always terminates.
                    if self.pos <= start_pos {
                        self.pos += 1;
                    }
                }
            }
        }

        Ok(())
    }

    /// In single-document mode, reject a document that would follow one already
    /// decoded.
    fn reject_another_document(
        &self,
        documents: &[Value<'input>],
        span: Span,
    ) -> Result<(), DecodeError> {
        if !self.single_document || documents.is_empty() {
            return Ok(());
        }

        Err(extra_document(span))
    }

    /// Decode a node, enforcing the recursion-depth limit around the actual work
    /// in [`decode_node_inner`]. `allow_indentless_seq` is set only when the node
    /// sits in a mapping-value position, where a block sequence may be written at
    /// the
    /// key's own indent with no `SequenceStart` of its own (`k:\n- a`). In every
    /// other position (a sequence entry, a key, the document root) a bare
    /// `SequenceEntry` belongs to an enclosing sequence, so it must not be
    /// absorbed here: a tagged empty entry like `- !!str` followed by a sibling
    /// `-` is an empty scalar, not a nested sequence.
    fn decode_node(
        &mut self,
        events: &mut [Event<'input>],
        allow_indentless_seq: bool,
    ) -> Result<Option<Node<'input>>, DecodeError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            let span = events.get(self.pos).map(|e| e.span).unwrap_or_default();
            self.depth -= 1;
            return Err(validate::nesting_too_deep(span).into());
        }
        // Grow the native stack if it is running low, so deeply nested input
        // (bounded above by `MAX_DEPTH`) cannot overflow a small thread stack
        // before the cap fires. See [`crate::stack`]. Checking the remaining
        // stack costs a TLS lookup, so guard every eighth level rather than
        // every one: eight decode frames stay far below the guard's `RED_ZONE`
        // headroom, keeping the overflow invariant intact. `depth` was already
        // incremented above, so the root sits at 1 and the `== 1` arm guards
        // it immediately, then every eighth level after (9, 17, ...).
        let result = if self.depth & 7 == 1 {
            crate::stack::guard(|| self.decode_node_inner(events, allow_indentless_seq))
        } else {
            self.decode_node_inner(events, allow_indentless_seq)
        };
        self.depth -= 1;
        result
    }

    fn decode_node_inner(
        &mut self,
        events: &mut [Event<'input>],
        allow_indentless_seq: bool,
    ) -> Result<Option<Node<'input>>, DecodeError> {
        if self.pos >= events.len() {
            return Ok(None);
        }

        let mut current_tag: Option<String> = None;
        let mut current_anchor: Option<String> = None;

        // Consume tag and anchor events
        loop {
            if self.pos >= events.len() {
                return Ok(None);
            }
            match &events[self.pos].kind {
                EventKind::Tag(tag) => {
                    validate::check_tag_handle(tag, &self.tag_handles, events[self.pos].span)?;
                    current_tag = Some(expand_tag(tag, &self.tag_handles));
                    self.pos += 1;
                }
                EventKind::Anchor(name) => {
                    // A node can carry only one anchor; two consumed here (with
                    // no intervening node) is invalid (`&a\n&b value`).
                    if current_anchor.is_some() {
                        return Err(validate::two_anchors(events[self.pos].span).into());
                    }
                    current_anchor = Some(name.clone());
                    self.pos += 1;
                }
                _ => break,
            }
        }

        if self.pos >= events.len() {
            return Ok(None);
        }

        // A tag whose node turns out to be empty (`foo: !!str,`, `!!str : bar`)
        // applies to an empty scalar: `!!str` yields "", others null. The
        // terminator that follows is left for the enclosing collection.
        if let Some(tag) = &current_tag {
            let is_node = matches!(
                events[self.pos].kind,
                EventKind::Scalar(..)
                    | EventKind::MappingStart { .. }
                    | EventKind::SequenceStart { .. }
                    | EventKind::Alias(..)
            ) || (allow_indentless_seq
                && matches!(events[self.pos].kind, EventKind::SequenceEntry));
            if !is_node {
                let value = tagged_empty_node(self.schema, tag, &mut self.saw_merge);
                if let Some(anchor) = current_anchor {
                    self.anchors.bind(anchor, &value);
                }
                return Ok(Some(self.signing.node(value)));
            }
        }

        let event = &events[self.pos];
        let node = match &event.kind {
            EventKind::Scalar(_, style) => {
                let style = *style;
                let pos = self.pos;
                self.pos += 1;
                // Take ownership of the scanned text; classify the type without
                // re-allocating, then move the text straight into the string
                // case instead of cloning it.
                let text = take_scalar(events, pos);
                let tag = current_tag.as_deref();
                if self.yaml_11_warn {
                    let span = events[pos].span;
                    if let Some(warning) = yaml_11_warning(self.schema, &text, style, tag, span) {
                        self.warnings.push(warning);
                    }
                }
                let value = resolve_scalar(
                    self.schema,
                    self.resolve_timestamps,
                    text,
                    style,
                    tag,
                    &mut self.saw_merge,
                );
                self.signing.node(value)
            }

            EventKind::MappingStart { flow } => {
                let flow = *flow;
                self.pos += 1;
                let mapping = self.decode_mapping(events, flow)?;
                self.signing.tagged(current_tag.as_deref(), mapping)
            }

            EventKind::SequenceStart { flow } => {
                let flow = *flow;
                self.pos += 1;
                let sequence = self.decode_sequence(events, flow)?;
                self.signing.tagged(current_tag.as_deref(), sequence)
            }

            EventKind::Alias(name) => {
                let span = event.span;
                // An alias is a bare reference; it cannot carry its own anchor
                // or tag (`&b *a` / `!t *a` are invalid).
                if current_anchor.is_some() || current_tag.is_some() {
                    return Err(validate::alias_with_properties(span).into());
                }
                self.pos += 1;
                // Measure the expansion *before* cloning, so a "billion laughs"
                // bomb is rejected without first allocating the oversized copy.
                let Some(size) = self.anchors.size(name) else {
                    return Err(unknown_alias(name, span));
                };
                self.charge_nodes(size, span)?;
                let value = self.anchors.copy(name).expect("anchor present");
                self.signing.node(value)
            }

            EventKind::SequenceEntry if allow_indentless_seq => {
                // A block sequence value may sit at the same indent as its key
                // (no preceding SequenceStart), so build it here. Only in a
                // mapping-value position: elsewhere a bare `SequenceEntry` is a
                // sibling of an enclosing sequence and falls through below.
                let sequence = self.decode_block_sequence(events)?;

                // A tag before it (`k: !Sub\n- a`) belongs to this sequence,
                // exactly as on the indented spelling, so a custom tag wraps it
                // here too or a tag handler would never see it.
                self.signing.tagged(current_tag.as_deref(), sequence)
            }

            // A bare `Key` here means an empty value followed by a sibling key
            // at the same indent (a nested mapping is always preceded by
            // `MappingStart`). The value is null; do not consume the key. A
            // `Value` marks a `:` separator, so meeting one while decoding a
            // node means that node (an empty key like `{: 1}` or `{? : 1}`, or
            // an empty value) is null; leave the `:` for the caller to consume,
            // otherwise the following scalar would be misread as this node. The
            // collection-end markers are likewise not nodes, returning without
            // consuming lets the enclosing collection see its own terminator
            // rather than silently swallowing it.
            // A bare `SequenceEntry` reaches here only when it is *not* a
            // mapping-value indentless sequence (the guarded arm above): it is a
            // sibling of an enclosing sequence, so this node is empty. Leave the
            // marker unconsumed for that sequence's loop. A `FlowEntry` (the `,`
            // in `[a: , b]` or `[&a , b]`) likewise ends an empty node; skipping
            // it would make the next entry this node's value.
            EventKind::SequenceEntry
            | EventKind::FlowEntry
            | EventKind::Key { .. }
            | EventKind::Value
            | EventKind::StreamEnd
            | EventKind::DocumentEnd
            | EventKind::DocumentStart
            | EventKind::SequenceEnd
            | EventKind::MappingEnd
            | EventKind::BlockEnd => {
                // An anchor on an empty node (`a: &x` then `b: *x`) still binds,
                // and the node exists: it is null. Return it as such, so an
                // enclosing sequence keeps the item (`- &a` and `[&a , b]` are
                // null entries, not missing ones), as with a tag on an empty
                // node above.
                if let Some(anchor) = current_anchor {
                    self.anchors.bind(anchor, &Value::Null);
                    return Ok(Some(self.signing.null()));
                }
                return Ok(None);
            }

            _ => {
                self.pos += 1;
                return self.decode_node(events, allow_indentless_seq);
            }
        };

        if let Some(anchor) = current_anchor {
            self.anchors.bind(anchor, &node.value);
        }

        Ok(Some(node))
    }

    fn decode_mapping(
        &mut self,
        events: &mut [Event<'input>],
        flow: bool,
    ) -> Result<Node<'input>, DecodeError> {
        let mut mapping = MappingBuilder::new();

        loop {
            if self.pos >= events.len() {
                break;
            }

            match &events[self.pos].kind {
                EventKind::MappingEnd | EventKind::BlockEnd => {
                    self.pos += 1;
                    break;
                }
                EventKind::FlowEntry => {
                    self.pos += 1;
                }
                EventKind::Key { explicit } => {
                    // An explicit `?` key may be a block collection, and like a
                    // mapping value its sequence may sit at the `?`'s own indent
                    // (`?\n- a\n:\n- b`, test-suite case 6PBE).
                    let allow_indentless_seq = *explicit;
                    let key_span = events[self.pos].span;
                    self.pos += 1;
                    let mut key = self.decode_key(events, allow_indentless_seq)?;

                    // Only a `:` introduces a value. Without one the value is
                    // null (`? a` alone), and whatever follows is the next
                    // entry, checked as such, not this key's value.
                    let mut val = if self.pos < events.len()
                        && matches!(events[self.pos].kind, EventKind::Value)
                    {
                        self.pos += 1;
                        let val = self.decode_node(events, true);
                        let val = crate::stack::release_on_error(val, [&mut key.value])?;
                        self.or_null(val)
                    } else {
                        self.signing.null()
                    };
                    self.reject_complex_key(&mut key, &mut val, key_span)?;
                    self.push_checked_pair(&mut mapping, key, val, key_span)?;
                }
                EventKind::StreamEnd | EventKind::DocumentEnd | EventKind::DocumentStart => {
                    break;
                }
                _ => {
                    let start_pos = self.pos;
                    let key_span = events[self.pos].span;
                    // In a block mapping, an entry without a `Key` marker can
                    // only be an empty key (`: value`); anything else lacks its
                    // `:`. A flow mapping allows a key alone (`{a, b}`).
                    if !flow {
                        crate::parser::check_unkeyed_block_entry(events, self.pos)?;
                    }
                    let mut key = self.decode_key(events, false)?;
                    let has_value = self.pos < events.len()
                        && matches!(events[self.pos].kind, EventKind::Value);
                    if has_value {
                        self.pos += 1;
                    }
                    // A flow-mapping entry with a key but no `:` (`{a, b}`) has a
                    // null value. Only decode a value node when a `:` introduced
                    // one; otherwise decoding here would wrongly consume the next
                    // entry as this key's value.
                    let mut val = if has_value {
                        let val = self.decode_node(events, true);
                        let val = crate::stack::release_on_error(val, [&mut key.value])?;
                        self.or_null(val)
                    } else {
                        self.signing.null()
                    };
                    self.reject_complex_key(&mut key, &mut val, key_span)?;
                    self.push_checked_pair(&mut mapping, key, val, key_span)?;
                    if self.pos <= start_pos {
                        break;
                    }
                }
            }
        }

        Ok(mapping.finish(&mut self.signing))
    }

    fn decode_sequence(
        &mut self,
        events: &mut [Event<'input>],
        flow: bool,
    ) -> Result<Node<'input>, DecodeError> {
        let mut sequence = SequenceBuilder::new();

        loop {
            if self.pos >= events.len() {
                break;
            }

            match &events[self.pos].kind {
                EventKind::SequenceEnd | EventKind::BlockEnd => {
                    self.pos += 1;
                    break;
                }
                EventKind::SequenceEntry | EventKind::FlowEntry => {
                    self.pos += 1;
                    if let Some(item) = self.decode_sequence_item(events, flow)? {
                        sequence.push(item);
                    }
                }
                EventKind::MappingEnd => {
                    self.pos += 1;
                    break;
                }
                EventKind::StreamEnd | EventKind::DocumentEnd | EventKind::DocumentStart => {
                    break;
                }
                _ => {
                    // A bare node with no entry marker: the first element of a
                    // flow sequence, or (for block sequences) content the
                    // scanner attached here (multiline scalars, tab separation).
                    let start_pos = self.pos;
                    if let Some(item) = self.decode_sequence_item(events, flow)? {
                        sequence.push(item);
                    } else {
                        break;
                    }
                    if self.pos <= start_pos {
                        break;
                    }
                }
            }
        }

        Ok(sequence.finish(&mut self.signing))
    }

    /// Decode one sequence element. In a flow sequence, `key: value` is a
    /// single-pair mapping (`[a: b]` is `[{a: b}]`), so a `:` following the node
    /// is consumed and the pair wrapped in a mapping.
    fn decode_sequence_item(
        &mut self,
        events: &mut [Event<'input>],
        flow: bool,
    ) -> Result<Option<Node<'input>>, DecodeError> {
        // An empty block entry (the next event is a sibling `-` or the
        // sequence's end) is null. Returning here keeps `decode_node` from
        // absorbing the sibling `-` as a nested sequence (`- # empty\n- b`).
        if !flow
            && self.pos < events.len()
            && matches!(
                events[self.pos].kind,
                EventKind::SequenceEntry
                    | EventKind::SequenceEnd
                    | EventKind::MappingEnd
                    | EventKind::BlockEnd
            )
        {
            return Ok(Some(self.signing.null()));
        }
        // A `Key` marker (the scanner's detection of `[a: b]` or an explicit
        // `[? a : b]`) introduces a single-pair mapping element.
        if flow && self.pos < events.len() && matches!(events[self.pos].kind, EventKind::Key { .. })
        {
            let key_span = events[self.pos].span;
            self.pos += 1;
            let key = self.decode_node(events, false)?;
            let mut key = self.or_null(key);
            if self.pos < events.len() && matches!(events[self.pos].kind, EventKind::Value) {
                self.pos += 1;
            }
            let val = self.decode_node(events, false);
            let val = crate::stack::release_on_error(val, [&mut key.value])?;
            let mut val = self.or_null(val);
            self.reject_complex_key(&mut key, &mut val, key_span)?;
            return Ok(Some(self.signing.single_pair(key, val)));
        }
        let key_span = events.get(self.pos).map(|e| e.span).unwrap_or_default();
        // An implicit single-pair mapping whose key is empty (`[: v]`): the `:`
        // has no preceding node, so `decode_node` stops on the `Value` without
        // consuming it. The key is null and the `Value` branch below builds the
        // pair. Distinguish this from a genuine end (where `decode_node` also
        // returns `None`) by checking for the `Value` marker first.
        let mut key =
            if flow && self.pos < events.len() && matches!(events[self.pos].kind, EventKind::Value)
            {
                self.signing.null()
            } else {
                match self.decode_node(events, false)? {
                    Some(key) => key,
                    None => return Ok(None),
                }
            };
        // Implicit single-pair mapping with no `Key` marker (e.g. an anchored
        // key `[&c c: d]`): a `:` follows the node.
        if flow && self.pos < events.len() && matches!(events[self.pos].kind, EventKind::Value) {
            self.pos += 1;
            let val = self.decode_node(events, false);
            let val = crate::stack::release_on_error(val, [&mut key.value])?;
            let mut val = self.or_null(val);
            self.reject_complex_key(&mut key, &mut val, key_span)?;
            return Ok(Some(self.signing.single_pair(key, val)));
        }
        Ok(Some(key))
    }

    fn decode_block_sequence(
        &mut self,
        events: &mut [Event<'input>],
    ) -> Result<Node<'input>, DecodeError> {
        let mut sequence = SequenceBuilder::new();

        loop {
            if self.pos >= events.len() {
                break;
            }

            match &events[self.pos].kind {
                EventKind::SequenceEntry => {
                    self.pos += 1;
                    // An empty entry (next is a sibling `-`, the end, or a sibling
                    // mapping key) is null, not a nested node absorbing it. `Key`
                    // belongs here for the indentless case: an empty entry whose
                    // sibling mapping key sits at the sequence's own column dedents
                    // straight to a `Key` with no `BlockEnd` (the sequence shares
                    // the mapping's level), e.g. `9:\n-\nq:` is `{9: [null], q: null}`.
                    // `Value` is the same case with an empty sibling key, which the
                    // scanner gives no `Key` token: `k:\n-\n: v` is
                    // `{k: [null], null: v}`. A non-empty `- key: val` or `- : val`
                    // entry opens with `MappingStart`, not a bare `Key` or `Value`,
                    // so this never swallows real content.
                    if self.pos < events.len()
                        && matches!(
                            events[self.pos].kind,
                            EventKind::SequenceEntry
                                | EventKind::SequenceEnd
                                | EventKind::MappingEnd
                                | EventKind::BlockEnd
                                | EventKind::Key { .. }
                                | EventKind::Value
                        )
                    {
                        sequence.push(self.signing.null());
                    } else if let Some(item) = self.decode_node(events, false)? {
                        sequence.push(item);
                    }
                }
                EventKind::BlockEnd => {
                    // An implicit block sequence (no `SequenceStart` of its own)
                    // sits at the same indent as its parent mapping key, so it
                    // shares that mapping's block level: the `BlockEnd` ending the
                    // level belongs to the mapping. Break without consuming it, so
                    // the enclosing mapping closes itself; consuming it here would
                    // strand the mapping and mis-read a following sibling entry.
                    break;
                }
                EventKind::MappingEnd => {
                    self.pos += 1;
                    break;
                }
                EventKind::StreamEnd | EventKind::DocumentEnd | EventKind::DocumentStart => {
                    break;
                }
                _ => break,
            }
        }

        Ok(sequence.finish(&mut self.signing))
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
        let tagged = |tag: &str| {
            Value::Tagged(
                tag.to_owned(),
                Box::new(Value::Sequence(vec![s("a"), s("b")])),
            )
        };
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
            warnings[0].contains("duplicate mapping key 'a'"),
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
        assert!(warnings[0].contains("'yes'") && warnings[0].contains("bool in 1.1"));
        assert!(warnings[1].contains("'0777'") && warnings[1].contains("int in 1.1"));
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

    /// The signature both decoders share.
    type DecodeCollecting =
        for<'input> fn(
            &'input str,
            Schema,
            bool,
            bool,
            bool,
            bool,
            super::WarnOptions,
        ) -> Result<(Vec<Value<'input>>, Vec<String>), DecodeError>;

    /// Decode streams that anchor a value nested to the depth cap, on a
    /// thread with a 128 KiB stack (musl's default), and check each decodes
    /// or fails as it should instead of overflowing the stack. Recording such
    /// an anchor copies the value and every alias copies it again; the anchor
    /// table, a collection cut short by an error, and the merge post-pass each
    /// let go of such a copy, so every one of those steps is covered. So is
    /// every error that leaves a deep key or value in the decoder's hands: a
    /// value that fails, a refused key, and the single-document probe.
    fn decodes_deep_anchors_on_a_small_stack(decode: DecodeCollecting) {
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
                        match decode(
                            stream,
                            Schema::Yaml12,
                            *duplicates,
                            *complex,
                            false,
                            *single,
                            warn,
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
    fn debug_value_tree_matches_the_derived_debug() {
        let value = Value::Mapping(vec![
            (
                Value::Sequence(vec![Value::Int(1), Value::String("a\"b".into())]),
                Value::Tagged("!t".into(), Box::new(Value::Null)),
            ),
            (Value::Float(1.5), Value::Sequence(Vec::new())),
            (Value::Bool(true), Value::Mapping(Vec::new())),
        ]);
        assert_eq!(crate::stack::debug_value_tree(&value), format!("{value:?}"));
    }

    #[test]
    fn deep_anchors_decode_on_a_small_stack() {
        decodes_deep_anchors_on_a_small_stack(super::decode_collecting);
    }

    #[test]
    fn deep_anchors_decode_on_a_small_stack_with_the_pull_decoder() {
        decodes_deep_anchors_on_a_small_stack(super::pull::decode_collecting);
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

    /// Whether `input` repeats a mapping key, by the duplicate-key check of
    /// both decoders, in error mode and in warn mode. All four must agree.
    fn repeats_a_key(input: &str, schema: Schema) -> bool {
        let warn = super::WarnOptions {
            duplicate_keys: true,
            ..Default::default()
        };
        let mut verdicts = Vec::new();
        for decode in [super::decode_collecting, super::pull::decode_collecting] {
            let rejected = match decode(input, schema, true, false, true, false, warn) {
                Ok(_) => false,
                Err(error) if error.kind == DecodeErrorKind::DuplicateKey => true,
                Err(error) => panic!("{input:?} failed to decode: {error:?}"),
            };
            let (_, warnings) = decode(input, schema, false, false, true, false, warn)
                .unwrap_or_else(|error| panic!("{input:?} failed to decode: {error:?}"));
            verdicts.push(rejected);
            verdicts.push(!warnings.is_empty());
        }

        assert!(
            verdicts.iter().all(|&verdict| verdict == verdicts[0]),
            "{input:?}: the checks disagree: {verdicts:?}"
        );
        verdicts[0]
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
            "[1, 2]: a\n[1, 2.0]: b\n",
            "{a: 1}: x\n{a: true}: y\n",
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
            "2001-12-14: a\n'2001-12-14': b\n",
            "!t 1: a\n1: b\n",
            "!t 1: a\n!u 1: b\n",
            "[1, 2]: a\n[2, 1]: b\n",
            "[1]: a\n{1: null}: b\n",
            "[]: a\n{}: b\n",
            "{a: 1, b: 2}: x\n{b: 2, a: 1}: y\n",
            "[a, b]: 1\n['a, b']: 2\n",
            "[[a]]: 1\n[a]: 2\n",
            "!t [1]: a\n!u [1]: b\n",
            "!t [1]: a\n[1]: b\n",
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
        for decode in [super::decode_collecting, super::pull::decode_collecting] {
            let error = decode(input, Schema::Yaml12, true, false, false, false, warn)
                .expect_err("the key repeats");
            assert_eq!(error.kind, DecodeErrorKind::DuplicateKey);
            assert_eq!(
                error.message,
                "duplicate mapping key: Sequence([Float(1.0), Mapping([(String(\"a\"), Bool(true))])])"
            );
            assert_eq!((error.span.line, error.span.column), (2, 0));

            // Warn mode keeps both pairs, so the last value wins in the dict.
            let (documents, warnings) =
                decode(input, Schema::Yaml12, false, false, false, false, warn)
                    .expect("warn mode loads it");
            assert_eq!(
                warnings,
                [
                    "duplicate mapping key 'Sequence([Float(1.0), Mapping([(String(\"a\"), \
                  Bool(true))])])' at line 3, column 1; keeping the last value"
                ]
            );
            let Value::Mapping(pairs) = &documents[0] else {
                panic!("{documents:?}");
            };
            assert_eq!(pairs.len(), 2);
            assert_eq!(pairs[1].1, s("y"));
        }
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
