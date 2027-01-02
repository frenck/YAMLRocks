use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::decode::key_signature::{Collection, KeySignature, KeySignatures, SeenKeys};
use crate::decode::{DecodeError, DecodeErrorKind, HandledTags, LoadWarning};
use crate::display::shown;
use crate::fallible::{self, OutOfMemory};
use crate::parser::{
    node_start, Directives, Event, EventKind, Indicators, ParseOptions, Parser, Properties,
    TagHandles,
};
use crate::resolver::Schema;
use crate::scalar_key::{KeyEquality, ScalarKey};
use crate::scanner::{Comment, CommentText, ScalarStyle, ScanError, Span};

use super::anchors::AnchorIndex;
use super::ast::{
    BehindMarker, BlankRun, DocumentEnd, DocumentText, EmptyDocument, EmptyDocuments, FootComment,
    FootPlace, HeadComment, MarkerLinePart, NodeStyle, NodeTag, YamlNode, YamlNodeKind, FLOW_SPACE,
};
use super::data_rules::{DataReading, DataRules};
use super::emit::line_break_of;
use super::key::KeyIdentity;
use super::value::is_written_merge_key;
use crate::key_text::{Aliases, Reading, WrittenTargets};

/// Compose a YAML string into a rich AST that preserves all structure,
/// including comments reattached to their nearest nodes.
pub fn compose(input: &str) -> Result<Vec<YamlNode>, ScanError> {
    compose_with(input, ParseOptions::default())
}

/// Like [`compose`], reading the input with `options`.
pub fn compose_with(input: &str, options: ParseOptions) -> Result<Vec<YamlNode>, ScanError> {
    compose_stream_with(input, options).map(|stream| stream.roots)
}

/// A whole composed stream: its document roots, plus the empty documents of a
/// stream that has no root to carry them.
///
/// Every empty document normally rides on a neighbouring root (see
/// [`EmptyDocuments`]). A stream of nothing but empty documents (`---\n---\n`,
/// `%YAML 1.2\n---\n`, `--- # note\n`) has no root, so they are kept here
/// instead, and [`emit_rootless_stream`] writes them back.
///
/// [`emit_rootless_stream`]: super::emit::emit_rootless_stream
#[derive(Debug, Clone, Default)]
pub struct ComposedStream {
    /// The root of each document with content, in source order.
    pub roots: Vec<YamlNode>,
    /// The empty documents of a stream without a single root, as verbatim
    /// source text. Always empty when there are roots.
    pub empty_documents: Vec<EmptyDocument>,
    /// Whether a stream without a root started with a byte order mark. A root
    /// records that itself ([`YamlNode::leading_bom`]).
    pub leading_bom: bool,
    /// The source of a stream without a single document, behind its byte order
    /// mark: comment lines and blank lines, which no node is there to carry.
    /// Empty for any other stream.
    pub text_without_documents: String,
}

/// Like [`compose_with`], keeping the empty documents of a stream that has no
/// root (see [`ComposedStream`]).
pub fn compose_stream_with(
    input: &str,
    options: ParseOptions,
) -> Result<ComposedStream, ScanError> {
    Composer::new(input, 0, options, None)
        .map_err(ScanError::from)?
        .compose(false)
        .map_err(grammar_error)?
        .into_stream()
        .map_err(ScanError::from)
}

/// A composed stream with what the composer learned on the way, for each
/// entry point to take what it hands out. Its comments are attached already.
struct Composition<'input> {
    nodes: Vec<YamlNode>,
    state: ComposeState<'input>,
    had_bom: bool,
}

impl<'input> Composition<'input> {
    /// Attach `comments` to the composed `nodes`, and record a leading byte
    /// order mark on the first root.
    fn new(
        mut nodes: Vec<YamlNode>,
        mut comments: Vec<Comment>,
        state: ComposeState<'input>,
        had_bom: bool,
    ) -> Result<Self, OutOfMemory> {
        retain_node_comments(&mut comments, &state.empty_document_ranges);
        let claimed = attach_comments(&mut nodes, &comments, &state)?;
        // Only a round-trip document is ever written back. A read that hands
        // the documents over as data has no use for their text.
        if state.data.is_none() {
            attach_document_texts(&mut nodes, &state, &comments, &claimed)?;
        }
        mark_leading_bom(&mut nodes, had_bom);
        Ok(Self {
            nodes,
            state,
            had_bom,
        })
    }

    /// The stream with the empty documents of a stream without a root, or
    /// the text of one without any document.
    fn into_stream(self) -> Result<ComposedStream, OutOfMemory> {
        let empty_documents = self.state.rootless_empty_documents;
        let text_without_documents = if self.nodes.is_empty() && empty_documents.is_empty() {
            let text = self.state.input;
            fallible::copy_text(text.strip_prefix('\u{FEFF}').unwrap_or(text))?
        } else {
            String::new()
        };

        Ok(ComposedStream {
            leading_bom: self.nodes.is_empty() && self.had_bom,
            roots: self.nodes,
            empty_documents,
            text_without_documents,
        })
    }

    /// Each document with the range of the stream its verbatim source is, which
    /// runs up to where the next document starts.
    fn into_documents_with_source(self) -> Result<Vec<(YamlNode, Range<usize>)>, OutOfMemory> {
        let input = self.state.input;
        // A document without a `---` starts at its first key or dash. The
        // indentation in front of that belongs to it: without it, its first
        // line would not line up with the ones below.
        let starts = self.state.document_starts.iter();
        let mut starts = fallible::gather(starts.map(|&start| {
            let before = input[..start].trim_end_matches(' ');
            let indented = before.is_empty() || before.ends_with(['\n', '\r']);
            if indented {
                before.len()
            } else {
                start
            }
        }))?;
        fallible::push(&mut starts, input.len())?;
        let documents = self.nodes.into_iter().zip(starts.windows(2));
        fallible::collect(documents.map(|(mut node, range)| {
            // Each document stands alone here, with its own source to
            // replay, so the text it holds as part of the stream goes.
            node.set_document_text(None);
            Ok((node, range[0]..range[1]))
        }))
    }
}

/// Drop the comments that sit inside an empty document kept as verbatim text
/// (see [`EmptyDocuments`]). That text replays them already; attached to a node
/// as well, they would be emitted twice, and in the wrong document.
fn retain_node_comments(comments: &mut Vec<Comment>, empty_document_ranges: &[(usize, usize)]) {
    if empty_document_ranges.is_empty() {
        return;
    }

    // Both lists are in source order, so one cursor walks the ranges alongside
    // the comments: a range that ends at or before a comment ends before every
    // later comment too.
    let mut ranges = empty_document_ranges.iter().peekable();
    comments.retain(|comment| {
        let offset = comment.span.offset;
        while ranges.next_if(|&&(_, end)| end <= offset).is_some() {}

        !ranges
            .peek()
            .is_some_and(|&&(start, end)| (start..end).contains(&offset))
    });
}

/// Give each root of `nodes` its source text (see [`DocumentText`]), split
/// where the comment walk split the stream: `claimed` is the range of
/// `comments` each root took.
///
/// A root's text ends with the line of its `...`, and without one with the
/// line its content ends on. Past it, up to the next root, are only comment and
/// blank lines (and any further `...`), and the walk hands those comments to the
/// next root, so the lines go with them. A comment can still land elsewhere,
/// like an indented one below a block scalar, which the walk hands on although
/// the scalar's text runs up to it.
/// No root gets a text then: the stream is rebuilt from the tree as a whole,
/// as it always was, rather than write such a comment twice or not at all.
fn attach_document_texts(
    nodes: &mut [YamlNode],
    state: &ComposeState<'_>,
    comments: &[Comment],
    claimed: &[std::ops::Range<usize>],
) -> Result<(), OutOfMemory> {
    let extents = &state.document_extents;
    if nodes.is_empty() || nodes.len() != extents.len() || claimed.len() != extents.len() {
        return Ok(());
    }

    // The emitter writes `\n`, for the documents it rebuilds and for the
    // `...` and directives between them, which the writer turns into the
    // line break the stream ends its lines with (see `with_line_break`).
    // A stream that mixes them has none to turn them into: kept texts next
    // to rebuilt documents would mix them more, so it is rebuilt as a whole,
    // all of it in `\n`.
    if line_break_of(state.input).is_none() {
        return Ok(());
    }

    // Where each root's text starts and ends: one runs on where the one
    // before it ends, and the last one up to the empty documents after it.
    let mut bounds = fallible::with_capacity(extents.len())?;
    let mut start = state.line_starts[0];
    for (index, extent) in extents.iter().enumerate() {
        let end = match extents.get(index + 1) {
            Some(next) => own_end(state, extent, next.lead_end),
            None => state.stream_tail,
        };
        let ordered = start <= extent.lead_end
            && extent.lead_end <= extent.own_start
            && extent.own_start <= end;
        if !ordered {
            return Ok(());
        }
        bounds.push(start..end);
        start = end;
    }

    let split_holds = claimed.iter().zip(&bounds).all(|(taken, bound)| {
        comments[taken.clone()]
            .iter()
            .all(|comment| bound.contains(&comment.span.offset))
    });
    if !split_holds {
        return Ok(());
    }

    let input = state.input;
    for ((node, extent), bound) in nodes.iter_mut().zip(extents).zip(&bounds) {
        node.set_document_text(Some(Box::new(DocumentText {
            lead: fallible::copy_text(&input[bound.start..extent.lead_end])?,
            own: fallible::copy_text(&input[extent.own_start..bound.end])?,
            own_end: bound.end,
            own_ends_document: extent.end_marker.is_some(),
        })));
    }
    Ok(())
}

/// Where the text of the root `extent` describes ends, when the next root's
/// lead ends at `limit`: past the line of its `...`. Without one, past the line
/// its content ends on, and before the comment and blank lines that lead up to
/// `limit`.
fn own_end(state: &ComposeState<'_>, extent: &DocumentExtent, limit: usize) -> usize {
    let input = state.input;
    let line_starts = &state.line_starts;

    if let Some(marker) = extent.end_marker {
        return line_starts
            .get(marker.line as usize + 1)
            .copied()
            .unwrap_or(input.len());
    }

    // The start of the line after the one the content ends on. Content that
    // ends with its line break, as a block scalar does, ends right there.
    let after_content = line_starts
        .get(line_starts.partition_point(|&line_start| line_start < extent.content_end))
        .copied()
        .unwrap_or(input.len());
    let floor = after_content.max(extent.own_start);

    let mut end = limit;
    while end > floor {
        let line = line_starts.partition_point(|&line_start| line_start < end) - 1;
        let line_start = line_starts[line];
        if line_start < floor || !is_lead_line(&input[line_start..end]) {
            break;
        }
        end = line_start;
    }
    end
}

/// Whether `line` (with its line break) can stand between two documents
/// without a `...`: a blank line or a comment line.
fn is_lead_line(line: &str) -> bool {
    let content = line.trim_start_matches([' ', '\t']);
    content.starts_with(['\n', '\r', '#']) || content.is_empty()
}

/// The byte offset where the source line holding `offset` begins: just past the
/// last line break (`\n`, or a lone `\r`) before it, or the start of the input.
fn line_start_of(input: &str, offset: usize) -> usize {
    input[..offset]
        .rfind(['\n', '\r'])
        .map_or(0, |line_break| line_break + 1)
}

/// How many line breaks `text` holds, counted as the scanner counts them: `\n`,
/// a lone `\r`, and `\r\n` are one break each.
fn count_line_breaks(text: &str) -> u32 {
    let carriage_returns = text.matches('\r').count();
    let line_feeds = text.matches('\n').count();
    let crlf_pairs = text.matches("\r\n").count();
    (carriage_returns + line_feeds - crlf_pairs) as u32
}

/// Record a stream-leading byte order mark on the first document root so the
/// round-trip emitter can restore it. No-op for a stream without one (or an
/// empty stream).
fn mark_leading_bom(nodes: &mut [YamlNode], had_bom: bool) {
    if had_bom {
        if let Some(first) = nodes.first_mut() {
            first.set_leading_bom(true);
        }
    }
}

/// Like [`compose`], but every explicit `---` yields a document even when empty
/// (a trailing or lone `---` becomes a null node), matching PyYAML's
/// `safe_load_all` document count. Used by the multi-document annotated path
/// (`loads_all`). The round-trip document uses [`compose`] instead, which gives
/// an empty document no node of its own: a neighbouring root carries it as
/// verbatim text (see [`EmptyDocuments`]), so the document's API sees only the
/// documents with content while a re-emit keeps every one.
pub fn compose_all(input: &str, options: ParseOptions) -> Result<Vec<YamlNode>, ScanError> {
    compose_all_reading(input, options, None).map_err(grammar_error)
}

/// Like [`compose_all`], holding every document to the decoder's data `rules`
/// (see [`DataRules`]), for a load that hands the documents over as data. An
/// error is the one the decoder reports for the same input, kind included.
pub fn compose_all_data(
    input: &str,
    options: ParseOptions,
    rules: DataRules,
) -> Result<Vec<YamlNode>, DecodeError> {
    compose_all_reading(input, options, Some(DataReading::new(rules)))
}

fn compose_all_reading(
    input: &str,
    options: ParseOptions,
    data: Option<DataReading>,
) -> Result<Vec<YamlNode>, DecodeError> {
    let composition = Composer::new(input, 0, options, data)?.compose(true)?;
    Ok(composition.nodes)
}

/// Compose every document together with the range of `input` its verbatim source
/// is. Boundaries come from the parser's document/directive events, never from
/// scanning lines.
pub fn compose_all_with_source(
    input: &str,
    options: ParseOptions,
) -> Result<Vec<(YamlNode, Range<usize>)>, ScanError> {
    Composer::new(input, 0, options, None)
        .map_err(ScanError::from)?
        .compose(true)
        .map_err(grammar_error)?
        .into_documents_with_source()
        .map_err(ScanError::from)
}

/// A block scalar's source slice without the indentation of the line after it.
///
/// The scanner reads past a block scalar's last line break into the next
/// line's indentation to see that the scalar ended, so the event span (like
/// PyYAML's `end_mark`) includes those spaces. Replaying them verbatim would put
/// a whitespace-only line before the next key, since the emitter writes its own
/// indentation.
///
/// Only trimmed when more input follows (`followed`): then the spaces after the
/// last line break (`\n` or a lone `\r`, both YAML line breaks) are the next
/// token's indentation. At the end of the input there is no next token, and an
/// over-indented whitespace-only last line can be the scalar's own content
/// (`|+` keeps it), so the slice stays verbatim.
fn without_next_line_indent(raw: &str, followed: bool) -> &str {
    if !followed {
        return raw;
    }

    match raw.rfind(['\n', '\r']) {
        Some(line_break)
            if raw[line_break + 1..]
                .bytes()
                .all(|byte| byte == b' ' || byte == b'\t') =>
        {
            &raw[..=line_break]
        }
        _ => raw,
    }
}

/// Compose with an explicit `file_id` stamped on every span, for include
/// resolution and source-file tracking.
pub fn compose_with_file_id(
    input: &str,
    file_id: u32,
    options: ParseOptions,
) -> Result<Vec<YamlNode>, ScanError> {
    compose_file_reading(input, file_id, options, None).map_err(grammar_error)
}

/// Like [`compose_with`], holding the document to the decoder's data `rules`
/// (see [`DataRules`]), for a load that hands it over as data. An error is the
/// one the decoder reports for the same input, kind included.
pub fn compose_data(
    input: &str,
    options: ParseOptions,
    rules: DataRules,
) -> Result<Vec<YamlNode>, DecodeError> {
    compose_file_reading(input, 0, options, Some(DataReading::new(rules)))
}

fn compose_file_reading(
    input: &str,
    file_id: u32,
    options: ParseOptions,
    data: Option<DataReading>,
) -> Result<Vec<YamlNode>, DecodeError> {
    let composition = Composer::new(input, file_id, options, data)?.compose(false)?;
    Ok(composition.nodes)
}

/// A composer error as the grammar error it is. Only a read under
/// [`DataRules`] reports any other kind, so a plain composition loses nothing.
fn grammar_error(error: DecodeError) -> ScanError {
    if error.kind == DecodeErrorKind::OutOfMemory {
        return OutOfMemory.into();
    }
    ScanError::new(error.message, error.span)
}

/// Reject any block/flow mapping in the composed AST that repeats a key, the
/// AST-path equivalent of the fast decoder's `OPT_DUPLICATE_KEYS_ERROR`. The
/// merge key `<<` is exempt, matching the fast path. Keys are compared by their
/// resolved value, so `1` and `"1"` are distinct but `1` and `0x1` are not.
/// With `resolve_timestamps` set, a plain timestamp key compares by the
/// date or datetime it reads as, so two spellings of one instant repeat.
///
/// `schema` is the one the load's options select; a document root with a
/// `%YAML` directive of its own reads its keys under the schema that picks
/// (see [`YamlNode::document_schema`]), as the fast decoder does.
///
/// A custom tag nothing in `handled` handles is transparent, so `!t a`
/// repeats `a`, as it does once the mapping is a `dict`.
pub fn check_duplicate_keys(
    nodes: &[YamlNode],
    schema: Schema,
    resolve_timestamps: bool,
    handled: HandledTags<'_>,
) -> Result<(), ScanError> {
    let mut signer = KeySigner::new(schema, resolve_timestamps, handled);
    for node in nodes {
        signer.start_document(node);
        if let Some(key) = first_repeated_key(node, &mut signer, NanKeys::Repeat)? {
            return Err(ScanError::new(
                format!("duplicate mapping key: {}", signer.key_text(key)),
                key.span,
            ));
        }
    }
    Ok(())
}

/// The text of the first key in the tree `dumps` is about to write that is
/// written as an earlier key of its mapping, read back the way `reading` says.
///
/// Every custom tag is part of the key, so `!a 1` and `1` are two. A NaN is
/// never a repeat: Python keeps each apart, so none hides another.
pub(crate) fn repeated_key_in_tree(
    root: &YamlNode,
    reading: Reading,
) -> Result<Option<String>, OutOfMemory> {
    let mut signer = KeySigner::new(reading.schema, reading.resolve_timestamps, HandledTags::All);
    signer.start_document(root);
    let key = first_repeated_key(root, &mut signer, NanKeys::Distinct)?;
    Ok(key.map(|key| signer.key_text(key)))
}

/// The text of the first of `keys`, those of one mapping `dumps` is about to
/// write, that is written as an earlier one: [`repeated_key_in_tree`] for keys
/// that hold no alias.
pub(crate) fn repeated_written_key(
    keys: &[YamlNode],
    reading: Reading,
) -> Result<Option<String>, OutOfMemory> {
    let mut signer = KeySigner::new(reading.schema, reading.resolve_timestamps, HandledTags::All);
    let mut seen = SeenKeys::default();
    seen.try_reserve(keys.len())?;
    for key in keys {
        if signer.repeats(key, &mut seen, NanKeys::Distinct)? {
            return Ok(Some(signer.key_text(key)));
        }
    }
    Ok(None)
}

/// Whether a second NaN key repeats the first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NanKeys {
    Repeat,
    Distinct,
}

/// The first key under `node` that repeats an earlier key of its mapping.
fn first_repeated_key<'tree>(
    node: &'tree YamlNode,
    signer: &mut KeySigner<'tree>,
    nan_keys: NanKeys,
) -> Result<Option<&'tree YamlNode>, OutOfMemory> {
    // Grow the native stack on demand: this recurses once per nesting level over
    // attacker-controlled AST depth (bounded by the parser's MAX_DEPTH), so a
    // small thread stack could otherwise overflow. See [`crate::stack`].
    crate::stack::guard(|| first_repeated_key_inner(node, signer, nan_keys))
}

fn first_repeated_key_inner<'tree>(
    node: &'tree YamlNode,
    signer: &mut KeySigner<'tree>,
    nan_keys: NanKeys,
) -> Result<Option<&'tree YamlNode>, OutOfMemory> {
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            // A `HashSet` of key signatures gives O(1) membership; a linear scan
            // made a large mapping quadratic. `<<` is exempt and never recorded.
            let mut seen = SeenKeys::default();
            seen.try_reserve(pairs.len())?;
            for (key, val) in pairs {
                if signer.repeats(key, &mut seen, nan_keys)? {
                    return Ok(Some(key));
                }
                for node in [key, val] {
                    if let Some(repeat) = first_repeated_key(node, signer, nan_keys)? {
                        return Ok(Some(repeat));
                    }
                }
            }
            Ok(None)
        }
        YamlNodeKind::Sequence(items) => {
            for item in items {
                if let Some(repeat) = first_repeated_key(item, signer, nan_keys)? {
                    return Ok(Some(repeat));
                }
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

/// Collect a non-fatal diagnostic for every repeated mapping key, the warn-mode
/// counterpart to [`check_duplicate_keys`]: it walks the whole tree rather than
/// stopping at the first duplicate, and never errors. The caller emits them
/// through Python logging.
/// Each document root reads its keys under its own schema, and custom tags
/// in `handled` stay part of a key, as there.
pub fn collect_duplicate_keys(
    nodes: &[YamlNode],
    schema: Schema,
    resolve_timestamps: bool,
    handled: HandledTags<'_>,
) -> Result<Vec<LoadWarning>, OutOfMemory> {
    let mut signer = KeySigner::new(schema, resolve_timestamps, handled);
    let mut out = Vec::new();
    for node in nodes {
        signer.start_document(node);
        collect_node_duplicate_keys(node, &mut signer, &mut out)?;
    }
    Ok(out)
}

fn collect_node_duplicate_keys<'tree>(
    node: &'tree YamlNode,
    signer: &mut KeySigner<'tree>,
    out: &mut Vec<LoadWarning>,
) -> Result<(), OutOfMemory> {
    // Grow the native stack on demand (see `first_repeated_key`); this
    // recurses over attacker-controlled AST depth.
    crate::stack::guard(|| collect_node_duplicate_keys_inner(node, signer, out))
}

fn collect_node_duplicate_keys_inner<'tree>(
    node: &'tree YamlNode,
    signer: &mut KeySigner<'tree>,
    out: &mut Vec<LoadWarning>,
) -> Result<(), OutOfMemory> {
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            // `HashSet` membership is O(1); a linear scan made a large mapping
            // quadratic. `<<` is exempt and never recorded.
            let mut seen = SeenKeys::default();
            seen.try_reserve(pairs.len())?;
            for (key, val) in pairs {
                let signature = signer.signature(key)?;
                if !signer.is_merge_directive(key) && !seen.insert(signature) {
                    out.push(LoadWarning::duplicate_key(&signer.key_text(key), key.span));
                }
                collect_node_duplicate_keys(key, signer, out)?;
                collect_node_duplicate_keys(val, signer, out)?;
            }
        }
        YamlNodeKind::Sequence(items) => {
            for item in items {
                collect_node_duplicate_keys(item, signer, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Collect a diagnostic for every plain scalar whose resolved type differs
/// between YAML 1.1 and 1.2 (the 1.1-only constructs a migration must find), for
/// the caller to emit through Python logging. The AST-path counterpart to the
/// fast decoder's per-scalar check; both share [`crate::resolver::yaml_11_divergence`].
///
/// `schema` is the one the load's options select. Only the documents that
/// read under a 1.1 schema, by those options or by their own `%YAML`
/// directive, have anything to report.
pub fn collect_yaml_11_divergences(nodes: &[YamlNode], schema: Schema) -> Vec<LoadWarning> {
    let mut out = Vec::new();
    for node in nodes {
        let document_schema = node.document_schema(schema);
        if document_schema.is_yaml_11() {
            collect_node_divergences(node, document_schema, &mut out);
        }
    }
    out
}

fn collect_node_divergences(node: &YamlNode, schema: Schema, out: &mut Vec<LoadWarning>) {
    match &node.kind {
        YamlNodeKind::Scalar(text, style) => {
            if let Some((t11, t12)) =
                crate::resolver::yaml_11_divergence(schema, text, *style, node.resolved_tag())
            {
                out.push(LoadWarning::yaml_11(text, t11, t12, node.span));
            }
        }
        // Grow the native stack on demand: a collection recurses once per
        // nesting level over attacker-controlled depth. See [`crate::stack`].
        YamlNodeKind::Mapping(pairs) => crate::stack::guard(|| {
            for (key, val) in pairs {
                collect_node_divergences(key, schema, out);
                collect_node_divergences(val, schema, out);
            }
        }),
        YamlNodeKind::Sequence(items) => crate::stack::guard(|| {
            for item in items {
                collect_node_divergences(item, schema, out);
            }
        }),
        YamlNodeKind::Null | YamlNodeKind::Alias(_) => {}
    }
}

/// What a mapping key is or holds that can keep it and a key with the same
/// signature apart in the loaded data.
#[derive(Clone, Copy, Default)]
pub(crate) struct KeyTraits {
    /// A NaN, which equals no other NaN in Python.
    pub(crate) nan: bool,
    /// A node under a custom tag the caller handles, so what the key becomes
    /// is not known here.
    pub(crate) handled_tag: bool,
}

impl KeyTraits {
    /// What two parts of one key hold together.
    fn and(self, other: Self) -> Self {
        Self {
            nan: self.nan || other.nan,
            handled_tag: self.handled_tag || other.handled_tag,
        }
    }
}

/// Signs the mapping keys of one composed tree, for the duplicate-key checks
/// and for the schema validator, which reads the keys the loaded data has.
///
/// A scalar signs by its [`ScalarKey`], read as a round-trip lookup reads it
/// ([`KeyIdentity::read`]), so equal keys collide and differently-typed keys
/// (`1` vs `"1"`) do not. Numeric keys collapse the way Python's `dict` does
/// (`1`, `1.0`, and `True` are one key), so the check catches a collision
/// that only appears once the mapping becomes a `dict`.
///
/// A collection is signed from its children's signatures (see
/// [`KeySignatures`]), once: its signature is remembered by the node's
/// address, so a mapping inside a key reuses what signing the key worked out
/// instead of walking the same levels again. The tree stays borrowed for as
/// long as the signer lives, so an address names the same node throughout.
///
/// An alias is the very node its anchor names, so it signs as that node: `*k`
/// repeats the key `&k [a]`, as it does for the fast decoder, which reads the
/// alias as a copy of its anchor's value.
pub(crate) struct KeySigner<'tree> {
    /// The schema the load's options select.
    options_schema: Schema,
    /// The schema of the document being signed: the options' one, or the
    /// one its own `%YAML` directive picks.
    schema: Schema,
    /// Read a plain, untagged timestamp as the date or datetime the value
    /// conversion gives Python, rather than as a string.
    resolve_timestamps: bool,
    /// The custom tags the caller handles. Any other custom tag is
    /// transparent to a key's identity.
    handled: HandledTags<'tree>,
    signatures: KeySignatures<'tree>,
    /// How the scalars being signed compare: by type and value inside a node
    /// under a handled tag, as Python compares them anywhere else.
    equality: KeyEquality,
    /// The signature of every collection signed so far, and of every node an
    /// alias led to, by its address and how it compares: a mapping inside a
    /// key under a handled tag checks its own keys the way its `dict` does.
    signed: HashMap<(*const YamlNode, KeyEquality), KeySignature>,
    /// The alias targets being signed right now, to end at one that holds
    /// itself.
    signing: HashSet<(*const YamlNode, KeyEquality)>,
    /// The traits of every node asked about so far (see
    /// [`KeySigner::key_traits`]).
    traits: HashMap<*const YamlNode, KeyTraits, ahash::RandomState>,
    /// The document whose keys are being signed. Anchors never reach across
    /// a document boundary, so its aliases resolve against it alone.
    document: Option<&'tree YamlNode>,
    /// Which definition each alias of `document` refers to. Built the first
    /// time a key holds an alias: most documents have none, and they never
    /// pay for the walk that builds it.
    anchors: Option<AnchorIndex<'tree>>,
    /// The message text of every alias target put into words so far, so a
    /// key that repeats an alias, whole or nested, writes its target once
    /// instead of once per warning.
    written_targets: WrittenTargets,
}

impl<'tree> KeySigner<'tree> {
    pub(crate) fn new(
        schema: Schema,
        resolve_timestamps: bool,
        handled: HandledTags<'tree>,
    ) -> Self {
        Self {
            options_schema: schema,
            schema,
            resolve_timestamps,
            handled,
            signatures: KeySignatures::default(),
            equality: KeyEquality::Python,
            signed: HashMap::new(),
            signing: HashSet::new(),
            traits: HashMap::default(),
            document: None,
            anchors: None,
            written_targets: WrittenTargets::default(),
        }
    }

    /// Start signing the keys of the document `root`.
    pub(crate) fn start_document(&mut self, root: &'tree YamlNode) {
        self.schema = root.document_schema(self.options_schema);
        self.document = Some(root);
        self.anchors = None;
        self.written_targets.clear();
    }

    /// The node the alias `alias` refers to: the nearest definition of its
    /// name before it, as the value conversion resolves it.
    fn alias_target(&mut self, alias: &YamlNode) -> Option<&'tree YamlNode> {
        let document = self.document?;
        self.anchors
            .get_or_insert_with(|| AnchorIndex::build(std::slice::from_ref(document)))
            .target(alias)
    }

    /// Whether `key` is a merge directive, which a mapping may repeat: a
    /// plain `<<` or a `!!merge` key, written there or reached through an
    /// alias. Decided on the node and not on its signature: a quoted `"<<"`
    /// or a custom-tagged `!t <<` signs the same as `<<` but is an ordinary
    /// key, and repeating it is a duplicate.
    fn is_merge_directive(&mut self, key: &YamlNode) -> bool {
        if matches!(key.kind, YamlNodeKind::Alias(_)) {
            return self.alias_target(key).is_some_and(is_written_merge_key);
        }

        is_written_merge_key(key)
    }

    /// Whether `key` repeats one of the keys of its mapping `seen` so far. It is
    /// added to them, unless it is a merge directive.
    fn repeats(
        &mut self,
        key: &'tree YamlNode,
        seen: &mut SeenKeys,
        nan_keys: NanKeys,
    ) -> Result<bool, OutOfMemory> {
        let signature = self.signature(key)?;
        if self.is_merge_directive(key) || seen.insert(signature) {
            return Ok(false);
        }

        Ok(nan_keys == NanKeys::Repeat || !self.key_traits(key).nan)
    }

    /// A repeated `key` as message text, read the way it was signed: an alias
    /// shows the value it stands for. Signing a key that holds an alias built
    /// the anchor index, so it is there to read.
    fn key_text(&self, key: &YamlNode) -> String {
        let aliases = self.anchors.as_ref().map(|index| Aliases {
            index,
            written: &self.written_targets,
        });
        crate::key_text::node_key_text(key, self.schema, self.resolve_timestamps, aliases)
    }

    /// The signature of `node`, a mapping key or part of one.
    ///
    /// It compares the way Python does, except under a tag a handler resolves:
    /// the handler runs on what is in there as written, so that compares by
    /// type, as it does for the fast decoder.
    pub(crate) fn signature(&mut self, node: &'tree YamlNode) -> Result<KeySignature, OutOfMemory> {
        if matches!(node.kind, YamlNodeKind::Alias(_)) {
            if let Some(target) = self.alias_target(node) {
                return self.target_signature(target);
            }
        }
        let memo = (std::ptr::from_ref(node), self.equality);
        if let Some(&signature) = self.signed.get(&memo) {
            return Ok(signature);
        }

        let signature = self.sign(node)?;

        // The rest are cheap to sign again, and most keys are scalars, so only
        // collections are remembered.
        if matches!(
            node.kind,
            YamlNodeKind::Sequence(_) | YamlNodeKind::Mapping(_)
        ) {
            fallible::insert(&mut self.signed, memo, signature)?;
        }
        Ok(signature)
    }

    /// Work out the signature of `node`, whether it is remembered or not.
    fn sign(&mut self, node: &'tree YamlNode) -> Result<KeySignature, OutOfMemory> {
        // A custom tag nothing handles is dropped from the value, so it is not
        // part of the key: `!t a` repeats `a`. A handled one is, since the
        // handler decides what the key becomes: `!a 5` and `!b 5` are two
        // keys, as they are for the fast decoder.
        let signature = match self.handled_tag(node) {
            Some(tag) => {
                let outer = std::mem::replace(&mut self.equality, KeyEquality::SameType);
                let untagged = self.untagged_signature(node);
                self.equality = outer;
                self.signatures
                    .collection(Collection::Tagged(tag.to_owned(), untagged?))?
            }
            None => self.untagged_signature(node)?,
        };

        Ok(signature)
    }

    /// The signature of the string `text`, for a key no node holds.
    pub(crate) fn text_signature(&mut self, text: &str) -> Result<KeySignature, OutOfMemory> {
        self.signatures
            .scalar(ScalarKey::Str(fallible::copy_text(text)?.into()))
    }

    /// The signature of `node` without its tag.
    fn untagged_signature(&mut self, node: &'tree YamlNode) -> Result<KeySignature, OutOfMemory> {
        match &node.kind {
            // A key can be as deep as the document, so grow the native stack on
            // the way down. See [`crate::stack`].
            YamlNodeKind::Sequence(items) => crate::stack::guard(|| {
                let items = fallible::collect(items.iter().map(|item| self.signature(item)))?;
                self.signatures.sequence(items)
            }),
            YamlNodeKind::Mapping(pairs) => crate::stack::guard(|| {
                let mut keys_and_values = fallible::with_capacity(2 * pairs.len())?;
                for (key, value) in pairs {
                    keys_and_values.push(self.signature(key)?);
                    keys_and_values.push(self.signature(value)?);
                }
                self.signatures.mapping(keys_and_values, self.equality)
            }),
            YamlNodeKind::Scalar(..) | YamlNodeKind::Null => {
                let scalar = match KeyIdentity::read_as(node, self.reading(), self.equality) {
                    Some(KeyIdentity::Scalar(scalar)) => scalar,
                    // A merge directive is exempt from the check as a key of
                    // its own (see [`KeySigner::is_merge_directive`]). Inside
                    // a complex key it loads as the string `<<`.
                    Some(KeyIdentity::Merge) => ScalarKey::Str("<<".into()),
                    None => unreachable!("a scalar or an empty node always reads as a key"),
                };
                self.signatures.scalar(scalar)
            }
            // An alias with nothing to resolve to only repeats itself. The
            // parser rejects one, so this is a tree built some other way.
            YamlNodeKind::Alias(name) => {
                self.signatures.collection(Collection::Alias(name.clone()))
            }
        }
    }

    /// The signature of `target`, the node an alias refers to.
    ///
    /// Remembered by address whatever the node is, a scalar too: a document
    /// can alias one long scalar thousands of times, and signing it again for
    /// each would cost its length every time. So a definition is signed once
    /// however many aliases name it, and aliases nested in aliases (an alias
    /// bomb) cost one signature per definition, never their expansion.
    pub(crate) fn target_signature(
        &mut self,
        target: &'tree YamlNode,
    ) -> Result<KeySignature, OutOfMemory> {
        let memo = (std::ptr::from_ref(target), self.equality);
        if let Some(&signature) = self.signed.get(&memo) {
            return Ok(signature);
        }

        // An object `dumps` writes can hold itself (`&a [*a]`), which no parsed
        // document can. The walk ends at the alias inside it.
        self.signing.try_reserve(1)?;
        if !self.signing.insert(memo) {
            return self.signatures.collection(Collection::Alias(String::new()));
        }

        let signature = self.sign(target);
        self.signing.remove(&memo);
        let signature = signature?;
        fallible::insert(&mut self.signed, memo, signature)?;
        Ok(signature)
    }

    /// The custom tag on `node` a handler resolves, if it has one.
    fn handled_tag<'node>(&self, node: &'node YamlNode) -> Option<&'node str> {
        node.resolved_tag()
            .filter(|tag| crate::decode::is_custom_tag(tag) && self.handled.handles(tag))
    }

    /// What `node`, a mapping key or part of one, is or holds that can keep
    /// keys with one signature apart.
    ///
    /// Remembered by address for every node: a key can be as long as the
    /// document, and aliases can repeat it, whole or in other keys, thousands
    /// of times.
    pub(crate) fn key_traits(&mut self, node: &'tree YamlNode) -> KeyTraits {
        let address = std::ptr::from_ref(node);
        if let Some(&traits) = self.traits.get(&address) {
            return traits;
        }

        // For a node that holds itself (see [`KeySigner::target_signature`]).
        self.traits.insert(address, KeyTraits::default());

        // A key can be as deep as the document. See [`crate::stack`].
        let mut traits = crate::stack::guard(|| match &node.kind {
            YamlNodeKind::Alias(_) => match self.alias_target(node) {
                Some(target) => self.key_traits(target),
                None => KeyTraits::default(),
            },
            YamlNodeKind::Sequence(items) => items
                .iter()
                .map(|item| self.key_traits(item))
                .fold(KeyTraits::default(), KeyTraits::and),
            YamlNodeKind::Mapping(pairs) => pairs
                .iter()
                .flat_map(|(key, value)| [key, value])
                .map(|node| self.key_traits(node))
                .fold(KeyTraits::default(), KeyTraits::and),
            YamlNodeKind::Scalar(..) | YamlNodeKind::Null => KeyTraits {
                nan: matches!(
                    KeyIdentity::read(node, self.reading()),
                    Some(KeyIdentity::Scalar(key)) if key.is_nan()
                ),
                handled_tag: false,
            },
        });
        traits.handled_tag |= self.handled_tag(node).is_some();

        self.traits.insert(address, traits);
        traits
    }

    /// How the scalars of the document being signed read.
    fn reading(&self) -> Reading {
        Reading {
            schema: self.schema,
            resolve_timestamps: self.resolve_timestamps,
        }
    }
}

/// Reattach scanned comments to AST nodes by source position.
///
/// Comments arrive in source order. We walk the AST in document order with a
/// cursor into the comment list and apply two rules:
///
/// * A comment that sits on its own line(s) *above* a node becomes that node's
///   head comment.
/// * A comment trailing a value on the same line becomes that value's inline
///   comment. Past the closing bracket of a flow collection, that value is the
///   collection, not one of its entries.
/// * A comment above the closing bracket of a flow collection, below its last
///   entry, becomes a foot comment of that collection.
/// * A comment below a block collection, indented into it, becomes a foot
///   comment of that collection (see [`claim_foot_comments`]).
///
/// Any comments left after the walk (trailing the final node) become foot
/// comments on the last top-level node. So do those above the `...` that closes
/// a document, on the root of that document.
///
/// Returns the range of `comments` each root claimed, in order, for
/// [`attach_document_texts`] to check its split against.
fn attach_comments(
    nodes: &mut [YamlNode],
    comments: &[Comment],
    composed: &ComposeState<'_>,
) -> Result<Vec<std::ops::Range<usize>>, OutOfMemory> {
    let ComposeState {
        input,
        line_starts,
        dash_positions,
        document_extents: extents,
        ..
    } = composed;

    // Unlike comment attachment, blank-line spacing must be recorded even for a
    // document with no comments at all, so this walk always runs.
    //
    // Blank source lines are collected up front (a line is blank when it has no
    // non-whitespace content). A node's leading blank count is then the size of
    // the intersection of the gap before it with this set. The lines are the
    // scanner's (see [`build_line_starts`]: a lone `\r` ends one too), so their
    // numbers line up with the nodes' spans.
    let mut blank_lines: std::collections::HashSet<u32> = std::collections::HashSet::new();
    for (line, &start) in line_starts.iter().enumerate() {
        let end = line_starts.get(line + 1).copied().unwrap_or(input.len());
        if input[start..end].trim().is_empty() {
            fallible::insert_item(&mut blank_lines, line as u32)?;
        }
    }
    let context = CommentContext {
        comments,
        input,
        line_starts,
        blank_lines: &blank_lines,
        dash_positions,
    };
    let mut state = WalkState {
        cursor: 0,
        prev_line: None,
        text_end_line: None,
        out_of_memory: false,
    };
    let mut claimed = fallible::with_capacity(nodes.len())?;
    for (index, node) in nodes.iter_mut().enumerate() {
        let first = state.cursor;
        if let Some(extent) = extents.get(index) {
            record_opening_blank_lines(node, extent, &context, &mut state);
        }

        visit_for_comments(node, &context, &mut state, true, Intro::None);
        record_blanks_behind_value(node, Intro::None, &context, &mut state);
        if !is_block_collection(node) {
            count_comments_from_line_start(node, &comments[first..], &context);
        }
        if let Some(marker) = extents.get(index).and_then(|extent| extent.marker) {
            mark_comments_above_marker(node, marker, &comments[first..], &context);
            mark_comment_behind_marker(node, marker, &comments[first..], &mut state, &context);
        }
        if let Some(marker) = extents.get(index).and_then(|extent| extent.end_marker) {
            attach_comments_below(node, marker.line, &context, &mut state);
            record_document_end(node, marker, &context, &mut state);
        }
        claimed.push(first..state.cursor);

        if let Some(next) = extents.get(index + 1) {
            record_closing_blank_lines(node, next.lead_end, &context, &mut state);
        }
    }
    // The comments after the last root are its own, as its foot.
    if let Some(last) = claimed.last_mut() {
        last.end = comments.len();
    }
    if let Some(last) = nodes.last_mut() {
        let closed = extents
            .last()
            .is_some_and(|extent| extent.end_marker.is_some());
        if closed {
            attach_comments_below_end(last, &context, &mut state);
        } else {
            attach_comments_below(last, u32::MAX, &context, &mut state);
        }

        // The empty documents that end the stream are below it.
        let next_start = composed.stream_tail;
        if next_start < input.len() {
            record_closing_blank_lines(last, next_start, &context, &mut state);
        }
    }
    if state.out_of_memory {
        return Err(OutOfMemory);
    }
    Ok(claimed)
}

/// Give the comments below the document root `root`, above the source line
/// `end_line`, to that document as foot comments.
fn attach_comments_below(
    root: &mut YamlNode,
    end_line: u32,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) {
    let mut ceiling = u32::MAX;
    while has_comment_above(end_line, context, state) {
        // Route each trailing comment to the deepest block it is indented
        // into, so a comment at the end of a nested final block is owned
        // by that block and re-emits at its indent instead of flattening
        // to column 0 once the document is edited. A comment at the
        // document's own indent stays on the outermost node. One below
        // such a comment stays with it, see `claim_foot_comments`.
        // Left of the root itself, it is that column the next one may not
        // pass: a list at the column of its key starts where the root does.
        let comment = &context.comments[state.cursor];
        let column = comment.span.column.min(ceiling);
        let target = foot_target(&mut *root, column);
        ceiling = column.min(target.span.column);
        attach_comment_below(target, comment, context, state);
    }
}

/// Give the comments left below the `...` of the last document to its root.
/// However far they are indented, they are in no collection: the `...` ended
/// all of those.
fn attach_comments_below_end(
    root: &mut YamlNode,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) {
    while let Some(comment) = context.comments.get(state.cursor) {
        attach_comment_below(root, comment, context, state);
        if let Some(foot) = root.foot_comments_mut().last_mut() {
            foot.place = FootPlace::BelowEnd;
        }
    }
}

/// Record the `...` at `marker` that closes the document of the root `node`,
/// with the blank lines above it and what its line holds behind it. Called once
/// the walk is past the comments above it. A comment on the line goes with the
/// `...`, not with a node.
fn record_document_end(
    node: &mut YamlNode,
    marker: Span,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) {
    let blank_above = blank_run_above(marker.line, context, state);
    let behind = context.input[marker.offset + "...".len()..]
        .split(['\n', '\r'])
        .next()
        .unwrap_or_default();
    node.document_spacing_or_default().end = Some(DocumentEnd {
        blank_above,
        behind: state.copy_blanks(behind),
    });

    state.bump(marker.line);
    if has_comment_above(marker.line + 1, context, state) {
        state.cursor += 1;
    }
}

/// Count the columns of the comments above the root `node`, which is no block
/// collection, from the start of their lines, as those below it are. Its own
/// column belongs to its first line alone (see
/// [`YamlNode::blanks_at_line_start`]). `comments` starts with the first one the
/// walk gave to the root.
fn count_comments_from_line_start(
    node: &mut YamlNode,
    comments: &[Comment],
    context: &CommentContext<'_>,
) {
    let content_line = node.span.line;
    if comments
        .first()
        .is_none_or(|comment| comment.span.line >= content_line)
    {
        return;
    }

    let above = comments
        .iter()
        .take_while(|comment| comment.span.line < content_line);
    for (head, comment) in node.head_comments_mut().iter_mut().zip(above) {
        head.column_offset = column_offset(comment, 0, context);
    }
}

/// Mark the comments above the root `node` that stand above its `---`, at
/// `marker`, so they are written back there. `comments` starts with the first
/// one the walk gave to the root: those above it are its head comments, in the
/// same order. Nothing introduces a root, so none of them is anything else.
fn mark_comments_above_marker(
    node: &mut YamlNode,
    marker: Span,
    comments: &[Comment],
    context: &CommentContext<'_>,
) {
    let above_marker = comments
        .iter()
        .take_while(|comment| comment.span.line < marker.line)
        .count();
    if above_marker == 0 {
        return;
    }

    for (head, comment) in node
        .head_comments_mut()
        .iter_mut()
        .zip(&comments[..above_marker])
    {
        head.above_marker = true;
        head.column_offset = column_offset(comment, 0, context);
    }
}

/// Mark the comment above the root `node` that stands on the line of its
/// `---`, at `marker`, so it is written back there. `comments` is as for
/// [`mark_comments_above_marker`]. A comment on that line behind the content of
/// the root, or in it, is none above the root.
fn mark_comment_behind_marker(
    node: &mut YamlNode,
    marker: Span,
    comments: &[Comment],
    state: &mut WalkState,
    context: &CommentContext<'_>,
) {
    let part = node
        .document_spacing()
        .and_then(|spacing| spacing.behind_marker.as_ref())
        .map(|behind| behind.part);
    if matches!(part, None | Some(MarkerLinePart::Content)) {
        return;
    }

    let above_marker = comments
        .iter()
        .take_while(|comment| comment.span.line < marker.line)
        .count();
    let Some(comment) = comments
        .get(above_marker)
        .filter(|comment| comment.span.line == marker.line)
    else {
        return;
    };
    // An empty root has the comment behind its value, not above it.
    let Some(head) = node.head_comments_mut().get_mut(above_marker) else {
        return;
    };
    head.behind_marker = true;
    head.column_offset = 0;

    if part == Some(MarkerLinePart::Properties) {
        let before = &context.input[..comment.span.offset];
        let blanks = &before[before.trim_end_matches([' ', '\t']).len()..];
        let blanks = state.copy_blanks(blanks);
        if let Some(behind) = &mut node.document_spacing_or_default().behind_marker {
            behind.blanks_before_comment = blanks;
        }
    }
}

/// The blank lines at the start of the stream, above the `---` of the first
/// document, `extent`, or the directives or comments in front of that.
fn blank_lines_above_marker(
    extent: &DocumentExtent,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) -> BlankRun {
    match extent.marker {
        Some(marker) if extent.opens_stream => blank_run_from(0, marker.line, context, state),
        _ => BlankRun::default(),
    }
}

/// The blank lines the document `extent` opens with, above whatever is written
/// first in it: a comment, the anchor or tag of its `root`, or its content.
///
/// None where a comment ends the line of the `---`: that comment keeps the ones
/// below it. Neither for a document behind a `...` without a `---` of its own:
/// those are the ones the document above it ends with (see
/// [`record_closing_blank_lines`]).
fn opening_blank_lines(
    extent: &DocumentExtent,
    root: &YamlNode,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) -> BlankRun {
    let first_line = match extent.marker {
        Some(marker) => {
            if ends_in_comment(marker.line, context) {
                return BlankRun::default();
            }
            marker.line + 1 + property_lines_behind_marker(root, marker.line)
        }
        None if extent.opens_stream => 0,
        None => return BlankRun::default(),
    };
    blank_run_from(first_line, root.span.line, context, state)
}

/// How many lines below the `---` on `marker_line` the anchor and tag of the
/// block collection `root` go on for, when they start behind that `---`:
///
/// ```yaml
/// --- &a
///
/// !t
/// key: value
/// ```
///
/// The blank lines between them are in [`YamlNode::properties_text`], so the
/// document opens below the last of the two.
fn property_lines_behind_marker(root: &YamlNode, marker_line: u32) -> u32 {
    let Some(text) = root.properties_text() else {
        return 0;
    };
    let starts_behind_marker = first_line_of(root, root.span.line) == marker_line;
    if !root.is_filled_block_collection() || !starts_behind_marker {
        return 0;
    }

    count_line_breaks(text)
}

/// Whether the document root `node` is an anchor or a tag without content.
fn is_empty_root(node: &YamlNode) -> bool {
    matches!(node.kind, YamlNodeKind::Null) && (node.anchor().is_some() || node.tag().is_some())
}

/// What the document of the root `node` has behind its `---`, at `marker`, on
/// the same line. `None` for nothing but blanks.
fn behind_marker(
    node: &YamlNode,
    marker: Span,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) -> Option<BehindMarker> {
    let behind = &context.input[marker.offset + "---".len()..];
    let rest = behind.trim_start_matches([' ', '\t']);

    let part = match rest.chars().next()? {
        '\n' | '\r' => return None,
        '#' => MarkerLinePart::Comment,
        _ if is_empty_root(node) || node.span.line == marker.line => MarkerLinePart::Content,
        _ => MarkerLinePart::Properties,
    };
    Some(BehindMarker {
        blanks: state.copy_blanks(&behind[..behind.len() - rest.len()]),
        part,
        blanks_before_comment: Box::default(),
    })
}

/// Record the start of the document `extent`, whose root is `node`: the blank
/// lines above its `---`, what that line goes on with, and the blank lines it
/// opens with. Called before the walk takes the comments above the root.
fn record_opening_blank_lines(
    node: &mut YamlNode,
    extent: &DocumentExtent,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) {
    let above_marker = blank_lines_above_marker(extent, context, state);
    let opening = opening_blank_lines(extent, node, context, state);

    let behind_marker = extent
        .marker
        .and_then(|marker| behind_marker(node, marker, context, state));

    // Its anchor and tag do not open their line, but they can end it.
    let ends_in_properties = behind_marker.as_ref().is_some_and(|behind| {
        behind.part == MarkerLinePart::Properties
            || (behind.part == MarkerLinePart::Content && is_empty_root(node))
    });
    // On lines of their own, they have those blanks with them.
    let ends_marker_line = ends_in_properties && !node.properties_break_line();
    if let Some(marker) = extent.marker.filter(|_| ends_marker_line) {
        if !ends_in_comment(marker.line, context) {
            let blanks = state.copy_blanks(blanks_ending(marker.line, context));
            node.set_blanks_behind_properties(blanks);
        }
    }

    if above_marker.count > 0 || opening.count > 0 || behind_marker.is_some() {
        let spacing = node.document_spacing_or_default();
        spacing.above_marker = above_marker;
        spacing.behind_marker = behind_marker;
        spacing.opening = opening;
    }
}

/// Record the blank lines at the end of the document whose root is `node`,
/// above the document that starts at `next_start`. Called once the walk is past
/// the document, its foot comments and its `...`.
fn record_closing_blank_lines(
    node: &mut YamlNode,
    next_start: usize,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) {
    let closing = closing_blank_lines(next_start, context, state);
    if closing.count > 0 {
        node.document_spacing_or_default().closing = closing;
    }
}

/// The blank lines the document the walk is past ends with, right above the
/// document that starts at `next_start` or the comments in front of that.
fn closing_blank_lines(
    next_start: usize,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) -> BlankRun {
    let next_document = context
        .line_starts
        .partition_point(|&line_start| line_start < next_start) as u32;
    // The next comment of the walk belongs to the next document.
    let next_line = context
        .comments
        .get(state.cursor)
        .map_or(next_document, |comment| {
            next_document.min(comment.span.line)
        });
    blank_run_above(next_line, context, state)
}

/// The run of blank source lines right above `line`, below what the walk is
/// past. The ones a block scalar there holds in its source are not counted
/// again.
fn blank_run_above(line: u32, context: &CommentContext<'_>, state: &mut WalkState) -> BlankRun {
    let below_content = state.prev_line.map_or(0, |line| line + 1);
    let first_line = (below_content..line)
        .rev()
        .take_while(|line| context.blank_lines.contains(line))
        .last();
    match first_line {
        Some(first_line) => state.copy_blank_lines(first_line..line, context),
        None => BlankRun::default(),
    }
}

/// The line `node` starts on with its anchor and tag, when the content starts
/// on `line` and [`YamlNode::properties_text`] has the lines in between. Just
/// `line` for any other node.
fn first_line_of(node: &YamlNode, line: u32) -> u32 {
    let Some(text) = node.properties_text().filter(|text| text.contains('\n')) else {
        return line;
    };

    // That text does not always reach up to the content. It has both an anchor
    // and a tag then, and a tagged node knows where it starts.
    match node.tagged_start() {
        Some(start) => start.line,
        None => line - count_line_breaks(text),
    }
}

/// Whether the next comment of the walk is on a line above the source line
/// `line`.
fn has_comment_above(line: u32, context: &CommentContext<'_>, state: &WalkState) -> bool {
    context
        .comments
        .get(state.cursor)
        .is_some_and(|comment| comment.span.line < line)
}

/// Attach `comment`, the next one of the walk, to `node` as a foot comment,
/// with the blank lines between it and the last line the walk has passed.
fn attach_comment_below(
    node: &mut YamlNode,
    comment: &Comment,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) {
    let line = comment.span.line;
    let blank_lines = state
        .prev_line
        .map(|prev| blanks_between(prev, line, context, state))
        .unwrap_or_default();

    // The emitter writes these at the column of the collection's entries, and
    // those below any other root at column 0.
    let entry_column = if is_block_collection(node) {
        node.span.column
    } else {
        0
    };

    // One behind a tab has no column to keep. Left of the entries it stays
    // there all the same: at their column it would read as a comment of the
    // list that starts there (`a:` above `- 1`, both indented).
    let mut offset = column_offset(comment, entry_column, context);
    if offset == 0 && comment.span.column < entry_column {
        offset =
            i16::try_from(i64::from(comment.span.column) - i64::from(entry_column)).unwrap_or(0);
    }

    node.foot_comments_mut().push(FootComment {
        column_offset: offset,
        blank_before: blank_lines.count,
        whitespace_before: blank_lines.whitespace,
        line_end_blanks: state.copy_blanks(&comment.line_end_blanks),
        unspaced: comment.unspaced,
        ..FootComment::below(comment.text.as_str())
    });
    state.bump(line);
    state.cursor += 1;
}

/// Give the comments below the block collection `previous` that are indented
/// into it to that collection, as its foot comments. `entry` is the line and
/// column the next entry of the collection holding both starts at:
///
/// ```yaml
/// a:
///   b: 1
///
///   # indented into the value of `a`, so its foot comment
/// c: 2
/// ```
///
/// A comment at the column of the next entry, or left of it, is written
/// above that entry and stays its head comment, and so does every comment
/// below such a one. Only a comment on a line of its own counts: one behind
/// the `-` that opens the next entry (`- # note`) trails that entry, and what
/// stands below that dash is inside the entry.
///
/// A comment below one that went to an outer collection goes there too, however
/// far it is indented. The deeper collection ended above the first, and its own
/// foot comments are written before those of the outer one, which would swap
/// the two lines:
///
/// ```yaml
/// a:
///   b:
///     - 1
///   # c:
///     # - 2
/// ```
fn claim_foot_comments(
    previous: &mut YamlNode,
    entry: (u32, u32),
    context: &CommentContext<'_>,
    state: &mut WalkState,
) {
    let (entry_line, entry_column) = entry;
    if !is_block_collection(previous) {
        return;
    }

    let mut ceiling = u32::MAX;
    while let Some(comment) = context.comments.get(state.cursor) {
        let indented_into_previous = comment.span.line < entry_line
            && comment.span.column > entry_column
            && comment.span.column >= previous.span.column
            && on_own_line(comment, context.input);
        if !indented_into_previous {
            return;
        }

        // The next entry's dash, when its item starts further down, opens
        // that entry at or above this comment.
        let below_dash = (state.prev_line.map_or(0, |line| line + 1)..=comment.span.line)
            .any(|line| context.dash_positions.contains(&(line, entry_column)));
        if !context.dash_positions.is_empty() && below_dash {
            return;
        }

        // A list at the column of its key (`a:` above `- 1`) is rebuilt
        // there, where a comment reads as one above the next entry. So that
        // is what a comment below such a list stays.
        let column = comment.span.column.min(ceiling);
        let target = foot_target(previous, column);
        if target.span.column <= entry_column {
            return;
        }
        ceiling = column.min(target.span.column);

        attach_comment_below(target, comment, context, state);
    }
}

/// The line the mapping entry of `key` starts on, its entries at `column`.
/// That is the line of the key, or the line of its `?` when the key stands
/// below that, with only blank and comment lines in between:
///
/// ```yaml
/// ?
///   # inside the entry, so no comment of what is above it
///   key
/// : value
/// ```
fn entry_line(key: &YamlNode, column: u32, input: &str) -> u32 {
    let key_line = key.span.line;
    if !key.explicit_key {
        return key_line;
    }

    let mut line = key_line;
    let mut line_start = input[..key.span.offset]
        .rfind(['\n', '\r'])
        .map_or(0, |at| at + 1);
    // The `?` is on the key's own line.
    if input[line_start..key.span.offset].contains('?') {
        return key_line;
    }

    while line_start > 0 && line > 0 {
        let above = &input[..line_start];
        let above = above
            .strip_suffix("\r\n")
            .or_else(|| above.strip_suffix(['\n', '\r']))
            .unwrap_or(above);
        line_start = above.rfind(['\n', '\r']).map_or(0, |at| at + 1);
        line -= 1;

        let text = &above[line_start..];
        let content = text.trim_start_matches(' ');
        let indentation = text.len() - content.len();
        if let Some(rest) = content.strip_prefix('?') {
            let is_indicator = rest.is_empty() || rest.starts_with([' ', '\t']);
            if is_indicator && indentation == column as usize {
                return line;
            }
        }
        if !(content.trim().is_empty() || content.starts_with('#')) {
            break;
        }
    }
    key_line
}

/// Whether only spaces stand in front of `comment` on its line. A tab there
/// is no indentation, so it says nothing about what the comment belongs to.
fn on_own_line(comment: &Comment, input: &str) -> bool {
    let line_start = comment.span.offset - blanks_in_front(comment.span.offset, input).len();
    opens_its_line(comment, input) && !input[line_start..comment.span.offset].contains('\t')
}

/// Whether nothing but blanks stands in front of `comment` on its line.
fn opens_its_line(comment: &Comment, input: &str) -> bool {
    let line_start = comment.span.offset - blanks_in_front(comment.span.offset, input).len();
    line_start == 0 || matches!(input.as_bytes()[line_start - 1], b'\n' | b'\r')
}

/// The columns the comment lines above a node are counted from (see
/// [`HeadComment::column_offset`]).
#[derive(Clone, Copy)]
struct HeadColumns {
    /// For a line above the introducer of the node, or above a node that
    /// shares its line with that.
    above_introducer: u32,
    /// For a line between the introducer and the node.
    below_introducer: u32,
}

/// The columns for the comments above a node that starts on `line`, below its
/// introducer when that is on `introducer_line`.
///
/// That is where the line of the node starts, not the node itself: a key can
/// have a `?` or an anchor in front of it, and an item its dash, which the
/// comment lines up with. Only a dash on a line of its own is not found there.
///
/// A `? key` pair can have its `?` and its `:` on lines of their own, with the
/// key or the value below them. The comments above such a node, the first of
/// them on `first_comment_line`, are written above that marker, in line with
/// it. So that is what to count from: the marker right above the comments, at
/// `marker_column` (see [`marker_above`]), or else the first line below them
/// that holds something.
///
/// Not for a value that is a block collection (`is_block_collection_value`),
/// which starts at `column`: its comments are written below the `:`, in line
/// with its entries.
fn head_columns(
    (line, column): (u32, u32),
    marker_column: Option<u32>,
    is_block_collection_value: bool,
    first_comment_line: u32,
    introducer_line: Option<u32>,
    intro: Intro,
    context: &CommentContext<'_>,
) -> HeadColumns {
    let indentation = match (intro, marker_column) {
        (Intro::AfterKey(..) | Intro::AfterDash(_), _) => indentation_of(line, context),
        (Intro::None, Some(marker_column)) => marker_column,
        (Intro::None, None) if is_block_collection_value => {
            if follows_a_colon(line, column, context) {
                column
            } else {
                indentation_of(line, context)
            }
        }
        (Intro::None, None) => indentation_of(
            first_line_with_content(first_comment_line, line, context),
            context,
        ),
    };

    let above_introducer = match (intro, introducer_line) {
        (Intro::AfterDash(dash_column), Some(_)) => dash_column,
        _ => indentation,
    };
    HeadColumns {
        above_introducer,
        below_introducer: indentation,
    }
}

/// The number of spaces the source line `line` starts with.
fn indentation_of(line: u32, context: &CommentContext<'_>) -> u32 {
    let line_start = context.line_starts[line as usize];

    context.input.as_bytes()[line_start..]
        .iter()
        .take_while(|&&byte| byte == b' ')
        .count() as u32
}

/// The column of the `?` (for a key, `is_key`) or the `:` (for a value) of a
/// `? key` pair, when it stands alone right above the comments of that node,
/// the first of them on `first_comment_line`. `None` for a node with an
/// introducer of its own, and for a value that is a block collection.
fn marker_above(
    node: &YamlNode,
    is_key: bool,
    intro: Intro,
    first_comment_line: u32,
    context: &CommentContext<'_>,
    state: &WalkState,
) -> Option<u32> {
    let marker = match intro {
        Intro::None if is_key => '?',
        Intro::None if !is_block_collection(node) => ':',
        Intro::None | Intro::AfterKey(..) | Intro::AfterDash(_) => return None,
    };
    // Without one of its own right above the comments, the marker there is that
    // of another entry, which can be one further in (`k:`, `  ?`, ` # c`, `b: 1`).
    let has_no_marker = is_key && !node.explicit_key;
    if has_no_marker || marker_below_comments(node, marker, first_comment_line, context) {
        return None;
    }

    // The text of a scalar above can hold such a line as well, which is no
    // marker: only the lines below that text are looked at.
    let first_line = state.text_end_line.map_or(0, |end| end + 1);

    // The first comment can trail the marker (`? # note`), so its line counts.
    marker_alone_above(first_line..first_comment_line + 1, marker, context)
}

/// Whether `marker` (`?` or `:`), the one of `node`, stands below the first of
/// the comments above that node, which is on `first_comment_line`.
fn marker_below_comments(
    node: &YamlNode,
    marker: char,
    first_comment_line: u32,
    context: &CommentContext<'_>,
) -> bool {
    let node_line = node.span.line;
    let line = first_line_with_content(first_comment_line + 1, node_line, context);
    let rest = &context.input[context.line_starts[line as usize]..];
    let text = if line >= node_line {
        &context.input[context.line_starts[node_line as usize]..node.span.offset]
    } else {
        without_comment(&rest[..rest.find(['\n', '\r']).unwrap_or(rest.len())])
    };

    text.split([' ', '\t'])
        .any(|word| word.strip_prefix(marker) == Some(""))
}

/// The column of `marker` (`?` or `:`) when it stands alone on the last of
/// the source lines `lines` with anything on it: nothing but the dashes of
/// list items and the `?` and `:` of outer pairs in front of it (`- ?`, `? ?`,
/// `: ?`), nothing but an anchor and a tag behind it, on its line or the lines
/// below it. Comments do not count.
fn marker_alone_above(
    lines: std::ops::Range<u32>,
    marker: char,
    context: &CommentContext<'_>,
) -> Option<u32> {
    let text_of = |line: u32| {
        let start = context.line_starts[line as usize];
        let rest = &context.input[start..];

        without_comment(&rest[..rest.find(['\n', '\r']).unwrap_or(rest.len())])
    };
    // An anchor and a tag can have lines of their own below the marker.
    let is_blank = |character: char| matches!(character, ' ' | '\t');
    let holds_properties_only = |text: &&str| {
        text.split(is_blank)
            .all(|word| word.is_empty() || word.starts_with(['&', '!']))
    };
    let text = lines
        .rev()
        .map(text_of)
        .find(|text| !holds_properties_only(text))?;

    // The anchor and the tag go first, which leaves the marker as the last
    // word. White space parts the words: `?&x` and `-?` are plain scalars.
    let mut upto_marker = text.trim_end_matches(is_blank);
    while let Some((in_front, property)) = upto_marker.rsplit_once(is_blank) {
        if !property.starts_with(['&', '!']) {
            break;
        }
        upto_marker = in_front.trim_end_matches(is_blank);
    }

    let in_front = upto_marker.strip_suffix(marker)?;
    let alone = in_front
        .split(' ')
        .all(|word| matches!(word, "" | "-" | "?" | ":"));
    let parted = in_front.is_empty() || in_front.ends_with(' ');

    (alone && parted).then_some(in_front.len() as u32)
}

/// The text of a source line in front of its comment: a `#` that opens the
/// line or has white space in front of it. Only for a line outside the text of
/// a scalar, where such a `#` is no comment.
fn without_comment(text: &str) -> &str {
    let comment_start = text
        .match_indices('#')
        .map(|(index, _)| index)
        .find(|&index| index == 0 || matches!(text.as_bytes()[index - 1], b' ' | b'\t'));

    &text[..comment_start.unwrap_or(text.len())]
}

/// Whether the `:` of a `? key` pair opens the source line `line`, in front
/// of the node at `column`.
fn follows_a_colon(line: u32, column: u32, context: &CommentContext<'_>) -> bool {
    let colon_column = indentation_of(line, context);
    let colon_offset = context.line_starts[line as usize] + colon_column as usize;

    colon_column < column && context.input.as_bytes().get(colon_offset) == Some(&b':')
}

/// The first source line from `first` on, above `end`, that holds something
/// other than a comment. `end` itself when there is none.
fn first_line_with_content(first: u32, end: u32, context: &CommentContext<'_>) -> u32 {
    let holds_content = |line: &u32| {
        let start = context.line_starts[*line as usize];
        let text = context.input[start..].trim_start_matches([' ', '\t']);

        !text.starts_with(['#', '\n', '\r']) && !text.is_empty()
    };

    (first..end).find(holds_content).unwrap_or(end)
}

/// How far right of `column` the `#` of `comment` stands, negative when it is
/// left of it. Zero, so it is written at that column, for a comment with
/// anything but spaces in front of it: a tab is no indentation. Zero as well
/// for a distance that does not fit, which no one lines a comment up by.
fn column_offset(comment: &Comment, column: u32, context: &CommentContext<'_>) -> i16 {
    let line_start = context.line_starts[comment.span.line as usize];
    let before = &context.input.as_bytes()[line_start..comment.span.offset];
    if !before.iter().all(|&byte| byte == b' ') {
        return 0;
    }

    i16::try_from(before.len() as i64 - i64::from(column)).unwrap_or(0)
}

/// The node a trailing comment at `column` belongs to: the deepest block
/// collection reachable by descending through last children whose own column is
/// no greater than the comment's. A comment aligned with a nested block's
/// contents lands on that block; one at the document's indent stays on `node`.
fn foot_target(node: &mut YamlNode, column: u32) -> &mut YamlNode {
    // Descends the last-child spine only, so recursion is bounded by the
    // document's nesting depth (the parser already caps that at `MAX_DEPTH`);
    // the stack guard keeps a deeply nested document off a small thread stack.
    crate::stack::guard(|| foot_target_inner(node, column))
}

fn foot_target_inner(node: &mut YamlNode, column: u32) -> &mut YamlNode {
    let descend = match &node.kind {
        YamlNodeKind::Mapping(pairs) => pairs
            .last()
            .is_some_and(|(_, val)| is_block_collection(val) && val.span.column <= column),
        YamlNodeKind::Sequence(items) => items
            .last()
            .is_some_and(|item| is_block_collection(item) && item.span.column <= column),
        _ => false,
    };
    if !descend {
        return node;
    }
    // Recurse through the guarded `foot_target`, not `foot_target_inner`, so the
    // stack guard fires at every nesting level (see `stack.rs`), matching the
    // other per-level descents in this file.
    match &mut node.kind {
        YamlNodeKind::Mapping(pairs) => foot_target(&mut pairs.last_mut().unwrap().1, column),
        YamlNodeKind::Sequence(items) => foot_target(items.last_mut().unwrap(), column),
        _ => unreachable!("descend is only set for a non-empty block mapping or sequence"),
    }
}

/// Whether `node` is a non-empty block mapping or sequence: a collection the
/// emitter renders across multiple lines, so it can carry a foot comment.
fn is_block_collection(node: &YamlNode) -> bool {
    node.style == NodeStyle::Block
        && match &node.kind {
            YamlNodeKind::Mapping(pairs) => !pairs.is_empty(),
            YamlNodeKind::Sequence(items) => !items.is_empty(),
            _ => false,
        }
}

/// The walk's running position: which comment comes next, and the last source
/// line consumed. Paired with [`CommentContext`] so the recursive walk carries
/// two references per level instead of four.
struct WalkState {
    /// Index of the next unattached comment in [`CommentContext::comments`].
    cursor: usize,
    /// The last source line seen, or `None` before the first node, so the blank
    /// gap before a node can be measured.
    prev_line: Option<u32>,
    /// The last source line with text of a scalar or a flow collection on it,
    /// of the nodes seen so far. `None` before the first of those.
    text_end_line: Option<u32>,
    /// Whether a text did not fit in memory. The walk goes on without it, and
    /// its caller reports the error, so the recursion does not carry one.
    out_of_memory: bool,
}

impl WalkState {
    /// Record the blanks between the `:` of `key`, a key of a block mapping,
    /// and its value `val`, or the anchor or tag in front of that. See
    /// [`YamlNode::value_pad`].
    fn record_pad_behind_colon(
        &mut self,
        key: &YamlNode,
        val: &mut YamlNode,
        context: &CommentContext<'_>,
    ) {
        let (input, key_end) = (context.input, key.end_offset);
        let pad = if key.explicit_key {
            // An empty one (`?` alone) has no place in the source to look from.
            if is_bare_empty(key) {
                return;
            }
            pad_after_explicit_colon(input, key_end, val)
        } else if key.end_line == val.span.line {
            pad_after_colon(input, key_end, val.span.offset)
        } else {
            // The anchor or tag of a value on the lines below stands behind
            // that padding as well (`key:  &a`).
            pad_before_properties(input, key_end, val)
        };

        if let Some(pad) = pad {
            self.out_of_memory |= record_value_pad(val, pad).is_err();
        }
    }

    /// Record the blanks in front of `comment`, the inline comment of `node`:
    /// how many, and where one is a tab, which.
    fn record_blanks_before_inline(&mut self, node: &mut YamlNode, comment: &Comment, input: &str) {
        let blanks = blanks_in_front(comment.span.offset, input);
        node.set_inline_spaces(blanks.len() as u32);
        if blanks.contains('\t') {
            node.set_blanks_before_inline(self.copy_blanks(blanks));
        }
    }

    /// A copy of `blanks`, the white space a line ends in. That can be most of
    /// the input, so running out of memory for it is noted, not fatal.
    fn copy_blanks(&mut self, blanks: &str) -> Box<str> {
        match fallible::copy_text(blanks) {
            Ok(copy) => copy.into_boxed_str(),
            Err(OutOfMemory) => {
                self.out_of_memory = true;
                Box::default()
            }
        }
    }

    /// The blank source lines `lines`, with a copy of the spaces and tabs on
    /// them. Reads the text of those lines only.
    fn copy_blank_lines(
        &mut self,
        lines: impl Iterator<Item = u32>,
        context: &CommentContext<'_>,
    ) -> BlankRun {
        let mut count = 0;
        let mut whitespace = String::new();
        // The line breaks an empty line needs are only written once a line
        // below it holds something: nearly every run is of empty lines.
        let mut breaks_due = 0;

        for line in lines {
            count += 1;

            let blanks = blanks_ending(line, context);
            if !blanks.is_empty() {
                let copied = fallible::push_line_feeds(&mut whitespace, breaks_due)
                    .and_then(|()| fallible::push_text(&mut whitespace, blanks));
                self.out_of_memory |= copied.is_err();
                breaks_due = 0;
            }
            breaks_due += 1;
        }

        BlankRun {
            count,
            whitespace: whitespace.into_boxed_str(),
        }
    }

    /// Raise the last line with text on it (see
    /// [`text_end_line`](Self::text_end_line)) to at least `line`.
    fn pass_text(&mut self, line: u32) {
        self.text_end_line = Some(self.text_end_line.map_or(line, |end| end.max(line)));
    }

    /// Raise the running "last source line seen" to at least `line`.
    fn bump(&mut self, line: u32) {
        self.prev_line = Some(self.prev_line.map_or(line, |prev| prev.max(line)));
    }
}

/// Record how a block collection that is a sequence item stands to its dash,
/// `dash`: how far in, and whether it opened on the line of that dash (`- - 1`,
/// `- a: 1`), the compact form, so the emitter keeps it on that line instead of
/// breaking to the next.
///
/// Of a flow collection only how far in it stands, for one below its dash.
fn record_place_after_dash(
    node: &mut YamlNode,
    dash: Span,
    input: &str,
) -> Result<(), OutOfMemory> {
    if node.is_filled_block_collection() {
        node.set_indentation(node.span.column.saturating_sub(dash.column));
        node.compact = node.span.line == dash.line;
    } else {
        record_indentation(node, dash.column, input);
        record_line_indentation(node, dash.column, input)?;
    }
    Ok(())
}

/// Record that the block collection `node`, an explicit key or its value,
/// opened on the line of its `?` or `:` at `column`, and how far in it stands:
///
/// ```yaml
/// ? - key
/// : name: value
///   other: value
/// ```
///
/// The emitter keeps it on that line, as it does behind a dash.
fn record_place_behind_indicator(node: &mut YamlNode, column: u32, input: &str) {
    if node.is_filled_block_collection() && !open_their_line(node.span.offset, input) {
        node.set_indentation(node.span.column.saturating_sub(column));
        node.compact = true;
    }
}

/// Record how far the block or flow collection `node` stands from `column`,
/// that of the entry it is the key or the value of, or 0 for a document root.
/// One on the line of its `?` or `:` (`? - a`) has
/// [`record_place_behind_indicator`] for that.
fn record_indentation(node: &mut YamlNode, column: u32, input: &str) {
    let is_collection = node.is_filled_block_collection() || node.is_flow_collection();
    if is_collection && open_their_line(node.span.offset, input) {
        node.set_indentation(node.span.column.saturating_sub(column));
    }
}

/// Record how far the line of `node`, anything but a block collection, stands
/// from `column`, that of the entry it is the value or the item of,
/// when it is written on a line below its key or dash:
///
/// ```yaml
/// key:
///     further in than the usual two
/// ```
///
/// That line starts with its anchor and tag, when it has them there. An empty
/// value has nothing else on it.
///
/// A tab among the blanks in front of it is kept as well (see
/// [`record_line_start`]).
fn record_line_indentation(
    node: &mut YamlNode,
    column: u32,
    input: &str,
) -> Result<(), OutOfMemory> {
    if node.is_filled_block_collection() {
        return Ok(());
    }

    let line_column = if node.properties_below_introducer() {
        let Some(offset) = node.properties_offset() else {
            return Ok(());
        };
        node.span.column.saturating_add_signed(i32::from(offset))
    } else if open_their_line(node.span.offset, input) {
        record_line_start(node, node.span.offset, input)?;
        node.span.column
    } else {
        return Ok(());
    };

    if line_column > column {
        node.set_indentation(line_column - column);
    }
    Ok(())
}

/// Record the blanks in front of `node`, which starts its line at `start` in
/// `input` (its anchor and tag included), from the first tab on. See
/// [`YamlNode::blanks_at_line_start`].
fn record_line_start(node: &mut YamlNode, start: usize, input: &str) -> Result<(), OutOfMemory> {
    let blanks = blanks_in_front(start, input);
    if let Some(tab) = blanks.find('\t') {
        let blanks = fallible::copy_text(&blanks[tab..])?;
        node.set_blanks_at_line_start(blanks.into_boxed_str());
    }
    Ok(())
}

/// Record all blanks in front of the document root `root`, which starts at
/// `start` with its anchor and tag, when that is on a line of its own.
///
/// Not for a block collection without those: its column says it all, and there
/// is no tab in front of one.
fn record_root_line_start(
    root: &mut YamlNode,
    start: usize,
    input: &str,
) -> Result<(), OutOfMemory> {
    let has_properties = root.anchor().is_some() || root.tag().is_some();
    let is_bare_collection = root.is_filled_block_collection() && !has_properties;
    if !is_bare_collection && open_their_line(start, input) {
        let blanks = fallible::copy_text(blanks_in_front(start, input))?;
        root.set_blanks_at_line_start(blanks.into_boxed_str());
    }
    Ok(())
}

/// Capture the padding between a block sequence `-` and an inline item sharing
/// its line (`-    item`), mirroring the mapping `:` rule. Skipped for a block
/// item. An anchor or tag of the item stands behind that padding
/// (`-  !t item`), also when nothing or a block item follows it (`-  &a`).
fn mark_dash_pad(node: &mut YamlNode, dash_span: Span, input: &str) -> Result<(), OutOfMemory> {
    let behind_dash = input.get(dash_span.offset + 1..).unwrap_or_default();
    let (blanks, behind_blanks) = split_blanks(behind_dash);

    let inline = matches!(node.kind, YamlNodeKind::Scalar(..) | YamlNodeKind::Alias(_))
        || node.style == NodeStyle::Flow;
    let is_inline_item =
        inline && node.span.line == dash_span.line && node.span.column > dash_span.column;
    let has_properties = node.anchor().is_some() || node.tag().is_some();
    let properties_behind_dash = has_properties && behind_blanks.starts_with(['&', '!']);

    if is_inline_item || properties_behind_dash {
        record_value_pad(node, blanks)?;
    }
    Ok(())
}

/// Record `blanks` as what stands between `node` and its introducer on their
/// line: how many, and where one is a tab, which. More than are counted is not
/// recorded.
fn record_value_pad(node: &mut YamlNode, blanks: &str) -> Result<(), OutOfMemory> {
    let Ok(count) = u16::try_from(blanks.len()) else {
        return Ok(());
    };

    node.value_pad = count;
    if blanks.contains('\t') {
        node.set_blanks_before_value(fallible::copy_text(blanks)?.into_boxed_str());
    }
    Ok(())
}

/// The blanks between a mapping key's `:` and its value written on the same
/// line, read from the source between the key's end, `key_end`, and the
/// value's start, `value_start` (both byte offsets into `input`). `None`
/// when that text holds no `:` to measure from.
///
/// An anchor or tag of the value stands in that text too (`key:  !t value`):
/// the padding is what is in front of it.
fn pad_after_colon(input: &str, key_end: usize, value_start: usize) -> Option<&str> {
    let between = input.get(key_end..value_start)?;
    let colon = between.find(':')?;
    Some(split_blanks(&between[colon + 1..]).0)
}

/// The blanks between a mapping key's `:` and the anchor or tag of a value
/// that starts on a line below (`key:  &a`, with a block collection or nothing
/// under it). `None` when the value has neither on the key's line.
fn pad_before_properties<'input>(
    input: &'input str,
    key_end: usize,
    value: &YamlNode,
) -> Option<&'input str> {
    if value.anchor().is_none() && value.tag().is_none() {
        return None;
    }

    let behind_key = input.get(key_end..)?;
    let key_line = &behind_key[..behind_key.find(['\n', '\r']).unwrap_or(behind_key.len())];
    // Right behind the key: a `:` further on is in a comment (`? key # a: b`).
    let behind_colon = key_line.trim_start_matches([' ', '\t']).strip_prefix(':')?;
    let (blanks, rest) = split_blanks(behind_colon);

    rest.starts_with(['&', '!']).then_some(blanks)
}

/// The blanks between the `:` of an explicit key, which ends at `key_end`, and
/// its value or the anchor or tag of that, on the line of that `:`. `None` when
/// neither is there, and for a block collection, whose column says how far in
/// it is.
fn pad_after_explicit_colon<'input>(
    input: &'input str,
    key_end: usize,
    value: &YamlNode,
) -> Option<&'input str> {
    if is_bare_empty(value) {
        return None;
    }

    let (blanks, rest) = split_blanks(behind_explicit_colon(input, key_end, value)?);
    let value_follows = rest.is_empty() && !value.is_filled_block_collection();
    (value_follows || rest.starts_with(['&', '!'])).then_some(blanks)
}

/// The text between the `:` of an explicit key, which ends at `key_end`, and
/// its value `value`. `None` when there is no such `:`. The comments in
/// between, which can hold a `:`, are passed over.
fn behind_explicit_colon<'input>(
    input: &'input str,
    key_end: usize,
    value: &YamlNode,
) -> Option<&'input str> {
    let mut between = input.get(key_end..value.span.offset)?;
    loop {
        between = between.trim_start_matches([' ', '\t', '\n', '\r']);
        if let Some(behind) = between.strip_prefix(':') {
            return Some(behind);
        }

        if !between.starts_with('#') {
            return None;
        }
        between = &between[between.find(['\n', '\r'])?..];
    }
}

/// The spaces and tabs `text` starts with, and the rest of it.
fn split_blanks(text: &str) -> (&str, &str) {
    let blanks_end = text
        .find(|character| character != ' ' && character != '\t')
        .unwrap_or(text.len());
    text.split_at(blanks_end)
}

/// Record the spaces and tabs a key of a block mapping has between it and its
/// `:` (`key : value`), which the emitter writes back there.
///
/// Not for a key with a `?`, whose `:` is on a line of its own, nor for one
/// without text: what is in front of its `:` is its indentation. Nor for the
/// one space an alias needs there (`*name : value`): the emitter writes that
/// one itself, and a copy that takes the place of the alias has no use for it.
fn record_blanks_before_colon(key: &mut YamlNode, input: &str, state: &mut WalkState) {
    if key.explicit_key || key.end_offset <= key.span.offset {
        return;
    }

    let behind_key = input.get(key.end_offset..).unwrap_or_default();
    let blanks_end = behind_key
        .find(|character| character != ' ' && character != '\t')
        .unwrap_or(behind_key.len());
    let (blanks, rest) = behind_key.split_at(blanks_end);
    let needed_by_alias = blanks == " " && matches!(key.kind, YamlNodeKind::Alias(_));
    if !blanks.is_empty() && !needed_by_alias && rest.starts_with(':') {
        key.set_blanks_before_indicator(state.copy_blanks(blanks));
    }
}

/// The blank source lines strictly between `prev` and `block_start`.
fn blanks_between(
    prev: u32,
    block_start: u32,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) -> BlankRun {
    let lines = ((prev + 1)..block_start).filter(|line| context.blank_lines.contains(line));
    state.copy_blank_lines(lines, context)
}

/// The run of blank source lines directly below `line`, above `end_line`.
fn blank_run_below(
    line: u32,
    end_line: u32,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) -> BlankRun {
    blank_run_from(line + 1, end_line, context, state)
}

/// The run of blank source lines that starts with `first_line`, above
/// `end_line`.
fn blank_run_from(
    first_line: u32,
    end_line: u32,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) -> BlankRun {
    let lines = (first_line..end_line).take_while(|line| context.blank_lines.contains(line));
    state.copy_blank_lines(lines, context)
}

/// The read-only source facts the comment walk consults at every node, bundled
/// into one reference. The walk recurses once per level of nesting, so passing
/// three separate references would put their width on the stack a thousand times
/// over on a deeply nested document.
struct CommentContext<'a> {
    /// The document's comments, in source order.
    comments: &'a [Comment],
    /// The source text, for the blanks in front of a comment.
    input: &'a str,
    /// The byte offset each source line starts at.
    line_starts: &'a [usize],
    /// The source lines that hold no content, for measuring section spacing.
    blank_lines: &'a std::collections::HashSet<u32>,
    /// See [`ComposeState::dash_positions`].
    dash_positions: &'a std::collections::HashSet<(u32, u32)>,
}

/// How a node was introduced, so the walk can claim a comment left on that
/// introducer's own line (`key: # note`, `- # note`).
///
/// Passed *into* the walk rather than handled at the call site: the walk recurses
/// once per level of nesting, and in an unoptimized build every value live across
/// a call in its body is spilled to the frame, which a deeply nested document
/// then pays a thousand times over. Resolving this in the callee's prologue,
/// where nothing else is live yet, keeps that frame small.
#[derive(Clone, Copy)]
enum Intro {
    /// A document root, or a node that cannot own a trailing comment (a mapping
    /// key, an explicit-key pair's value, anything inside a flow collection).
    None,
    /// A block mapping value: the `:` sits at the given `(line, column)`, just
    /// past the key.
    AfterKey(u32, u32),
    /// A block sequence item: its `-` sits at this column, on one of the lines
    /// the composer recorded in [`ComposeState::dash_positions`].
    AfterDash(u32),
}

/// Whether `comment` was written on the introducer's own line, past it, rather
/// than as a standalone line above the node.
fn on_introducer_line(intro: Intro, comment: &Comment, context: &CommentContext<'_>) -> bool {
    let after_intro = match intro {
        Intro::None => return false,
        // The `:` comes after the key, so the introducer ends at least one
        // column past the key's end.
        Intro::AfterKey(line, column) if line == comment.span.line => column + 1,
        // Every `-` of a block sequence sits at the sequence's own column, and
        // the composer recorded the ones whose item begins further down. That set
        // is empty for a document that has no such dash at all, which is nearly
        // all of them, so check that before hashing a lookup for every comment.
        Intro::AfterDash(column)
            if !context.dash_positions.is_empty()
                && context
                    .dash_positions
                    .contains(&(comment.span.line, column)) =>
        {
            column + 1
        }
        _ => return false,
    };
    comment.span.column >= after_intro
}

/// Whether nothing but the introducer itself (the `:` behind a key, or the
/// `-` of an item) stands in front of `comment`, which is on its line. An
/// anchor or a tag there would (`key: &a # note`), so without one the node's
/// properties were written further down, with the value.
fn only_introducer_before(intro: Intro, comment: &Comment, input: &str) -> bool {
    // Where the introducer starts: the `:` at the key's end or further, the
    // `-` in its own column.
    let from_column = match intro {
        Intro::None => return false,
        Intro::AfterKey(_, column) | Intro::AfterDash(column) => column,
    };
    let width = comment.span.column.saturating_sub(from_column) as usize;

    let mut indicators = 0;
    input[..comment.span.offset]
        .chars()
        .rev()
        .take(width)
        .all(|character| match character {
            ' ' | '\t' => true,
            ':' | '-' => {
                indicators += 1;
                indicators == 1
            }
            _ => false,
        })
}

/// The line of the bare dash of the item the walk is at, when that dash
/// stands above `line`. That is the line of a comment of the item (`-`, then
/// `# note`, then the item), or the line the item itself starts on.
///
/// `previous_line` is the last line the walk has passed. A recorded dash from
/// there on is this item's own: only a dash whose item starts further down is
/// recorded, so an earlier item's dash lies above its content, and with that
/// above `previous_line`. The line itself counts, because a sequence starts on
/// the line of its first dash.
fn own_dash_above(
    intro: Intro,
    line: u32,
    previous_line: Option<u32>,
    context: &CommentContext<'_>,
) -> Option<u32> {
    let Intro::AfterDash(column) = intro else {
        return None;
    };
    if context.dash_positions.is_empty() {
        return None;
    }

    let first_line = previous_line.unwrap_or(0);
    (first_line..line).find(|&above| context.dash_positions.contains(&(above, column)))
}

/// Record the blank lines around the introducer of `node`, which starts on
/// `line`: those above its entry, and those right below its `key:` or bare
/// `-`. Returns the line of that introducer when the node starts below it,
/// which is recorded on the node too, unless it is a block collection.
///
/// The entry starts at the first comment above the node (its introducer's own
/// comment, or a standalone one), at its introducer, or at the node's own
/// line. Called before any of those comments is claimed, which advances the
/// walk past the introducer's line: the blank lines above a commented `-`
/// still belong to this entry.
fn record_blank_lines(
    node: &mut YamlNode,
    line: u32,
    intro: Intro,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) -> Option<u32> {
    let introducer_line = match intro {
        Intro::None => None,
        Intro::AfterKey(key_line, _) => (key_line < line).then_some(key_line),
        Intro::AfterDash(_) => own_dash_above(intro, line, state.prev_line, context),
    };

    if let Some(prev) = state.prev_line {
        let first_comment_line = context
            .comments
            .get(state.cursor)
            .map_or(line, |comment| comment.span.line);
        let entry_start = first_line_of(node, line)
            .min(first_comment_line)
            .min(introducer_line.unwrap_or(line));
        node.set_blank_before(blanks_between(prev, entry_start, context, state));
    }

    if let Some(introducer_line) = introducer_line {
        let blank_lines = blank_run_below(introducer_line, line, context, state);
        node.set_blank_below_introducer(blank_lines);
        if !has_comment_on(introducer_line, context, state) {
            let blanks = state.copy_blanks(blanks_ending(introducer_line, context));
            node.set_blanks_behind_introducer(blanks);
        }

        if !is_block_collection(node) {
            node.set_starts_below_introducer(true);
            // An anchor or a tag it gets later goes in front of it.
            if node.anchor().is_none() && node.tag().is_none() {
                node.set_properties_below_introducer(true);
            }
        }
    }
    introducer_line
}

/// Whether the line the walk is at, `line`, ends in a comment. The comments up
/// to there are claimed in order, so it is the next one, or the last claimed.
fn has_comment_on(line: u32, context: &CommentContext<'_>, state: &WalkState) -> bool {
    let next = context.comments.get(state.cursor);
    let last = context.comments.get(state.cursor.wrapping_sub(1));
    [next, last]
        .into_iter()
        .flatten()
        .any(|comment| comment.span.line == line)
}

/// Whether the source line `line` ends in a comment, wherever the walk is.
fn ends_in_comment(line: u32, context: &CommentContext<'_>) -> bool {
    context
        .comments
        .binary_search_by_key(&line, |comment| comment.span.line)
        .is_ok()
}

/// The spaces and tabs the source line `line` ends in.
fn blanks_ending<'a>(line: u32, context: &CommentContext<'a>) -> &'a str {
    let line = line as usize;
    let Some(&start) = context.line_starts.get(line) else {
        return "";
    };
    let end = context
        .line_starts
        .get(line + 1)
        .copied()
        .unwrap_or(context.input.len());

    let text = context.input[start..end].trim_end_matches(['\n', '\r']);
    &text[text.trim_end_matches([' ', '\t']).len()..]
}

/// The spaces and tabs at `offset`, where nothing but them follows on its
/// line. Empty in front of anything else, a comment included.
fn blanks_through_line_end(offset: usize, input: &str) -> &str {
    let behind = &input[offset..];
    let rest = behind.trim_start_matches([' ', '\t']);
    if rest.is_empty() || rest.starts_with(['\n', '\r']) {
        &behind[..behind.len() - rest.len()]
    } else {
        ""
    }
}

/// Record the blanks behind `node`, a value outside any flow collection, where
/// it ends its line. An empty value (`key:`, `- !t`) ends the line of its
/// introducer, so they are that line's.
///
/// A block collection ends with its last entry, which has them, and a block
/// scalar has all of its lines in the source text it keeps.
fn record_blanks_behind_value(
    node: &mut YamlNode,
    intro: Intro,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) {
    let is_block_scalar = matches!(
        node.kind,
        YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded)
    );
    if is_block_scalar || node.is_filled_block_collection() {
        return;
    }

    if !matches!(node.kind, YamlNodeKind::Null) {
        let blanks = blanks_through_line_end(node.end_offset, context.input);
        let blanks = state.copy_blanks(blanks);
        node.set_blanks_behind_value(blanks);
        return;
    }

    // Properties on a line of their own have their blanks from the composer.
    let end = match intro {
        Intro::AfterDash(_) if is_bare_empty(node) => node.span.offset + 1,
        // A key can go without its `:` (`? key`), and its value is placed at
        // the end of the key then, whose blanks these are.
        _ if is_bare_empty(node) && !context.input[..node.end_offset].ends_with(':') => return,
        _ if node.properties_below_introducer() => return,
        _ => node.end_offset,
    };
    let blanks = state.copy_blanks(blanks_through_line_end(end, context.input));
    if !blanks.is_empty() {
        node.set_blanks_behind_introducer(blanks);
    }
}

/// Record the blanks that end the line of the `:` of an explicit key, which
/// ends at `key_end`, where its value `node` goes on below that line. No
/// [`Intro`] tells where that `:` is.
fn record_blanks_behind_explicit_value_indicator(
    node: &mut YamlNode,
    key_end: usize,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) {
    // Only a value written out has a `:` that is sure to be there.
    if matches!(node.kind, YamlNodeKind::Null) {
        return;
    }
    let Some(behind_colon) = behind_explicit_colon(context.input, key_end, node) else {
        return;
    };
    let Some(line_end) = behind_colon.find(['\n', '\r']) else {
        return;
    };
    let line = &behind_colon[..line_end];
    let content = line.trim_end_matches([' ', '\t']);
    // A comment has its own blanks. Its `#` opens the line or follows a
    // blank: one inside a tag (`!<tag:x#y>`) is part of that tag.
    let has_comment = content.starts_with('#') || content.contains(" #") || content.contains("\t#");
    if !has_comment {
        let blanks = state.copy_blanks(&line[content.len()..]);
        node.set_blanks_behind_introducer(blanks);
    }
}

/// The line the walk has passed once it reaches the content of `node` on
/// `line`. That is `line` itself, unless blank lines stand between the first
/// entry of a block collection and the comments or properties above it, below
/// the introducer on `introducer_line`:
///
/// ```yaml
/// key:
///   # note
///
///   first: 1
/// ```
///
/// Then it is the last line above those blanks, so the first entry counts
/// them as its own. Blank lines that start right below the introducer are the
/// node's already (see [`record_blank_lines`]).
fn passed_line(
    node: &YamlNode,
    line: u32,
    introducer_line: Option<u32>,
    context: &CommentContext<'_>,
) -> u32 {
    let Some(introducer_line) = introducer_line else {
        return line;
    };
    if !is_block_collection(node) {
        return line;
    }

    let last_written = (introducer_line..line)
        .rev()
        .find(|above| !context.blank_lines.contains(above))
        .unwrap_or(introducer_line);
    if last_written == introducer_line {
        line
    } else {
        last_written
    }
}

/// The blank lines right below `comment`, a line above a node that starts on
/// `line`. `passed_line` is what the function of that name gives for
/// the node: the blank lines below that are its first entry's, so they do not
/// count here.
fn blank_lines_after(
    comment: &Comment,
    line: u32,
    passed_line: u32,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) -> BlankRun {
    if comment.span.line == passed_line {
        return BlankRun::default();
    }
    blank_run_below(comment.span.line, line, context, state)
}

/// Whether the line above `comment`, blank lines aside, holds a dash and
/// nothing behind it. An anchor or a tag on that line would stand there.
fn directly_below_bare_dash(comment: &Comment, input: &str) -> bool {
    let above = input[..comment.span.offset].trim_end();
    let Some(before_dash) = above.strip_suffix('-') else {
        return false;
    };

    before_dash
        .chars()
        .next_back()
        .is_none_or(char::is_whitespace)
}

/// Whether the properties starting at `properties_start` are the first thing
/// on their line: above a block collection or for an empty value (`key:`, then
/// `&anchor`, then the entries), or in front of a value (`key:`, then `&anchor
/// value`). Behind a `key:` or a `-` they start further in on its line.
fn open_their_line(properties_start: usize, input: &str) -> bool {
    // Only the blanks in front of the properties are looked at, not the whole
    // line: a long line of anchored empty entries would cost its length each.
    let before = input[..properties_start].trim_end_matches([' ', '\t']);
    // A byte order mark in front of them is no content of that line.
    let before = before.strip_prefix('\u{feff}').unwrap_or(before);
    before.is_empty() || before.ends_with(['\n', '\r'])
}

/// Where a node with an anchor or a tag is written.
struct PropertiesPlace {
    /// The lowest column a line of the node can start in. See
    /// [`Composer::line_floor`].
    line_floor: u32,
    /// Whether that is inside a flow collection.
    in_flow: bool,
    /// See [`Composer::behind_indicator`].
    behind_indicator: bool,
    /// Whether the node holds nothing but its anchor and tag.
    empty: bool,
}

/// Record how the source lays out the anchor and tag of `node`: where they
/// start, in which order, and what parts them from each other and the value.
///
/// Kept out of line: the frame of its caller is on the stack once per level of
/// nesting.
#[inline(never)]
fn record_properties_layout(
    node: &mut YamlNode,
    properties: &Properties,
    place: &PropertiesPlace,
    input: &str,
) -> Result<(), OutOfMemory> {
    let span = properties.span;
    if properties.tag.is_some() {
        node.set_tagged_at(span);
    }
    let opens_line = open_their_line(span.offset, input);
    node.set_properties_below_introducer(opens_line);
    if opens_line {
        let offset = i64::from(span.column) - i64::from(node.span.column);
        node.set_properties_offset(offset);
        record_line_start(node, span.offset, input)?;
    }

    let range = span.offset..properties.end.offset;
    let over_lines = properties_over_lines(node, range.clone(), opens_line, place, input)?;
    let breaks_line = over_lines.is_some();
    if let Some(text) = over_lines {
        node.set_properties_text(text);
    } else {
        let (tag, anchor) = (properties.tag.as_deref(), properties.anchor.as_deref());
        if let Some(text) = properties_text(input, range.clone(), tag, anchor) {
            node.set_properties_text(fallible::copy_text(text)?.into_boxed_str());
        }
    }

    // That text has the blanks in front of a value that goes on behind them.
    let ends_line = if breaks_line {
        !node.value_follows_properties()
    } else {
        opens_line && (place.empty || node.is_filled_block_collection())
    };
    if ends_line {
        let blanks = if breaks_line {
            blanks_through_line_end(range.end, input)
        } else {
            blanks_behind_properties(span.offset, input)
        };
        let blanks = fallible::copy_text(blanks)?;
        node.set_blanks_behind_properties(blanks.into_boxed_str());
    }
    Ok(())
}

/// The anchor and tag at `properties` in `input`, with the blanks up to the
/// value of `node`, when a line break stands between any of these that the
/// emitter does not write itself. See [`YamlNode::properties_text`].
///
/// A value on the line below a `key: &a` has its place recorded already (see
/// [`YamlNode::starts_below_introducer`]), and so has a block collection, which
/// always starts on a line below. A comment in front of the value goes above it,
/// below the anchor and tag when those start behind the `key:`. It goes above
/// ones with lines of their own, which are not kept then.
fn properties_over_lines(
    node: &YamlNode,
    properties: std::ops::Range<usize>,
    opens_line: bool,
    place: &PropertiesPlace,
    input: &str,
) -> Result<Option<Box<str>>, OutOfMemory> {
    let is_blank = |character: char| matches!(character, ' ' | '\t' | '\n' | '\r');
    let breaks_line = |text: &str| text.contains(['\n', '\r']);

    let written = &input[properties.clone()];
    let first_end = written.find(is_blank).unwrap_or(written.len());
    let (first, behind_first) = written.split_at(first_end);
    let second = behind_first.trim_start_matches(is_blank);
    let between = &behind_first[..behind_first.len() - second.len()];
    let is_apart = breaks_line(between);
    if second.contains(is_blank) {
        return Ok(None);
    }

    // An empty node has nothing to part them from.
    let behind = if place.empty {
        ""
    } else {
        &input[properties.end..]
    };
    let value = behind.trim_start_matches(is_blank);
    let has_comment = value.starts_with('#');
    if has_comment && (opens_line || place.in_flow) {
        return Ok(None);
    }
    let in_front_of_value = if has_comment || node.is_filled_block_collection() {
        ""
    } else {
        &behind[..behind.len() - value.len()]
    };

    // The content of a document below a `--- &a` is written in the first
    // column, so only one further in has something to keep.
    let is_root = place.line_floor == 0;
    let is_further_in = is_root && in_front_of_value.ends_with([' ', '\t']);
    let has_place_of_its_own =
        opens_line || place.in_flow || place.behind_indicator || is_further_in;
    let value_is_apart = breaks_line(in_front_of_value) && has_place_of_its_own;
    if !is_apart && !value_is_apart {
        return Ok(None);
    }

    let mut text = fallible::copy_text(first)?;
    for (blanks, token) in [(between, second), (in_front_of_value, "")] {
        let blanks = FlowText {
            text: blanks,
            holds_comment: false,
        };
        fallible::push_text(&mut text, &blanks.recorded(place.line_floor as usize)?)?;
        fallible::push_text(&mut text, token)?;
    }
    Ok(Some(text.into_boxed_str()))
}

/// The anchor and tag at `properties` in `input` as written, with the blanks
/// up to a value on their line, when the emitter would write them another
/// way: tag first, a space apart, and a space from the value.
///
/// Blanks that run up to the end of the line or a comment are not part of it:
/// those are kept with the line (see [`blanks_behind_properties`]) and the
/// comment.
fn properties_text<'input>(
    input: &'input str,
    properties: std::ops::Range<usize>,
    tag: Option<&str>,
    anchor: Option<&str>,
) -> Option<&'input str> {
    let written = input.get(properties.clone())?;
    // Ones on two lines have [`properties_over_lines`] for that.
    if written.contains(['\n', '\r']) {
        return None;
    }

    // One token each, so the emitter can tell which is which.
    let tokens = written
        .split([' ', '\t'])
        .filter(|token| !token.is_empty())
        .count();
    if tokens != usize::from(tag.is_some()) + usize::from(anchor.is_some()) {
        return None;
    }

    let behind = input.get(properties.end..)?;
    let blanks_end = behind
        .find(|character| character != ' ' && character != '\t')
        .unwrap_or(behind.len());
    let (blanks, rest) = behind.split_at(blanks_end);
    let value_follows = !rest.is_empty() && !rest.starts_with(['\n', '\r', '#']);
    let blanks = if value_follows { blanks } else { "" };

    // What the emitter writes itself: `!t &a`, a space, the value.
    let as_emitted = match (tag, anchor) {
        (Some(tag), Some(anchor)) => {
            written.len() == tag.len() + anchor.len() + 2
                && written.starts_with(tag)
                && written[tag.len()..].starts_with(" &")
        }
        _ => true,
    };
    if as_emitted && matches!(blanks, "" | " ") {
        return None;
    }

    input.get(properties.start..properties.end + blanks.len())
}

/// The blanks that end the line the properties at `properties_start` open.
/// Empty where anything but properties is on that line.
fn blanks_behind_properties(properties_start: usize, input: &str) -> &str {
    let behind = &input[properties_start..];
    let line = &behind[..behind.find(['\n', '\r']).unwrap_or(behind.len())];
    let properties = line.trim_end_matches([' ', '\t']);

    let only_properties = properties
        .split([' ', '\t'])
        .all(|token| token.is_empty() || token.starts_with(['&', '!']));
    if only_properties {
        &line[properties.len()..]
    } else {
        ""
    }
}

/// Attach one comment written above `node`.
///
/// A comment on the line that *introduces* the node (`key: # note`, `- # note`)
/// trails the entry, and is its inline comment even though the value starts
/// further down. Filed as a head comment instead it would be invisible to
/// `.comment`, and for a collection value would leak onto its first child's
/// `comment_before`. Every other comment above the node is a standalone line and
/// becomes a head comment, so the two can interleave: a section comment above a
/// `-`, the dash's own comment, then more lines below it.
///
/// `blank_after` are the blank lines below the comment, which only a
/// standalone line keeps (see [`blank_lines_after`]). `columns` are the ones
/// its own column is counted from.
fn attach_comment_above(
    node: &mut YamlNode,
    comment: &Comment,
    blank_after: BlankRun,
    intro: Intro,
    columns: HeadColumns,
    context: &CommentContext<'_>,
    state: &mut WalkState,
) {
    let previous_line = state.prev_line;
    if node.comments().inline.is_none() && on_introducer_line(intro, comment, context) {
        node.set_inline_comment(Some(comment.text.clone()));
        node.set_inline_unspaced(comment.unspaced);
        node.set_blanks_behind_inline(state.copy_blanks(&comment.line_end_blanks));
        // Alignment padding: the blanks in front of the `#`, which follow the
        // `:`/`-` however far the key's end is from its `:` (`a :`), or the
        // anchor or tag written in between (`key: &a  # note`).
        state.record_blanks_before_inline(node, comment, context.input);
        node.inline_before_value = true;
        // Without an anchor or a tag there is nothing to place: the node keeps
        // what its own line said about one it gets later.
        if node.anchor().is_some() || node.tag().is_some() {
            node.set_properties_below_introducer(only_introducer_before(
                intro,
                comment,
                context.input,
            ));
        }
        return;
    }

    // A standalone line above the node. One reaching here *after* the
    // introducer's own comment was claimed was written below it, and so was
    // one below a dash that has no comment of its own, with every line after
    // it. The inline comment of such an item is still its value's.
    let follows_one_below = node
        .comments()
        .head
        .last()
        .is_some_and(|previous| previous.below_introducer);
    // Only a bare dash is looked for: below a commented one the flag says it.
    let first_below_dash = if follows_one_below || node.inline_before_value {
        false
    } else {
        own_dash_above(intro, comment.span.line, previous_line, context).is_some()
    };
    let below_introducer = node.inline_before_value || follows_one_below || first_below_dash;

    // An anchor or a tag written below these lines, with the value, stays
    // there: on the dash line it would be the only thing to move.
    let has_properties = node.anchor().is_some() || node.tag().is_some();
    if first_below_dash && has_properties && directly_below_bare_dash(comment, context.input) {
        node.set_properties_below_introducer(true);
    }
    let own_column = if below_introducer {
        columns.below_introducer
    } else {
        columns.above_introducer
    };
    node.head_comments_mut().push(HeadComment {
        text: comment.text.as_str().into(),
        unspaced: comment.unspaced,
        column_offset: column_offset(comment, own_column, context),
        below_introducer,
        behind_header: false,
        header_spaces: 0,
        blank_after: blank_after.count,
        whitespace_after: blank_after.whitespace,
        line_end_blanks: state.copy_blanks(&comment.line_end_blanks),
        above_marker: false,
        behind_marker: false,
        set_by_edit: false,
    });
}

/// Walk a single node, recording its leading blank lines, consuming head
/// comments before it, and capturing an inline comment (with its spacing) after
/// it. `is_value` marks nodes that may own a trailing inline comment (mapping
/// values, sequence items, document roots); mapping keys never do. `intro` says
/// what introduced this node, for a comment left on that line.
fn visit_for_comments(
    node: &mut YamlNode,
    context: &CommentContext<'_>,
    state: &mut WalkState,
    is_value: bool,
    intro: Intro,
) {
    // Grow the native stack on demand so reattaching comments over a deeply
    // nested document cannot overflow a small thread stack. See [`crate::stack`].
    crate::stack::guard(|| visit_for_comments_inner(node, context, state, is_value, intro));
}

fn visit_for_comments_inner(
    node: &mut YamlNode,
    context: &CommentContext<'_>,
    state: &mut WalkState,
    is_value: bool,
    intro: Intro,
) {
    // An empty item (`-`) has no text of its own: its span is its dash, and a
    // comment trailing it is measured from just past that (`-  # note`). A
    // missing mapping value needs no such help, the parser already placed it
    // just past its `:`.
    let empty_at = match intro {
        Intro::AfterDash(dash_column) if is_bare_empty(node) => {
            Some((node.span.line, dash_column + 1))
        }
        _ => None,
    };
    let (line, column) = empty_at.unwrap_or((node.span.line, node.span.column));
    let style = node.style;

    let introducer_line = record_blank_lines(node, line, intro, context, state);
    let content_line = passed_line(node, line, introducer_line, context);

    // The comments above this node's own line: the one written on the line that
    // introduced it trails this entry, the rest are standalone lines above it.
    if has_comment_above(line, context, state) {
        let first_comment_line = context.comments[state.cursor].span.line;
        let marker_column =
            marker_above(node, !is_value, intro, first_comment_line, context, state);
        // The ones above an anchor or a tag on a line of its own line up with
        // that. Below one on the line of a key or a dash, and in a block
        // collection, they line up with the content.
        let first_line = first_line_of(node, line);
        let is_above = match intro {
            Intro::None => first_comment_line < first_line,
            Intro::AfterKey(..) | Intro::AfterDash(_) => node.properties_below_introducer(),
        };
        let first_line = if is_above && !is_block_collection(node) {
            first_line
        } else {
            line
        };
        let columns = head_columns(
            (first_line, column),
            marker_column,
            is_value && is_block_collection(node),
            first_comment_line,
            introducer_line,
            intro,
            context,
        );
        while let Some(comment) = context.comments.get(state.cursor) {
            if comment.span.line >= line {
                break;
            }
            let blank_after = blank_lines_after(comment, line, content_line, context, state);
            attach_comment_above(node, comment, blank_after, intro, columns, context, state);
            state.bump(comment.span.line);
            state.cursor += 1;
        }
    }
    state.bump(content_line);
    // A node without text, like the missing key of `: value`, passes no line.
    if !is_block_collection(node) && node.end_offset > node.span.offset {
        // A block scalar ends at the start of the line below its text.
        let ends_below_its_text = node.end_column == 0 && node.end_line > line;
        state.pass_text(node.end_line - u32::from(ends_below_its_text));
    }

    // Recurse into children in document order.
    match &mut node.kind {
        YamlNodeKind::Mapping(pairs) => {
            for index in 0..pairs.len() {
                if style == NodeStyle::Block && index > 0 {
                    let (before, rest) = pairs.split_at_mut(index);
                    let entry = (entry_line(&rest[0].0, column, context.input), column);
                    claim_foot_comments(&mut before[index - 1].1, entry, context, state);
                }

                let (key, val) = &mut pairs[index];
                visit_for_comments(key, context, state, false, Intro::None);
                if style == NodeStyle::Block {
                    record_blanks_before_colon(key, context.input, state);
                }
                // Padding between the key's `:` and an inline value sharing its
                // line (`example:      true`). Measured from the colon itself,
                // not from the key's end: `key : value` has a space in front of
                // its colon, which is recorded with the key, and counting it
                // after the colon would move it there. A flow mapping writes
                // its own record of it, so this is only how many there are, for
                // when it is written in block style.
                if style == NodeStyle::Block {
                    state.record_pad_behind_colon(key, val, context);
                } else if matches!(key.kind, YamlNodeKind::Scalar(..))
                    && key.end_line == val.span.line
                {
                    let pad = pad_after_colon(context.input, key.end_offset, val.span.offset);
                    let count = pad.and_then(|pad| u16::try_from(pad.len()).ok());
                    val.value_pad = count.unwrap_or(0);
                }
                // An explicit key (`? key`) carries its `:` on a line of its own,
                // which the key's end position does not locate, and a flow mapping
                // has no line for a comment to trail; both keep the plain
                // head-comment handling. So does a key with no source position of
                // its own: an empty implicit key (`: value`) is a synthetic null
                // that reports the start of the document, which would measure the
                // introducer against an unrelated line.
                let key_located = key.end_line >= line;
                let intro = if style == NodeStyle::Block && !key.explicit_key && key_located {
                    Intro::AfterKey(key.end_line, key.end_column)
                } else {
                    Intro::None
                };
                visit_for_comments(val, context, state, true, intro);
                if style == NodeStyle::Block {
                    record_blanks_behind_value(val, intro, context, state);
                    // A key left empty (`?` alone) has no place of its own in
                    // the source, so nothing says where its `:` is to be found.
                    if key.explicit_key && !is_bare_empty(key) {
                        record_blanks_behind_value(key, Intro::None, context, state);
                        let key_end = key.end_offset;
                        record_blanks_behind_explicit_value_indicator(val, key_end, context, state);
                    }
                }
            }
        }
        YamlNodeKind::Sequence(items) => {
            for index in 0..items.len() {
                if style == NodeStyle::Block && index > 0 {
                    let (before, rest) = items.split_at_mut(index);
                    let entry = (rest[0].span.line, column);
                    claim_foot_comments(&mut before[index - 1], entry, context, state);
                }

                let item = &mut items[index];
                let intro = Intro::AfterDash(column);
                visit_for_comments(item, context, state, true, intro);
                if style == NodeStyle::Block {
                    record_blanks_behind_value(item, intro, context, state);
                }
            }
        }
        _ => {}
    }
    let bracketed = is_bracketed(node, context.input);

    // Advance past this node. A scalar with its source kept can take several
    // lines, the blank ones a block scalar ends in included, so the next node's
    // `blank_before` does not count those again. A flow collection ends at its
    // closing bracket, which can sit lines below its last entry, with blank
    // lines in between that are its own. Everything else ends on the line it
    // starts on, or with its last entry, which the walk is past already.
    match node.comments().raw {
        Some(raw) => state.bump(line + count_line_breaks(raw)),
        None if bracketed => state.bump(node.end_line),
        None => {}
    }

    // The scanner reads past the comment behind a block scalar's header
    // (`| # note`), so it is in none of the comments walked here, only in the
    // source the scalar keeps. Take it from there, or a rebuilt scalar loses
    // it. A node holds one inline comment: where the scalar's introducer
    // already gave it one (`key: # note` above the header), this one is kept
    // with the comments below that, marked as written behind the header.
    // The blanks can be most of the input, so their copy is one that can fail.
    let header_comment = block_scalar_header_comment(node).map(|(spaces, comment)| {
        let line_end_blanks = state.copy_blanks(comment.line_end_blanks);
        (
            spaces,
            comment.text.to_owned(),
            comment.unspaced,
            line_end_blanks,
        )
    });
    if let Some((spaces, text, unspaced, line_end_blanks)) = header_comment {
        if node.comments().inline.is_none() {
            node.set_inline_spaces(spaces);
            node.set_inline_comment(Some(text));
            node.set_inline_unspaced(unspaced);
            node.set_blanks_behind_inline(line_end_blanks);
        } else {
            node.head_comments_mut().push(HeadComment {
                text: text.into(),
                unspaced,
                below_introducer: true,
                behind_header: true,
                column_offset: 0,
                header_spaces: spaces,
                blank_after: 0,
                whitespace_after: Box::default(),
                line_end_blanks,
                above_marker: false,
                behind_marker: false,
                set_by_edit: false,
            });
        }
    }

    // Inline: a comment trailing this value on its own start line, or for a
    // flow collection on the line of its closing bracket. An empty value the
    // parser could not place (a key with no `:` at all, `{a, b}` or `? key`)
    // has no line of its own: its span is the start of the document, and a
    // comment there belongs to whatever really sits on that line. An empty
    // item is placed by its dash, which can sit there too.
    let unplaced = empty_at.is_none() && is_bare_empty(node) && node.span == Span::default();
    if is_value && !unplaced {
        // A comment behind the opening bracket that no entry took (`[ # note`
        // with the `]` on a later line) is the collection's own too. A node
        // holds one inline comment, so where its introducer has one, or its
        // closing bracket is about to get one, this one goes above instead.
        if bracketed && node.end_line != line {
            if let Some(comment) = context.comments.get(state.cursor) {
                if comment.span.line == line
                    && comment.span.column > column
                    && comment.span.offset < node.end_offset
                {
                    let introduced = node.comments().inline.is_some();
                    let closing_follows = context.comments[state.cursor + 1..]
                        .iter()
                        .find(|next| next.span.offset >= node.end_offset)
                        .is_some_and(|next| {
                            next.span.line == node.end_line
                                && !content_before(node, next, context.input)
                        });

                    if introduced || closing_follows {
                        node.head_comments_mut().push(HeadComment {
                            text: comment.text.as_str().into(),
                            unspaced: comment.unspaced,
                            below_introducer: introduced,
                            column_offset: 0,
                            behind_header: false,
                            header_spaces: 0,
                            blank_after: 0,
                            whitespace_after: Box::default(),
                            line_end_blanks: state.copy_blanks(&comment.line_end_blanks),
                            above_marker: false,
                            behind_marker: false,
                            set_by_edit: false,
                        });
                    } else {
                        state.record_blanks_before_inline(node, comment, context.input);
                        node.set_inline_comment(Some(comment.text.clone()));
                        node.set_inline_unspaced(comment.unspaced);
                        node.set_blanks_behind_inline(state.copy_blanks(&comment.line_end_blanks));
                    }
                    state.cursor += 1;
                }
            }
        }
    }

    // What is left inside the brackets stands above the closing one, past the
    // last entry. It ends the collection, whatever comes behind the bracket.
    if bracketed {
        while let Some(comment) = context.comments.get(state.cursor) {
            if comment.span.offset >= node.end_offset {
                break;
            }
            let line_end_blanks = state.copy_blanks(&comment.line_end_blanks);
            node.foot_comments_mut().push(FootComment {
                line_end_blanks,
                unspaced: comment.unspaced,
                ..FootComment::in_brackets(comment.text.as_str())
            });
            state.cursor += 1;
        }
    }

    if is_value && !unplaced {
        // A value left out with its `:` is at the end of its key. Below an empty
        // block scalar (`? |`) that is the line below, where a comment on a
        // line of its own is not behind the key.
        //
        // Only a flow collection and a scalar can end on another line than
        // they start on, with a comment behind that end. A block scalar ends
        // where the next line starts, and a comment there is not behind it.
        // A block collection has one behind the `? key` that opens it.
        let ends_inline = match &node.kind {
            YamlNodeKind::Scalar(_, style) => {
                !matches!(style, ScalarStyle::Literal | ScalarStyle::Folded)
            }
            _ => bracketed,
        };
        let (own_line, own_column) = if ends_inline {
            (node.end_line, node.end_column)
        } else {
            (line, column + 1)
        };
        if let Some(comment) = context.comments.get(state.cursor) {
            if comment.span.line == own_line
                && comment.span.column >= own_column
                && (empty_at.is_some() || !content_before(node, comment, context.input))
                && !(node.colon_left_out() && opens_its_line(comment, context.input))
            {
                let line_end_blanks = state.copy_blanks(&comment.line_end_blanks);
                if node.comments().inline.is_some() {
                    // Another comment already trails this entry: the
                    // introducer's own (`key: # note`, then `1 # this one` or
                    // `[1] # this one` below it), or the one behind an opening
                    // bracket. A node holds one of those, so this one goes on
                    // the line below the introducer.
                    node.head_comments_mut().push(HeadComment {
                        line_end_blanks,
                        unspaced: comment.unspaced,
                        ..HeadComment::below(comment.text.as_str())
                    });
                } else {
                    // Preserve the gap in front of the `#` so alignment padding
                    // survives a re-emit. It is the blanks right there: a `,`
                    // can sit between the value and them (`[1, # note`), and
                    // is written on its own.
                    state.record_blanks_before_inline(node, comment, context.input);
                    node.set_inline_comment(Some(comment.text.clone()));
                    node.set_inline_unspaced(comment.unspaced);
                    node.set_blanks_behind_inline(line_end_blanks);
                }
                state.cursor += 1;
            }
        }
    }
}

/// The comment behind the header of the block scalar `node` (`| # note`), with
/// the number of blanks in front of its `#`. `None` for any other node, and for
/// a header without a comment.
fn block_scalar_header_comment(node: &YamlNode) -> Option<(u32, CommentText<'_>)> {
    let YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded) = &node.kind else {
        return None;
    };

    let raw = node.comments().raw?;
    let header = raw.split(['\n', '\r']).next()?;

    // The style indicator, then the indentation and chomping indicators.
    let behind_indicators = header.get(1..)?.trim_start_matches(|indicator: char| {
        indicator.is_ascii_digit() || matches!(indicator, '+' | '-')
    });
    let comment = behind_indicators.trim_start_matches([' ', '\t']);
    let spaces = behind_indicators.len() - comment.len();

    let behind_sign = comment.strip_prefix('#')?;
    Some((spaces as u32, CommentText::split(behind_sign)))
}

/// Whether something other than its own entry stands between the end of `node`
/// and `comment`. Only blanks and the `,` that ends the entry may
/// (`[1, # note`, `{a: , # note`). Past a closing bracket the comment trails
/// the collection (`{a: } # note`), and past the next entry it is that entry's
/// (`[1, 2 # note`). An empty value ends where it stands, past its properties,
/// so the same goes for it (`{a: !t } # note`). A block scalar or collection
/// ends below a comment on its first line, so nothing stands in between.
fn content_before(node: &YamlNode, comment: &Comment, input: &str) -> bool {
    let end = match node.kind {
        YamlNodeKind::Null => node.span.offset,
        _ => node.end_offset,
    };
    input.get(end..comment.span.offset).is_some_and(|between| {
        // Only YAML's blanks: other white space (U+00A0) is content.
        // Read from the node on, so a long run of blanks in front of the
        // comment is not walked again for every entry on its line.
        let rest = between.trim_start_matches([' ', '\t']);
        let rest = rest
            .strip_prefix(',')
            .map_or(rest, |after| after.trim_start_matches([' ', '\t']));
        !rest.is_empty()
    })
}

/// Whether `node` is a flow collection written with its own brackets. The
/// single-pair mapping of a flow sequence (`[a: 1]`) is not: it is a flow
/// mapping without any. One whose key is a collection (`[[a]: 1]`) opens with
/// the bracket of that key, so it starts where its key does.
fn is_bracketed(node: &YamlNode, input: &str) -> bool {
    if node.style != NodeStyle::Flow {
        return false;
    }

    match &node.kind {
        YamlNodeKind::Sequence(_) => true,
        YamlNodeKind::Mapping(pairs) => {
            let opens_with_key = pairs.first().is_some_and(|(key, _)| {
                key.style == NodeStyle::Flow && key.span.offset == node.span.offset
            });
            !opens_with_key && input.as_bytes().get(node.span.offset) == Some(&b'{')
        }
        _ => false,
    }
}

/// The blanks (spaces or tabs) right in front of `offset` on its line: the
/// padding of what starts there from whatever precedes it.
fn blanks_in_front(offset: usize, input: &str) -> &str {
    let before = &input[..offset];
    &before[before.trim_end_matches([' ', '\t']).len()..]
}

/// Whether `node` is an empty node without properties: an empty entry
/// (`key:`, `-`) with nothing written for it but, perhaps, a comment.
fn is_bare_empty(node: &YamlNode) -> bool {
    matches!(node.kind, YamlNodeKind::Null) && node.tag().is_none() && node.anchor().is_none()
}

/// The byte offset at which each source line begins, for turning a byte offset
/// into an `(line, column)` pair. Line breaks are counted exactly as the scanner's
/// reader counts them: `\r\n` and `\r` are single breaks, and a leading BOM is not
/// content, so line 0 begins just after it (matching `column == 0` at the first
/// real character).
fn build_line_starts(input: &str) -> Result<Vec<usize>, OutOfMemory> {
    let first = if input.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let mut starts = vec![first];
    let bytes = input.as_bytes();
    let mut i = first;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                fallible::push(&mut starts, i + 1)?;
                i += 1;
            }
            b'\r' => {
                // `\r\n` is one break; the next line starts past both bytes.
                if bytes.get(i + 1) == Some(&b'\n') {
                    fallible::push(&mut starts, i + 2)?;
                    i += 2;
                } else {
                    fallible::push(&mut starts, i + 1)?;
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    Ok(starts)
}

/// The 0-based `(line, column)` of byte `offset`, counted from the start of its
/// line: the line is the one whose start is the greatest offset not exceeding
/// `offset`, and the column is a character count. An offset before the first
/// line (inside a leading BOM) is column 0 of it.
fn line_column(input: &str, line_starts: &[usize], offset: usize) -> (usize, usize) {
    // binary_search lands on the line directly (exact hit = line start,
    // column 0) or just past it (take the preceding line).
    let line = match line_starts.binary_search(&offset) {
        Ok(line) => line,
        Err(next) => next.saturating_sub(1),
    };
    let line_start = line_starts[line].min(offset);
    (line, input[line_start..offset].chars().count())
}

/// What composing a stream keeps besides its document roots: the source and
/// where its lines start, and what the walk over the events learns about the
/// layout and the data.
struct ComposeState<'input> {
    /// The original source, so a block scalar's verbatim slice can be captured
    /// for round-trip replay.
    input: &'input str,
    /// Byte offset of the start of each source line, so a node's exact
    /// `end_offset` can be turned into an `(end_line, end_column)` pair. Built
    /// once from `input`; see [`build_line_starts`].
    line_starts: Vec<usize>,
    /// The position [`Self::end_position`] worked out last, so the next one
    /// can count on from there instead of from the start of its line.
    end_cursor: EndCursor,
    /// Names of the `&anchor`s defined so far in the current document, so an
    /// `*alias` can be rejected when it names an anchor that has not been defined
    /// (an unknown or forward reference), matching the fast decoder and PyYAML.
    /// Anchors do not cross documents, so this is cleared at each document start.
    anchors_seen: HashSet<String>,
    /// The `%TAG` handles of the document being composed, so each tag records
    /// what it resolves to (see [`NodeTag`]). Empty for a document without
    /// `%TAG` directives, the common case, which then expands nothing.
    tag_handles: TagHandles,
    /// The `(line, column)` of every block sequence `-` whose item begins on a
    /// *later* line, the only shape where a comment can sit between the two
    /// (`- # note`). Comment attachment uses it to tell such a comment from a
    /// standalone comment line above the item. Recorded here because the dash
    /// position exists only while composing, and kept to the rare shape so an
    /// ordinary document allocates nothing.
    dash_positions: HashSet<(u32, u32)>,
    document_starts: Vec<usize>,
    /// The byte range of every empty document kept as verbatim text (see
    /// [`EmptyDocuments`]). Their comments are part of that text, so comment
    /// attachment must not hand them to a node as well.
    empty_document_ranges: Vec<(usize, usize)>,
    /// The empty documents of a stream that turned out to have no root to
    /// carry them (see [`ComposedStream`]).
    rootless_empty_documents: Vec<EmptyDocument>,
    /// Where the source of each document root lies, in step with the roots,
    /// for [`attach_document_texts`].
    document_extents: Vec<DocumentExtent>,
    /// The furthest end of any content of the document being composed: a
    /// scalar, an alias, or a flow collection's closing bracket.
    content_end: usize,
    /// Where the stream's last root ends: at the empty documents that follow
    /// it, or at the end of the input.
    stream_tail: usize,
    /// The decoder's data rules, for a load that hands the documents over as
    /// data. `None` for a round-trip document, which keeps aliases and complex
    /// keys as written.
    data: Option<DataReading>,
}

/// A source position already turned into its `(line, column)`: the byte
/// `offset`, the index of its line in `line_starts`, and its column in
/// characters.
#[derive(Clone, Copy)]
struct EndCursor {
    offset: usize,
    line: usize,
    column: usize,
}

/// Where a document root's source lies, as the stream loop learns it. Its
/// end is not known yet: that is settled once the comments are attached (see
/// [`attach_document_texts`]).
struct DocumentExtent {
    /// Where the empty documents before the root start, or the root's own
    /// start when it has none. The lines between the document before and
    /// this point are the root's lead.
    lead_end: usize,
    /// Where the root's own document starts: its first directive, its `---`,
    /// or the line its content starts on. The first root starts with the
    /// stream, so the comments above it are its own.
    own_start: usize,
    /// The furthest end of the root's content. Its text never ends before
    /// it, whatever the lines up to there look like.
    content_end: usize,
    /// Where the `...` that closed the document is, when it has one.
    end_marker: Option<Span>,
    /// Where the `---` of the document is, when it has one.
    marker: Option<Span>,
    /// Whether nothing comes before the document in the stream, not even an
    /// empty one.
    opens_stream: bool,
}

/// An empty document whose end is not known yet: it runs until the next
/// document starts, which the stream loop only learns later.
struct PendingEmptyDocument {
    start: usize,
    has_directives: bool,
    explicit_end: bool,
}

impl<'input> ComposeState<'input> {
    fn new(input: &'input str, data: Option<DataReading>) -> Result<Self, OutOfMemory> {
        let line_starts = build_line_starts(input)?;
        // Counting starts where the first line does, past a leading BOM.
        let end_cursor = EndCursor {
            offset: line_starts[0],
            line: 0,
            column: 0,
        };

        Ok(Self {
            input,
            line_starts,
            end_cursor,
            anchors_seen: HashSet::new(),
            tag_handles: TagHandles::new(),
            dash_positions: HashSet::new(),
            document_starts: Vec::new(),
            empty_document_ranges: Vec::new(),
            rootless_empty_documents: Vec::new(),
            document_extents: Vec::new(),
            content_end: 0,
            stream_tail: input.len(),
            data,
        })
    }

    /// Turn a run of consecutive empty documents into their verbatim records.
    /// Each one ends where the next begins; the last ends at `end`, the start of
    /// the document after the run (or the end of the input).
    fn finish_empty_run(
        &mut self,
        run: &mut Vec<PendingEmptyDocument>,
        end: usize,
    ) -> Vec<EmptyDocument> {
        let ends: Vec<usize> = run
            .iter()
            .skip(1)
            .map(|pending| pending.start)
            .chain(std::iter::once(end))
            .collect();

        run.drain(..)
            .zip(ends)
            .map(|(pending, end)| {
                self.empty_document_ranges.push((pending.start, end));
                EmptyDocument {
                    text: self.input[pending.start..end].to_owned(),
                    has_directives: pending.has_directives,
                    explicit_end: pending.explicit_end,
                }
            })
            .collect()
    }

    /// Hand the run of empty documents before `node` to it, so a stream rebuilt
    /// from the tree still holds them. `start` is where `node`'s own document
    /// begins, which is where the run ends.
    fn attach_empty_run(
        &mut self,
        node: &mut YamlNode,
        run: &mut Vec<PendingEmptyDocument>,
        start: usize,
    ) {
        if run.is_empty() {
            return;
        }

        let before = self.finish_empty_run(run, start);
        node.set_empty_documents(Some(Box::new(EmptyDocuments {
            before,
            after: Vec::new(),
        })));
    }

    /// Hand the run of empty documents that ends the stream to the last root.
    /// A stream of nothing but empty documents has no root to carry them, so
    /// the stream keeps them itself.
    fn finish_stream(&mut self, documents: &mut [YamlNode], run: &mut Vec<PendingEmptyDocument>) {
        if run.is_empty() {
            return;
        }

        self.stream_tail = run[0].start;
        let run = self.finish_empty_run(run, self.input.len());
        match documents.last_mut() {
            Some(last) => {
                last.empty_documents_or_default().after = run;
            }
            None => self.rootless_empty_documents = run,
        }
    }

    /// Record where the root about to join `documents` lies. `start` is
    /// where its document begins, `marker` its `---`, `end_marker` its `...`,
    /// and `run` holds the empty documents before it, not yet handed to it.
    fn push_document_extent(
        &mut self,
        documents: &[YamlNode],
        run: &[PendingEmptyDocument],
        start: usize,
        marker: Option<Span>,
        end_marker: Option<Span>,
    ) -> Result<(), OutOfMemory> {
        let opens_stream = documents.is_empty() && run.is_empty();
        let own_start = if opens_stream {
            // Past a byte order mark, which the emitter writes itself.
            self.line_starts[0]
        } else {
            start
        };
        let extent = DocumentExtent {
            lead_end: run.first().map_or(own_start, |pending| pending.start),
            own_start,
            content_end: self.content_end,
            end_marker,
            marker,
            opens_stream,
        };
        fallible::push(&mut self.document_extents, extent)
    }

    /// Where the document about to join `documents` starts, for the source
    /// slice [`compose_all_with_source`] hands out with it. The first document
    /// owns everything before it.
    fn push_document_start(
        &mut self,
        documents: &[YamlNode],
        start: usize,
    ) -> Result<(), OutOfMemory> {
        let start = if documents.is_empty() { 0 } else { start };
        fallible::push(&mut self.document_starts, start)
    }

    /// Where an empty document kept as text starts. The first document of the
    /// stream also owns whatever comes before its `---`, up to a byte order
    /// mark (the emitter writes that mark itself).
    fn empty_document_start(
        &self,
        documents: &[YamlNode],
        run: &[PendingEmptyDocument],
        start: usize,
    ) -> usize {
        if !documents.is_empty() || !run.is_empty() {
            return start;
        }

        if self.input.starts_with('\u{FEFF}') {
            '\u{FEFF}'.len_utf8()
        } else {
            0
        }
    }

    /// Remember a block sequence `-` whose item starts on a later line, so
    /// comment attachment can recognise a comment left on the dash's own line.
    /// An item that opens on the dash line (the ordinary `- item`) has no room
    /// for one and is not recorded.
    fn record_detached_dash(&mut self, node: &YamlNode, dash_span: Span) {
        if node.span.line > dash_span.line {
            self.dash_positions
                .insert((dash_span.line, dash_span.column));
        }
    }

    /// The exact 0-based `(line, column)` of the source position at byte `offset`,
    /// matching the scanner's line/column basis (a leading BOM and `\r`/`\r\n`/`\n`
    /// breaks are counted exactly as the reader counts them, and the column is a
    /// character count, not a byte count). `offset` must be a character boundary,
    /// which every node `end_offset` is.
    ///
    /// Counting the column from the start of the line costs the line's length
    /// per node, which on one long line (minified JSON) adds up to the square of
    /// it. Nodes finish in the order their ends appear in the source, so the
    /// offset asked for is nearly always on the line of the previous one and not
    /// before it: the column then counts on from that previous position. A step
    /// back on the same line counts from whichever of the two is closer, so it
    /// never costs more than starting over, and it leaves the cursor where it
    /// was: an empty node placed earlier must not cost the next one the line.
    fn end_position(&mut self, offset: usize) -> (u32, u32) {
        let cursor = self.end_cursor;
        let cursor_line_start = self.line_starts[cursor.line];
        let next_line_start = self
            .line_starts
            .get(cursor.line + 1)
            .copied()
            .unwrap_or(usize::MAX);

        let (line, column) = if !(cursor_line_start..next_line_start).contains(&offset) {
            line_column(self.input, &self.line_starts, offset)
        } else if offset >= cursor.offset {
            let counted = self.input[cursor.offset..offset].chars().count();
            (cursor.line, cursor.column + counted)
        } else if cursor.offset - offset < offset - cursor_line_start {
            let counted = self.input[offset..cursor.offset].chars().count();
            (cursor.line, cursor.column - counted)
        } else {
            let counted = self.input[cursor_line_start..offset].chars().count();
            (cursor.line, counted)
        };

        // Only move forward. That also skips an offset inside a leading BOM:
        // the cursor starts past it, and column 0 there is no position to
        // count on from.
        if offset >= cursor.offset {
            self.end_cursor = EndCursor {
                offset,
                line,
                column,
            };
        }

        (line as u32, column as u32)
    }

    /// Start a new document: anchors do not cross a document boundary, so a
    /// `*alias` cannot reach an `&anchor` from an earlier one. Neither do `%TAG`
    /// handles: the document gets its own, `tag_handles`.
    fn start_document(&mut self, tag_handles: TagHandles) {
        self.anchors_seen.clear();
        self.tag_handles = tag_handles;
        if let Some(data) = &mut self.data {
            data.start_document();
        }
    }

    /// Hold the mapping key `key`, whose entry starts at `span`, to the data
    /// rules. Called once its value is composed, where the decoder checks it.
    fn check_key(&self, key: &YamlNode, span: Span) -> Result<(), DecodeError> {
        match &self.data {
            Some(data) => data.check_key(key, span),
            None => Ok(()),
        }
    }

    /// Check an alias against the document so far: it must name an anchor
    /// already defined in this document (an unknown or forward reference is
    /// an error, not a silent null), as the fast decoder and PyYAML require.
    fn read_alias(&mut self, name: &str, span: Span) -> Result<(), DecodeError> {
        if !self.anchors_seen.contains(name) {
            return Err(ScanError::new(format!("unknown alias: *{}", shown(name)), span).into());
        }
        if let Some(data) = &mut self.data {
            data.read_alias(name, span)?;
        }
        Ok(())
    }

    /// Record where `node` ends: at byte `offset`, and the line and column that
    /// is.
    ///
    /// An alias is one line of text, so its end counts on from its start, a
    /// position the scanner already placed. Counting the line instead would
    /// cost the line's length per alias on one long line of them (an alias
    /// bomb written as one flow sequence).
    /// `aliases_end_where_the_line_count_puts_them` holds the two alike.
    fn set_end(&mut self, node: &mut YamlNode, offset: usize) {
        let (end_line, end_column) = if let YamlNodeKind::Alias(name) = &node.kind {
            let columns = 1 + name.chars().count();
            (node.span.line, node.span.column + columns as u32)
        } else {
            self.end_position(offset)
        };
        node.end_offset = offset;
        node.end_line = end_line;
        node.end_column = end_column;
    }

    /// Give a composed node its anchor and tag, and what follows from its
    /// source: where it ends, and the verbatim text a scalar the emitter cannot
    /// rebuild replays. `source_end` is where its source ends.
    fn finish_node(
        &mut self,
        node: &mut YamlNode,
        anchor: Option<String>,
        tag: Option<String>,
        source_end: usize,
    ) -> Result<(), OutOfMemory> {
        // Record this node's anchor only now, after its children are composed, so
        // a self-referential alias (`&a [*a]`) is still an unknown reference when
        // the inner `*a` is reached, matching the fast decoder.
        if let Some(name) = &anchor {
            self.anchors_seen.insert(name.clone());
        }
        node.set_anchor(anchor);
        node.set_tag(tag.map(|tag| NodeTag::resolving(tag, &self.tag_handles)));
        // The data rules measure the node with its tag, so record it after.
        if let (Some(name), Some(data)) = (node.anchor(), &mut self.data) {
            data.define_anchor(name, node);
        }

        let start = node.span.offset;

        // A block scalar cannot be reconstructed (folding a `>` discards the
        // original line breaks), so keep its verbatim source for the emitter to
        // replay. It ends with that source, before the next line's indentation.
        if let YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded) = &node.kind {
            let followed = source_end < self.input.len();
            let raw = without_next_line_indent(&self.input[start..source_end], followed);
            node.set_raw(Some(fallible::copy_text(raw)?));
            self.set_end(node, start + raw.len());
            return Ok(());
        }
        self.set_end(node, source_end);

        // A plain or quoted scalar written across several lines loses those line
        // breaks once folded into its value, so keep its source too. The emitter
        // replays it where the layout around it still holds it; single-line
        // scalars rebuild exactly from their value and need no copy.
        //
        // One exception: a scalar that holds a YAML 1.1 line break (NEL, LS,
        // PS) raw. The emitter escapes those in a scalar it writes anew, so
        // keep the source to replay, and to tell it the author wrote them raw:
        // an unedited scalar keeps its bytes (see `keeps_raw_yaml_11_breaks`
        // in the emitter).
        //
        // Another: a double-quoted scalar that writes a character another way
        // than the emitter would (`"\u00C4"`, `"\x41"`, `"\/"`, a raw tab).
        if let YamlNodeKind::Scalar(
            value,
            style @ (ScalarStyle::Plain | ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted),
        ) = &node.kind
        {
            let raw = self.input.get(start..source_end).filter(|raw| {
                raw.contains(['\n', '\r'])
                    || crate::emit_util::contains_yaml_11_line_break(raw)
                    || (*style == ScalarStyle::DoubleQuoted && !rebuilds_as_written(raw, value))
            });
            node.set_raw(raw.map(fallible::copy_text).transpose()?);
        }
        Ok(())
    }
}

/// Whether the emitter writes `value` in double quotes the way its one-line
/// source `raw` has it. It does not where the source escapes a character the
/// emitter writes as itself (`\u00C4`, `\x41`, `\/`), picks another escape
/// than the emitter does (`\e` for `\x1b`), or has a tab the emitter escapes.
///
/// A source with only the escapes the emitter writes too (`\n`, `\"`, `\\`)
/// is settled by a look at its bytes, which covers nearly every scalar. The
/// rest is written out and compared.
fn rebuilds_as_written(raw: &str, value: &str) -> bool {
    let mut bytes = raw.bytes();
    let mut only_escapes_the_emitter_writes = true;
    while let Some(byte) = bytes.next() {
        match byte {
            b'\t' => return false,
            b'\\' => {
                let escaped = bytes.next();
                only_escapes_the_emitter_writes &= matches!(
                    escaped,
                    Some(b'"' | b'\\' | b'n' | b'r' | b't' | b'0' | b'N' | b'L' | b'P')
                );
            }
            _ => {}
        }
    }
    if only_escapes_the_emitter_writes {
        return true;
    }

    let mut rebuilt = fallible::Output::default();
    crate::emit_util::push_double_quoted(&mut rebuilt, value);
    *rebuilt == *raw.as_bytes()
}

/// Whether `event` is an empty node with no properties: the parser's
/// stand-in for a node the source leaves out (a missing value, an empty key,
/// an empty document). Such a node has no position of its own, so the
/// composer places its null where the source form puts it.
fn is_missing_node(event: &Event<'_>) -> bool {
    matches!(
        &event.kind,
        EventKind::Scalar { properties: None, .. } if is_empty_node(event)
    )
}

/// Whether `span` sits right after a `:` in `input`: where the parser puts a
/// block mapping value the source leaves out.
fn follows_colon(input: &str, span: Span) -> bool {
    span.offset
        .checked_sub(1)
        .is_some_and(|before| input.as_bytes().get(before) == Some(&b':'))
}

/// Whether the value left out at `value` has a `:` in front of it, behind the
/// explicit key of a block mapping that ends at `key_end`.
///
/// Without one, `value` is at the next token or at the end of the input. What
/// ends there in a `:` can be the key itself (`? *name:`, `? - a:`), or a
/// comment below it (`# note:`).
fn has_value_indicator(input: &str, key_end: usize, value: Span) -> bool {
    if value.offset <= key_end || !follows_colon(input, value) {
        return false;
    }

    let behind_key = &input[key_end..value.offset];
    let line_start = behind_key.rfind(['\n', '\r']).map_or(0, |at| at + 1);
    let line = &behind_key[line_start..];
    without_comment(line).len() == line.len()
}

/// Whether `span` sits on a flow entry's `,`.
fn at_flow_entry(input: &str, span: Span) -> bool {
    input.as_bytes().get(span.offset) == Some(&b',')
}

/// Whether `event` is an empty node, with or without properties (`key: &a`
/// has an anchored one). It has no source of its own, which tells it apart
/// from an empty quoted scalar.
fn is_empty_node(event: &Event<'_>) -> bool {
    matches!(
        &event.kind,
        EventKind::Scalar { value, style: ScalarStyle::Plain, .. } if value.is_empty()
    ) && event.end_offset == event.span.offset
}

/// The indicators in front of the node `event` starts.
fn indicators_of<'event>(event: &'event Event<'_>) -> Option<&'event Indicators> {
    match &event.kind {
        EventKind::Scalar { indicators, .. }
        | EventKind::MappingStart { indicators, .. }
        | EventKind::SequenceStart { indicators, .. }
        | EventKind::Alias { indicators, .. } => indicators.as_deref(),
        _ => None,
    }
}

/// Where the `?` stands when the node `event` starts is a mapping key written
/// after one.
fn explicit_key_of(event: &Event<'_>) -> Option<Span> {
    indicators_of(event).and_then(|indicators| indicators.explicit_key)
}

/// Where the `-` stands when the node `event` starts is an entry of a block
/// sequence.
fn dash_of(event: &Event<'_>) -> Option<Span> {
    indicators_of(event).and_then(|indicators| indicators.dash)
}

/// The round-trip composer: reads the parser's events into [`YamlNode`]
/// trees.
///
/// The parser owns the grammar and the stream rules, so what is left here is
/// building the nodes and keeping what the emitter needs to write the source
/// back as it was. One thing is the composer's own: where a node the source
/// leaves out sits. The parser puts an empty node where the node would have
/// started; the composer keeps the positions it always gave them instead (see
/// [`Self::compose_mapping`]), which comment attachment, `locate()` and
/// `__line__` read.
struct Composer<'input> {
    parser: Parser<'input>,
    /// The event after the one just read, when the composer had to look at
    /// it first. Only a flow sequence item does (see
    /// [`Self::compose_sequence`]).
    peeked: Option<Event<'input>>,
    state: ComposeState<'input>,
    /// The lowest column a line of a flow collection can start in where the
    /// composer is: one past the column of the block mapping or sequence
    /// around it, or 0 without one. The emitter calls it the continuation
    /// floor.
    line_floor: u32,
    /// Whether the composer is inside a flow collection.
    in_flow: bool,
    /// Whether the node composed next is an explicit block key or the value of
    /// one, which stands behind a `?` or a `:` of its own.
    behind_indicator: bool,
}

impl<'input> Composer<'input> {
    fn new(
        input: &'input str,
        file_id: u32,
        options: ParseOptions,
        data: Option<DataReading>,
    ) -> Result<Self, OutOfMemory> {
        let mut parser = Parser::new_with_file_id(input, file_id).with_options(options);
        parser.set_record_comments(true);
        parser.set_record_dashes(true);
        Ok(Self {
            parser,
            peeked: None,
            line_floor: 0,
            in_flow: false,
            behind_indicator: false,
            state: ComposeState::new(input, data)?,
        })
    }

    /// Compose the whole stream, then hand over what it learned.
    fn compose(mut self, keep_empty: bool) -> Result<Composition<'input>, DecodeError> {
        let nodes = match self.compose_stream(keep_empty) {
            Ok(nodes) => nodes,
            // A scanner error anywhere wins over an error found earlier in
            // the stream, the order the decoder reports in too (see "Which
            // error wins" in the parser's module docs).
            // Running out of memory says nothing about the input.
            Err(error) if error.kind == DecodeErrorKind::OutOfMemory => return Err(error),
            Err(error) => return Err(self.parser.later_scan_error().map_or(error, Into::into)),
        };

        let comments = self.parser.take_comments();
        let had_bom = self.parser.had_bom();
        Ok(Composition::new(nodes, comments, self.state, had_bom)?)
    }

    fn next_event(&mut self) -> Result<Event<'input>, DecodeError> {
        let event = match self.peeked.take() {
            Some(event) => event,
            None => self.parser.next_event()?,
        };

        // A node's text ends where its event does. A block collection's end,
        // an empty node and the document markers take no text of their own:
        // their end is where they start, or, for a `...`, not the content's.
        let takes_text = event.end_offset > event.span.offset
            && !matches!(
                event.kind,
                EventKind::DocumentStart { .. } | EventKind::DocumentEnd { .. }
            );
        if takes_text {
            self.state.content_end = self.state.content_end.max(event.end_offset);
        }
        Ok(event)
    }

    fn peek_event(&mut self) -> Result<&Event<'input>, DecodeError> {
        if self.peeked.is_none() {
            let event = self.parser.next_event()?;
            self.peeked = Some(event);
        }
        Ok(self.peeked.as_ref().expect("an event is peeked"))
    }

    /// Compose every document of the stream. With `keep_empty`, a document
    /// with a `---` and nothing in it is a null root; without, it is kept as
    /// text for a neighbouring root to carry (see [`EmptyDocuments`]).
    fn compose_stream(&mut self, keep_empty: bool) -> Result<Vec<YamlNode>, DecodeError> {
        let mut documents = Vec::new();
        // Empty documents that are not kept as null nodes, since the last root.
        // The next root carries them, or the last root when they end the stream.
        let mut empty_run: Vec<PendingEmptyDocument> = Vec::new();

        loop {
            let event = self.next_event()?;
            let (explicit_start, directives) = match event.kind {
                EventKind::StreamStart => continue,
                EventKind::StreamEnd => break,
                EventKind::DocumentStart {
                    explicit,
                    directives,
                } => (explicit, directives),
                other => unreachable!("not a stream-level event: {other:?}"),
            };

            // A document's source starts at its first directive, if it has
            // any, and its directives are replayed as written.
            let marker_span = event.span;
            let (document_start, directive_texts, tag_handles) = match directives {
                Some(directives) => {
                    let Directives {
                        tag_handles,
                        texts,
                        start,
                    } = *directives;
                    (start.offset, texts, tag_handles)
                }
                None => (marker_span.offset, Vec::new(), TagHandles::new()),
            };
            self.state.start_document(tag_handles);
            self.state.content_end = 0;

            let root_event = self.next_event()?;
            let root = if is_missing_node(&root_event) {
                None
            } else {
                let start = node_start(&root_event).offset;
                let mut root = self.compose_node(root_event)?;
                record_indentation(&mut root, 0, self.state.input);
                record_root_line_start(&mut root, start, self.state.input)?;
                Some(root)
            };

            let end = self.next_event()?;
            let EventKind::DocumentEnd {
                explicit: explicit_end,
            } = end.kind
            else {
                unreachable!("a document ends with DocumentEnd: {:?}", end.kind);
            };
            let end_marker = explicit_end.then_some(end.span);

            if !explicit_start {
                // A document without `---` exists only for its root. Its root
                // starts at its first event, which can sit past the line's
                // indentation, an anchor or tag, or a key (`  &a key: v`). The
                // root re-emits that whole line itself, so the empty documents
                // before it end at the start of the line.
                if let Some(mut node) = root {
                    let line_start = line_start_of(self.state.input, document_start);
                    self.state.push_document_extent(
                        &documents, &empty_run, line_start, None, end_marker,
                    )?;
                    self.state
                        .attach_empty_run(&mut node, &mut empty_run, line_start);
                    self.state.push_document_start(&documents, document_start)?;
                    fallible::push(&mut documents, node)?;
                }
                continue;
            }

            match root {
                Some(mut node) => {
                    // Record the `---` so the marker is preserved on re-emission,
                    // with the blanks its line ends in.
                    node.explicit_start = true;
                    let behind_marker = marker_span.offset + "---".len();
                    let blanks = blanks_through_line_end(behind_marker, self.state.input);
                    node.set_blanks_behind_start_marker(
                        fallible::copy_text(blanks)?.into_boxed_str(),
                    );
                    node.set_directives(directive_texts.into_boxed_slice());
                    self.state.push_document_extent(
                        &documents,
                        &empty_run,
                        document_start,
                        Some(marker_span),
                        end_marker,
                    )?;
                    self.state
                        .attach_empty_run(&mut node, &mut empty_run, document_start);
                    self.state.push_document_start(&documents, document_start)?;
                    fallible::push(&mut documents, node)?;
                }
                None if keep_empty => {
                    // A lone/trailing `---` with no body is still a document
                    // (a null one) when the caller counts documents.
                    let mut node = YamlNode::new(YamlNodeKind::Null, marker_span);
                    node.explicit_start = true;
                    node.set_directives(directive_texts.into_boxed_slice());
                    self.state.push_document_extent(
                        &documents,
                        &empty_run,
                        document_start,
                        Some(marker_span),
                        end_marker,
                    )?;
                    self.state.push_document_start(&documents, document_start)?;
                    fallible::push(&mut documents, node)?;
                }
                None => {
                    // Without a node of its own, an empty document is kept as
                    // its verbatim text, directives included, for a
                    // neighbouring root to carry.
                    let start =
                        self.state
                            .empty_document_start(&documents, &empty_run, document_start);
                    empty_run.push(PendingEmptyDocument {
                        start,
                        has_directives: !directive_texts.is_empty(),
                        explicit_end,
                    });
                }
            }
        }

        self.state.finish_stream(&mut documents, &mut empty_run);
        Ok(documents)
    }

    /// Compose the node `event` starts. An empty node without properties is
    /// the caller's to place (see [`is_missing_node`]); with properties it is
    /// a null at the parser's position for it.
    fn compose_node(&mut self, event: Event<'input>) -> Result<YamlNode, DecodeError> {
        // Grow the native stack if it is running low, so deeply nested input
        // (bounded above by the parser's `MAX_DEPTH`) cannot overflow a small
        // thread stack before the cap fires. See [`crate::stack`].
        crate::stack::guard(|| self.compose_node_inner(event))
    }

    fn compose_node_inner(&mut self, event: Event<'input>) -> Result<YamlNode, DecodeError> {
        let span = event.span;
        let event_end = event.end_offset;
        let empty = is_empty_node(&event);
        let behind_indicator = std::mem::take(&mut self.behind_indicator);

        let (properties, mut node, end) = match event.kind {
            EventKind::Scalar {
                value,
                style,
                properties,
                ..
            } => {
                // A tag or anchor with no node after it still yields a node,
                // so the property is not silently dropped: `key: !include`
                // with no argument becomes a tagged null the include resolver
                // rejects, and `key: &a` an anchored null.
                let kind = if empty {
                    YamlNodeKind::Null
                } else {
                    // The round-trip AST owns its scalar text (the document
                    // outlives the borrowed input).
                    YamlNodeKind::Scalar(fallible::into_owned(value)?, style)
                };
                (properties, YamlNode::new(kind, span), event_end)
            }

            EventKind::MappingStart {
                properties, flow, ..
            } => {
                let outer_floor = self.line_floor;
                if !flow {
                    self.line_floor = span.column + 1;
                }
                let outer_flow = std::mem::replace(&mut self.in_flow, flow);
                let (pairs, end) = self.compose_mapping(flow, span.column)?;
                self.in_flow = outer_flow;
                self.line_floor = outer_floor;

                let mut node = YamlNode::new(YamlNodeKind::Mapping(pairs), span)
                    .with_style(collection_style(flow));
                if flow {
                    record_flow_blanks(&mut node, end, self.state.input, self.line_floor)?;
                }
                (properties, node, end)
            }

            EventKind::SequenceStart {
                properties, flow, ..
            } => {
                let outer_floor = self.line_floor;
                let outer_flow = std::mem::replace(&mut self.in_flow, flow);
                let (items, end) = self.compose_sequence(flow)?;
                self.in_flow = outer_flow;
                self.line_floor = outer_floor;

                let mut node = YamlNode::new(YamlNodeKind::Sequence(items), span)
                    .with_style(collection_style(flow));
                if flow {
                    record_flow_blanks(&mut node, end, self.state.input, self.line_floor)?;
                }
                (properties, node, end)
            }

            // The parser refuses an alias with properties of its own.
            EventKind::Alias { name, .. } => {
                self.state.read_alias(&name, span)?;
                (
                    None,
                    YamlNode::new(YamlNodeKind::Alias(name), span),
                    event_end,
                )
            }

            other => unreachable!("not a node event: {other:?}"),
        };

        let (anchor, tag) = match properties {
            Some(properties) => {
                let place = PropertiesPlace {
                    line_floor: self.line_floor,
                    in_flow: self.in_flow,
                    behind_indicator,
                    empty,
                };
                record_properties_layout(&mut node, &properties, &place, self.state.input)?;
                (properties.anchor, properties.tag)
            }
            None => (None, None),
        };
        self.state.finish_node(&mut node, anchor, tag, end)?;
        if self.in_flow || behind_indicator {
            node.set_text_floor(self.line_floor);
        }
        Ok(node)
    }

    /// The entries of a mapping that starts at `column`, up to and including
    /// its `MappingEnd`, and where its source ends (see [`collection_end`]).
    /// Keys and values alternate.
    ///
    /// A key or value the source leaves out is a null placed where the
    /// composer always placed it: an empty implicit key (`: v`) at its `:`,
    /// which is where the parser puts it, a missing value just past its `:`
    /// or, in a flow mapping with no `:`, at the `,` that ends its entry, and
    /// an empty explicit key (`?` alone) or any other missing value at no
    /// position (`Span::default()`).
    fn compose_mapping(
        &mut self,
        flow: bool,
        column: u32,
    ) -> Result<(Vec<(YamlNode, YamlNode)>, usize), DecodeError> {
        let mut pairs = Vec::new();
        let mut entries_end = 0;

        let end_event = loop {
            let key_event = self.next_event()?;
            if matches!(key_event.kind, EventKind::MappingEnd) {
                break key_event;
            }

            // The decoder reports a problem with a key at its `?`, or where
            // the key starts, its properties included.
            let explicit = explicit_key_of(&key_event);
            let key_span = explicit.unwrap_or_else(|| node_start(&key_event));
            // Where a scalar or alias key ends, or the `?` of an empty one, for
            // placing a value it goes without. A flow collection's end is only
            // known once it is read.
            let missing = is_missing_node(&key_event);
            let inline_key_end = match key_event.kind {
                _ if missing && explicit.is_some() => Some(past_indicator(explicit)),
                EventKind::Scalar { .. } | EventKind::Alias { .. } => Some(key_event.end_offset),
                _ => None,
            };
            let mut key = if missing {
                if explicit.is_some() {
                    // With no position, only a serial tells it apart from
                    // another empty `?` key of this mapping.
                    YamlNode::new(YamlNodeKind::Null, Span::default()).with_fresh_serial()
                } else {
                    YamlNode::new(YamlNodeKind::Null, key_event.span)
                }
            } else {
                self.behind_indicator = !flow && explicit.is_some();
                self.compose_node(key_event)?
            };
            // Remember an author-written `?` so re-emission after an edit keeps
            // the explicit-key form instead of collapsing it.
            key.explicit_key = explicit.is_some();
            record_indentation(&mut key, column, self.state.input);
            if !flow && explicit.is_some() {
                record_place_behind_indicator(&mut key, column, self.state.input);
            }
            let inline_key_end =
                inline_key_end.or((key.style == NodeStyle::Flow).then_some(key.end_offset));

            let value_event = self.next_event()?;
            let key_end = key.end_offset.max(past_indicator(explicit));
            let colon_left_out = !flow
                && explicit.is_some()
                && is_missing_node(&value_event)
                && !has_value_indicator(self.state.input, key_end, value_event.span);
            let mut value = if is_missing_node(&value_event) {
                // The parser places a value left out after a `:` just past it
                // (`key:`, `{a: , b: 1}`). With no `:` at all it stands at the
                // next token. A `,` there still ends this entry (`{a, b}`), so
                // a comment past it is the entry's own. Otherwise the token can
                // sit lines further down (`{a # note` then `}`, or `? a # note`
                // then the next key): the value of a scalar, alias or flow
                // collection key goes right after the key instead, so a comment
                // trailing the key stays the entry's own. A block collection
                // key's value gets no position.
                let input = self.state.input;
                let span = if (!colon_left_out && follows_colon(input, value_event.span))
                    || (flow && at_flow_entry(input, value_event.span))
                {
                    value_event.span
                } else if let Some(end) = inline_key_end {
                    self.after_key(end, value_event.span.file_id)
                } else {
                    Span::default()
                };
                let mut value = YamlNode::new(YamlNodeKind::Null, span);
                value.set_colon_left_out(colon_left_out);
                value
            } else {
                self.behind_indicator = !flow && explicit.is_some();
                self.compose_node(value_event)?
            };
            record_indentation(&mut value, column, self.state.input);
            if !flow {
                record_line_indentation(&mut value, column, self.state.input)?;
            }
            if !flow && explicit.is_some() {
                record_place_behind_indicator(&mut value, column, self.state.input);
            }

            self.state.check_key(&key, key_span)?;
            entries_end = entries_end
                .max(past_indicator(explicit))
                .max(key.end_offset)
                .max(value.end_offset);
            fallible::push(&mut pairs, (key, value))?;
        };

        Ok((pairs, collection_end(flow, &end_event, entries_end)))
    }

    /// The items of a sequence, up to and including its `SequenceEnd`, and
    /// where its source ends (see [`collection_end`]).
    fn compose_sequence(&mut self, flow: bool) -> Result<(Vec<YamlNode>, usize), DecodeError> {
        let mut items = Vec::new();
        let mut entries_end = 0;

        let end_event = loop {
            let item_event = self.next_event()?;
            match &item_event.kind {
                EventKind::SequenceEnd => break item_event,
                // In a flow sequence `a: b` is a one-entry mapping (`[a: b]` is
                // `[{a: b}]`), kept as such so the structure survives the
                // round-trip.
                EventKind::MappingStart {
                    single_pair: true, ..
                } => {
                    let pair = self.compose_single_pair(item_event.span)?;
                    fallible::push(&mut items, pair)?;
                    continue;
                }
                _ => {}
            }

            // An empty block entry (`-` alone) is a null at its `-`.
            let dash = dash_of(&item_event);
            let key_span = node_start(&item_event);
            if let Some(dash) = dash {
                self.line_floor = dash.column + 1;
            }
            let mut node = if is_missing_node(&item_event) {
                YamlNode::new(YamlNodeKind::Null, dash.unwrap_or(item_event.span))
            } else {
                self.compose_node(item_event)?
            };

            if let Some(dash) = dash {
                record_place_after_dash(&mut node, dash, self.state.input)?;
                mark_dash_pad(&mut node, dash, self.state.input)?;
                self.state.record_detached_dash(&node, dash);
            }

            // `[[a]: b]`: the `:` that makes the collection just read a pair's
            // key comes after it, so the parser says so after the fact.
            if flow && matches!(self.peek_event()?.kind, EventKind::RetroactivePair) {
                self.next_event()?;
                node = self.compose_retroactive_pair(node, key_span)?;
            }

            entries_end = entries_end.max(past_indicator(dash)).max(node.end_offset);
            fallible::push(&mut items, node)?;
        };

        Ok((items, collection_end(flow, &end_event, entries_end)))
    }

    /// Where a mapping value left out goes when its entry has no `:` either:
    /// right after the key, which ends at `key_end`.
    fn after_key(&mut self, key_end: usize, file_id: u32) -> Span {
        let (line, column) = self.state.end_position(key_end);
        Span::new(file_id, line, column, key_end)
    }

    /// The single-pair mapping of a flow sequence whose key, `key`, was read
    /// before the parser knew it was one. Its value and the pair's
    /// `MappingEnd` follow. The decoder reports a problem with the key at
    /// `key_span`, where it starts.
    fn compose_retroactive_pair(
        &mut self,
        key: YamlNode,
        key_span: Span,
    ) -> Result<YamlNode, DecodeError> {
        let pair_span = key.span;
        let value_event = self.next_event()?;
        let value = if is_missing_node(&value_event) {
            // The `:` is what made this a pair, so the value is placed past it.
            YamlNode::new(YamlNodeKind::Null, value_event.span)
        } else {
            self.compose_node(value_event)?
        };
        self.expect_mapping_end()?;

        self.state.check_key(&key, key_span)?;
        Ok(self.single_pair(key, value, pair_span, None))
    }

    /// A flow sequence's `key: value` entry, after its `MappingStart` at
    /// `pair_span`: where its `?` stands, or where its key starts.
    fn compose_single_pair(&mut self, pair_span: Span) -> Result<YamlNode, DecodeError> {
        let key_event = self.next_event()?;
        let explicit = explicit_key_of(&key_event);
        let missing = is_missing_node(&key_event);
        let mut key = if missing {
            YamlNode::new(YamlNodeKind::Null, pair_span)
        } else {
            self.compose_node(key_event)?
        };
        key.explicit_key = explicit.is_some();

        // The pair sits at its `?`, or at the `:` of a key the source leaves
        // out (`[: v]`). Any other key opens the pair itself, so the pair sits
        // where the key does: at its own token, past any properties
        // (`[&c c: d]`, `[!t : v]`).
        let pair_span = if explicit.is_some() || missing {
            pair_span
        } else {
            key.span
        };

        let value_event = self.next_event()?;
        let value = if is_missing_node(&value_event) {
            let span = if follows_colon(self.state.input, value_event.span) {
                value_event.span
            } else {
                let key_end = past_indicator(explicit).max(key.end_offset);
                self.after_key(key_end, value_event.span.file_id)
            };
            YamlNode::new(YamlNodeKind::Null, span)
        } else {
            self.compose_node(value_event)?
        };
        self.expect_mapping_end()?;

        self.state.check_key(&key, pair_span)?;
        Ok(self.single_pair(key, value, pair_span, explicit))
    }

    /// The single-pair mapping at `span` of `key` and `value`. It has no
    /// bracket of its own, so it ends where its entry does. `explicit` is
    /// where its `?` stands, if it has one.
    fn single_pair(
        &mut self,
        key: YamlNode,
        value: YamlNode,
        span: Span,
        explicit: Option<Span>,
    ) -> YamlNode {
        let end = past_indicator(explicit)
            .max(key.end_offset)
            .max(value.end_offset);
        let mut pair = YamlNode::new(YamlNodeKind::Mapping(vec![(key, value)]), span)
            .with_style(NodeStyle::Flow);
        pair.compact = true;
        self.state.set_end(&mut pair, end);
        pair
    }

    /// Read the `MappingEnd` that closes a single-pair mapping.
    fn expect_mapping_end(&mut self) -> Result<(), DecodeError> {
        let end = self.next_event()?;
        debug_assert!(
            matches!(end.kind, EventKind::MappingEnd),
            "a single pair ends with MappingEnd: {:?}",
            end.kind
        );
        Ok(())
    }
}

/// Just past the one-byte indicator (`?` or `-`) at `indicator`. An entry with
/// nothing after it ends there. Without an indicator it is the start of the
/// source, which never is the furthest end.
fn past_indicator(indicator: Option<Span>) -> usize {
    indicator.map_or(0, |span| span.offset + 1)
}

/// Where a collection's source ends. A flow collection ends past its closing
/// bracket, which is its end event. A block collection has no end of its own
/// in the source, so it ends with its entries, at `entries_end`.
fn collection_end(flow: bool, end_event: &Event<'_>, entries_end: usize) -> usize {
    if flow {
        end_event.end_offset
    } else {
        entries_end
    }
}

/// Record the spaces, tabs and line breaks in `node`, a flow collection that
/// opens at its span and ends at `end`, on the entries they stand next to:
/// those inside its brackets, and those around every `,` and `:` between them.
/// The entries of this collection only: a nested one has recorded its own.
/// `line_floor` is the lowest column its lines can start in.
///
/// Only what differs from the layout the emitter writes itself (`[a, b]`,
/// `{a: 1}`) is stored, so a collection in that layout allocates nothing. The
/// blanks can be most of the input, so their copies are ones that can fail.
///
/// Kept out of line: the frame of its caller is on the stack once per level of
/// nesting.
#[inline(never)]
fn record_flow_blanks(
    node: &mut YamlNode,
    end: usize,
    input: &str,
    line_floor: u32,
) -> Result<(), OutOfMemory> {
    let closer = end - 1;
    let mut reader = FlowBlankReader {
        input,
        line_floor: line_floor as usize,
        at: node.span.offset + 1,
        behind_comma: false,
        entry_line: None,
    };
    let behind_opener = reader.gap();

    let is_empty = match &mut node.kind {
        YamlNodeKind::Mapping(pairs) => {
            for (key, value) in pairs.iter_mut() {
                reader.record_behind_comma(key)?;
                reader.record_around_colon(key, value)?;
                reader.record_before_comma(value)?;
            }
            pairs.is_empty()
        }
        YamlNodeKind::Sequence(items) => {
            for item in items.iter_mut() {
                reader.record_behind_comma(item)?;
                // A mapping without a bracket of its own is a pair without
                // braces (`[a: 1]`).
                if let (true, YamlNodeKind::Mapping(pairs)) = (item.compact, &mut item.kind) {
                    for (key, value) in pairs.iter_mut() {
                        reader.record_around_colon(key, value)?;
                    }
                }
                reader.record_before_comma(item)?;
            }
            items.is_empty()
        }
        _ => return Ok(()),
    };

    let before_closer = if is_empty {
        behind_opener
    } else {
        reader.gap()
    };
    let reaches_closer = is_empty || reader.at + before_closer.text.len() == closer;
    debug_assert!(reaches_closer, "only blanks stand between the entries");

    // A comment in an empty collection is written behind its brackets, which
    // then have nothing left to stand on lines of their own for.
    let is_emptied = is_empty && behind_opener.holds_comment;
    let has_blanks = !behind_opener.text.is_empty() || !before_closer.text.is_empty();
    if has_blanks && !is_emptied {
        node.set_blanks_inside_brackets(
            behind_opener.recorded(reader.line_floor)?,
            before_closer.recorded(reader.line_floor)?,
        );
    }
    node.set_trailing_comma(reader.behind_comma);
    if let Some(line) = reader.entry_line {
        node.set_entry_line(line.recorded);
    }
    Ok(())
}

/// What stands between two parts of a flow collection, or around an anchor or
/// a tag, in the source: spaces, tabs, line breaks and comments.
#[derive(Clone, Copy)]
struct FlowText<'a> {
    text: &'a str,
    holds_comment: bool,
}

impl FlowText<'_> {
    fn breaks_line(self) -> bool {
        self.text.contains(['\n', '\r'])
    }

    /// This text the way a node holds it, where lines can start at
    /// `line_floor`: with a `\n` for every line break, the
    /// indentation behind the last one counted from there, and no comments.
    ///
    /// A line indented less has tabs for the rest, which are no indentation.
    /// They stay, and the emitter puts the spaces that are missing in front.
    fn recorded(self, line_floor: usize) -> Result<Box<str>, OutOfMemory> {
        let Some(last_break) = self.text.rfind(['\n', '\r']) else {
            return Ok(fallible::copy_text(self.text)?.into_boxed_str());
        };
        let (lines, last_line) = self.text.split_at(last_break + 1);
        let spaces = last_line.len() - last_line.trim_start_matches(' ').len();
        let last_line = &last_line[spaces.min(line_floor)..];
        let lines = if self.holds_comment { "\n" } else { lines };

        let mut recorded = String::new();
        let mut rest = lines;
        while let Some(end) = rest.find(['\n', '\r']) {
            fallible::push_text(&mut recorded, &rest[..end])?;
            fallible::push_char(&mut recorded, '\n')?;
            let behind = &rest[end..];
            rest = behind.strip_prefix("\r\n").unwrap_or(&behind[1..]);
        }
        fallible::push_text(&mut recorded, last_line)?;
        Ok(recorded.into_boxed_str())
    }
}

/// The line break a flow collection has behind its commas (see
/// [`YamlNode::entry_line`]).
struct EntryLine<'a> {
    /// The text it was first read as.
    text: &'a str,
    recorded: Box<str>,
}

/// Reads what is between the entries of a flow collection, front to back.
struct FlowBlankReader<'a> {
    input: &'a str,
    /// The lowest column a line of the collection can start in.
    line_floor: usize,
    /// Where the part not read yet starts.
    at: usize,
    /// Whether that is right behind the `,` that ends an entry.
    behind_comma: bool,
    /// The first line break behind such a `,`.
    entry_line: Option<EntryLine<'a>>,
}

impl<'a> FlowBlankReader<'a> {
    /// The blanks, line breaks and comments from here on, up to the next
    /// character of the collection itself.
    fn gap(&self) -> FlowText<'a> {
        let from_here = &self.input[self.at..];
        let mut rest = from_here;
        let mut holds_comment = false;
        loop {
            rest = rest.trim_start_matches([' ', '\t', '\n', '\r']);
            if !rest.starts_with('#') {
                break;
            }
            holds_comment = true;
            rest = rest.find(['\n', '\r']).map_or("", |end| &rest[end..]);
        }

        FlowText {
            text: &from_here[..from_here.len() - rest.len()],
            holds_comment,
        }
    }

    /// Whether `gap`, which starts here, ends in front of `indicator`.
    fn is_followed_by(&self, gap: FlowText<'_>, indicator: u8) -> bool {
        self.input.as_bytes().get(self.at + gap.text.len()) == Some(&indicator)
    }

    /// Record what is behind the `,` this reader is at on `entry`, the key or
    /// item that follows it. The first entry has none in front of it.
    fn record_behind_comma(&mut self, entry: &mut YamlNode) -> Result<(), OutOfMemory> {
        if !self.behind_comma {
            return Ok(());
        }

        let gap = self.gap();
        if !gap.breaks_line() {
            return self.record_behind_indicator(entry, gap);
        }

        // Most entries have the same line break in front of them, which is
        // kept once.
        if let Some(line) = &self.entry_line {
            if line.text != gap.text {
                let recorded = gap.recorded(self.line_floor)?;
                if line.recorded != recorded {
                    entry.set_blanks_behind_indicator(Some(recorded));
                    return Ok(());
                }
            }
        } else {
            self.entry_line = Some(EntryLine {
                text: gap.text,
                recorded: gap.recorded(self.line_floor)?,
            });
        }
        entry.set_on_entry_line();
        Ok(())
    }

    /// Record `gap` as what is behind the indicator in front of `node`, unless
    /// it is the one space the emitter writes.
    fn record_behind_indicator(
        &self,
        node: &mut YamlNode,
        gap: FlowText<'_>,
    ) -> Result<(), OutOfMemory> {
        if gap.text != FLOW_SPACE {
            node.set_blanks_behind_indicator(Some(gap.recorded(self.line_floor)?));
        }
        Ok(())
    }

    /// Record what is on both sides of the `:` between `key` and `value`, and
    /// go to the end of the value. Without a `:` (`{a, b}`) there is nothing.
    fn record_around_colon(
        &mut self,
        key: &mut YamlNode,
        value: &mut YamlNode,
    ) -> Result<(), OutOfMemory> {
        let is_mark_alone = key.explicit_key && is_bare_empty(key);
        if is_mark_alone {
            // It has no place of its own in the source, only its `?`.
            let gap = self.gap();
            if self.is_followed_by(gap, b'?') {
                self.at += gap.text.len() + 1;
            }
        } else {
            self.at = self.at.max(key.end_offset);
        }

        let before = self.gap();
        if !self.is_followed_by(before, b':') {
            // The blanks behind a `?` alone (`[? ]`) are what makes it one, so
            // they are its own.
            if is_mark_alone && !before.breaks_line() {
                self.at += before.text.len();
            }

            // Left out with its `:`, a value has no place of its own: what
            // follows the key is read as what follows the entry.
            if is_bare_empty(value) {
                value.set_colon_left_out(true);
            } else {
                self.at = self.at.max(value.end_offset);
            }
            return Ok(());
        }

        // The emitter writes one space behind an alias itself.
        let is_default = match key.kind {
            YamlNodeKind::Alias(_) => before.text == FLOW_SPACE,
            _ => before.text.is_empty(),
        };
        if !is_default {
            key.set_blanks_before_indicator(before.recorded(self.line_floor)?);
        }

        self.at += before.text.len() + 1;
        let behind = self.gap();
        let is_left_out = is_bare_empty(value);
        // A line break behind a value left out is read as what is in front of
        // the `,` or bracket below it.
        if !(is_left_out && behind.breaks_line()) {
            self.record_behind_indicator(value, behind)?;
            if is_left_out {
                self.at += behind.text.len();
            }
        }
        self.at = self.at.max(value.end_offset);
        Ok(())
    }

    /// Record what is between `node`, the value or item that ends an entry,
    /// and the `,` behind it, and go past that. Without a `,` the reader stays
    /// at the end of `node`.
    fn record_before_comma(&mut self, node: &mut YamlNode) -> Result<(), OutOfMemory> {
        if !node.colon_left_out() {
            self.at = self.at.max(node.end_offset);
        }

        let gap = self.gap();
        self.behind_comma = self.is_followed_by(gap, b',');
        if !self.behind_comma {
            return Ok(());
        }
        self.at += gap.text.len() + 1;

        // What parts an anchor or a tag alone from the `,` (`[!t , a]`) is
        // written with that. A value left out with its `:` stands in for its
        // key here (`{a , b}`).
        let has_own_blank = matches!(node.kind, YamlNodeKind::Null) && !node.colon_left_out();
        if !gap.text.is_empty() && (!has_own_blank || gap.breaks_line()) {
            node.set_blanks_before_indicator(gap.recorded(self.line_floor)?);
        }
        Ok(())
    }
}

/// The node style a collection's `flow` flag stands for.
fn collection_style(flow: bool) -> NodeStyle {
    if flow {
        NodeStyle::Flow
    } else {
        NodeStyle::Block
    }
}

#[cfg(test)]
mod tests {
    use super::{compose, compose_stream_with, ComposeState, HandledTags, KeySigner};
    use crate::encode::NullStyle;
    use crate::parser::ParseOptions;
    use crate::resolver::Schema;
    use crate::roundtrip::ast::{
        BlankRun, Comments, FlowGap, FootComment, HeadComment, MarkerLinePart, NodeStyle, NodeTag,
        YamlNode, YamlNodeKind,
    };
    use crate::roundtrip::emit::emit_stream_with;
    use crate::scanner::ScalarStyle;

    /// Every alias node in `node`, depth first.
    fn aliases<'a>(node: &'a YamlNode, found: &mut Vec<&'a YamlNode>) {
        match &node.kind {
            YamlNodeKind::Alias(_) => found.push(node),
            YamlNodeKind::Mapping(pairs) => {
                for (key, value) in pairs {
                    aliases(key, found);
                    aliases(value, found);
                }
            }
            YamlNodeKind::Sequence(items) => {
                for item in items {
                    aliases(item, found);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn an_alias_key_is_put_into_words_once() {
        // Every repeat of an alias key is a duplicate, and its target can be
        // long, so each warning reuses the text of the first one.
        let input = format!("&k {}: 0\n*k : 1\n*k : 2\n*k : 3\n", "x".repeat(200));
        let nodes = compose(&input).expect("valid YAML");
        let YamlNodeKind::Mapping(pairs) = &nodes[0].kind else {
            panic!("not a mapping");
        };

        let mut signer = KeySigner::new(Schema::Yaml12, false, HandledTags::None);
        signer.start_document(&nodes[0]);
        for (key, _) in pairs {
            signer.signature(key).unwrap();
        }
        let before = crate::key_text::alias_targets_written();
        let texts: Vec<String> = pairs[1..]
            .iter()
            .map(|(key, _)| signer.key_text(key))
            .collect();

        assert_eq!(crate::key_text::alias_targets_written() - before, 1);
        assert!(texts.iter().all(|text| *text == texts[0]), "{texts:?}");
        assert!(texts[0].ends_with("..."), "{}", texts[0]);
    }

    #[test]
    fn an_alias_inside_a_key_is_put_into_words_once() {
        // The same holds for an alias nested in a collection key: each repeat
        // of `[*k]` is a duplicate, and its target is written for the first.
        let input = format!(
            "&k {}: 0\n? [*k]\n: 1\n? [*k]\n: 2\n? [*k]\n: 3\n",
            "x".repeat(200)
        );
        let nodes = compose(&input).expect("valid YAML");
        let YamlNodeKind::Mapping(pairs) = &nodes[0].kind else {
            panic!("not a mapping");
        };

        let mut signer = KeySigner::new(Schema::Yaml12, false, HandledTags::None);
        signer.start_document(&nodes[0]);
        for (key, _) in pairs {
            signer.signature(key).unwrap();
        }
        let before = crate::key_text::alias_targets_written();
        let texts: Vec<String> = pairs[1..]
            .iter()
            .map(|(key, _)| signer.key_text(key))
            .collect();

        assert_eq!(crate::key_text::alias_targets_written() - before, 1);
        assert!(texts.iter().all(|text| *text == texts[0]), "{texts:?}");
        assert!(texts[0].starts_with("[xxx"), "{}", texts[0]);
        assert!(texts[0].ends_with("..."), "{}", texts[0]);
    }

    #[test]
    fn a_chain_of_aliases_is_written_no_deeper_than_the_text_reaches() {
        // Each link nests the one before it, so the key reads as a long run
        // of `[`. The text is full long before the chain ends, and the walk
        // stops there instead of following every link.
        let links = 1000;
        let mut input = String::from("&a0 x: 0\n");
        for link in 1..links {
            input.push_str(&format!("? &a{link} [*a{}]\n: {link}\n", link - 1));
        }
        let last = format!("? [*a{}]\n: 0\n", links - 1);
        input.push_str(&last);
        input.push_str(&last);
        let nodes = compose(&input).expect("valid YAML");
        let YamlNodeKind::Mapping(pairs) = &nodes[0].kind else {
            panic!("not a mapping");
        };

        let mut signer = KeySigner::new(Schema::Yaml12, false, HandledTags::None);
        signer.start_document(&nodes[0]);
        for (key, _) in pairs {
            signer.signature(key).unwrap();
        }
        let before = crate::key_text::alias_targets_written();
        let text = signer.key_text(&pairs[pairs.len() - 1].0);

        let cap = crate::display::MAX_CHARS;
        assert!(crate::key_text::alias_targets_written() - before <= cap);
        assert_eq!(text, format!("{}...", "[".repeat(cap)));
    }

    /// Where byte `offset` sits, found the slow and obvious way: walk the
    /// input from its first character, counting lines and columns as the
    /// scanner's reader does. [`ComposeState::end_position`] has to match it,
    /// however it gets there.
    fn counted_position(input: &str, offset: usize) -> (u32, u32) {
        let content = input.strip_prefix('\u{feff}').unwrap_or(input);
        let skipped = input.len() - content.len();
        let (mut line, mut column) = (0, 0);

        let mut chars = content.char_indices().peekable();
        while let Some((index, character)) = chars.next() {
            if skipped + index >= offset {
                break;
            }

            match character {
                '\r' if chars.peek().is_some_and(|&(_, next)| next == '\n') => {
                    // `\r\n` is one break. An offset between its two bytes is
                    // still on the line the break ends.
                    if skipped + index + 1 >= offset {
                        column += 1;
                        break;
                    }
                    chars.next();
                    (line, column) = (line + 1, 0);
                }
                '\r' | '\n' => (line, column) = (line + 1, 0),
                _ => column += 1,
            }
        }

        (line, column)
    }

    /// Every node of `node`, parents after their children.
    fn all_nodes<'a>(node: &'a YamlNode, found: &mut Vec<&'a YamlNode>) {
        match &node.kind {
            YamlNodeKind::Mapping(pairs) => {
                for (key, value) in pairs {
                    all_nodes(key, found);
                    all_nodes(value, found);
                }
            }
            YamlNodeKind::Sequence(items) => {
                for item in items {
                    all_nodes(item, found);
                }
            }
            _ => {}
        }
        found.push(node);
    }

    /// Inputs covering the line layouts an end position has to count across.
    const POSITION_INPUTS: &[&str] = &[
        "a: 1\nb: [x, y]\n",
        "\u{feff}a: 1\nb: {k: v, \"q\": 'w'}\n",
        "\u{feff}",
        "\u{feff}[]",
        "a: 1\r\nb: [x, y]\r\nc: {k: v}\r\n",
        "a: 1\rb: [x, y]\rc: {k: v}\r",
        "a: 1\r\n\rb: 2\n\r\nc: 3",
        "é: ü\nß: [x, \"✓\", 日本語, 'ö']\n",
        "[1, 2, 3, [4, 5], {a: b}, [], {}, \"x\", 'y']\n",
        "{a, b, c: , ? d, : e, f: [g, h]}\n",
        "[a: 1, b: , : c, &x , !t , *x]\n",
        "- \n- \n-\n  - \n",
        "? \n: \n? a\n: \n",
        "a:\nb:\nc: \n",
        "a: &a [1, 2]\nb: *a\nc: [*a, *a, *a]\n",
        "key: |\n  literal\n  text\nnext: >-\n  folded\n  text\n",
        "plain: multi\n  line\n  scalar\nquoted: \"multi\n  line\"\n",
        "a: 1\n---\nb: [2]\n...\n--- [3, {c: 4}]\n",
        "a:\t1\nb:\t[x,\ty]\n",
        "{\"a\": [1, 2, {\"b\": \"ü\"}], \"c\": null, \"d\": [true, false]}",
        "[\n  1,\n  [2,\n   3], {a:\n  b}\n]\n",
        "- [é, [ü, [ö]]]\r\n- {ß: [日, 本]}\r\n",
    ];

    #[test]
    fn end_positions_match_counting_from_the_start() {
        // A node's end counts on from the node before it (see
        // `ComposeState::end_position`), which must land exactly where counting
        // from the first character does, on every line layout.
        let long_line = format!(
            "[{}]\n",
            (0..300)
                .map(|index| format!("é{index}, {{k{index}: ü, e{index}}}, !e , : v, [], \"✓\""))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let inputs = POSITION_INPUTS.iter().copied().chain([long_line.as_str()]);

        for input in inputs {
            let roots = compose(input).expect("valid YAML");

            let mut nodes = Vec::new();
            for root in &roots {
                all_nodes(root, &mut nodes);
            }

            for node in nodes {
                assert_eq!(
                    (node.end_line, node.end_column),
                    counted_position(input, node.end_offset),
                    "{input:?} at offset {}",
                    node.end_offset
                );
            }
        }
    }

    /// Check that `node` lies inside `outer`, and that its children lie inside
    /// it one after the other. Returns where it ends.
    fn check_extent(node: &YamlNode, outer: std::ops::Range<usize>, input: &str) -> usize {
        // A value with no `:` after a collection key has no place in the
        // source (see `Composer::compose_mapping`).
        if matches!(node.kind, YamlNodeKind::Null) && node.span == super::Span::default() {
            return outer.start;
        }

        let extent = node.span.offset..node.end_offset;
        assert!(
            extent.start <= extent.end && outer.start <= extent.start && extent.end <= outer.end,
            "{input:?}: {:?} at {extent:?} is not inside {outer:?}",
            node.kind
        );

        let children: Vec<&YamlNode> = match &node.kind {
            YamlNodeKind::Mapping(pairs) => {
                pairs.iter().flat_map(|(key, value)| [key, value]).collect()
            }
            YamlNodeKind::Sequence(items) => items.iter().collect(),
            _ => Vec::new(),
        };
        let mut start = extent.start;
        for child in children {
            start = check_extent(child, start..extent.end, input);
        }
        extent.end
    }

    #[test]
    fn nodes_lie_inside_their_collection_in_order() {
        // Copying the source around an edited node only works when no node
        // claims source of its collection's neighbours, or of its own.
        let inputs = POSITION_INPUTS.iter().copied().chain([
            "?\n\nb: 1\n",
            "a: 1\n?\n# note\n",
            "a: &x\n\n# note\nb: !t\n\nc: 1\n",
            "- &x\n\n- !t &y\n# note\n- 1\n",
            "r:\n  a: &x\n\nb: 1\n",
            "r:\n- a:\n-\n\nb: 1\n",
            "[? a, : b, c: , &x : , ? !t , d]\n",
            "[[a]: b, {c: 1}: , [d]]\n",
            "? [a]\n? {b: 1}\n: c\n",
            "&a k: 1\n? &b\n: 2\n",
            "{a: 1}: b\n[c]: d\n",
            "r:\n  a: |\n    x\n\n  b: >+\n    y\n\nc: 1\n",
            "r:\n  a: |\n  b: 1\n",
        ]);

        for input in inputs {
            for root in compose(input).expect("valid YAML") {
                check_extent(&root, 0..input.len(), input);
            }
        }
    }

    #[test]
    fn end_position_counts_right_in_any_order() {
        // The composer asks in source order, but stepping forward, backward or
        // all over the place, on one line or across lines, must all give the
        // counted position.
        for input in POSITION_INPUTS {
            let boundaries: Vec<usize> = (0..=input.len())
                .filter(|&offset| input.is_char_boundary(offset))
                .collect();
            let reversed: Vec<usize> = boundaries.iter().rev().copied().collect();
            // A fixed stride through the boundaries, wrapping around, scatters
            // the order without a random generator.
            let scattered: Vec<usize> = (0..boundaries.len())
                .map(|step| boundaries[(step * 7 + 3) % boundaries.len()])
                .collect();

            for order in [&boundaries, &reversed, &scattered] {
                let mut state = ComposeState::new(input, None).unwrap();
                for &offset in order {
                    assert_eq!(
                        state.end_position(offset),
                        counted_position(input, offset),
                        "{input:?} at offset {offset}"
                    );
                }
            }
        }
    }

    #[test]
    fn aliases_end_where_the_line_count_puts_them() {
        // An alias counts its end on from the position the scanner gave it, not
        // from the start of its line (see `ComposeState::set_end`). The two must
        // agree on every line layout: after a byte order mark, after `\r\n` and
        // `\r` breaks, past multibyte characters and tabs, in flow and block.
        for input in [
            "a: &a 1\nb: *a\n",
            "\u{feff}a: &a 1\nb: [*a, *a]\n",
            "a: &a 1\r\nb: *a\r\nc: {k: *a}\r\n",
            "a: &a 1\rb: *a\r",
            "é: &a ü\nß: [x, \"✓\", *a]\n",
            "a: &a 1\nb:\t*a\n",
            "- &a [1, 2]\n- - *a\n  - *a\n",
            "a: &a 1\n? *a\n: *a\n",
            "a: &é 1\nb: [*é, *é]\n",
        ] {
            let roots = compose(input).expect("valid YAML");

            let mut found = Vec::new();
            for root in &roots {
                aliases(root, &mut found);
            }
            assert!(!found.is_empty(), "{input:?} holds aliases");

            for alias in found {
                assert_eq!(
                    (alias.end_line, alias.end_column),
                    counted_position(input, alias.end_offset),
                    "{input:?} at offset {}",
                    alias.end_offset
                );
            }
        }
    }

    fn root(src: &str) -> YamlNode {
        compose(src)
            .expect("valid YAML")
            .into_iter()
            .next()
            .expect("one document")
    }

    fn get<'a>(node: &'a YamlNode, key: &str) -> &'a YamlNode {
        let YamlNodeKind::Mapping(pairs) = &node.kind else {
            panic!("expected a mapping");
        };
        &pairs
            .iter()
            .find(|(k, _)| matches!(&k.kind, YamlNodeKind::Scalar(s, _) if s == key))
            .expect("key present")
            .1
    }

    fn style(node: &YamlNode) -> ScalarStyle {
        let YamlNodeKind::Scalar(_, st) = &node.kind else {
            panic!("expected a scalar");
        };
        *st
    }

    #[test]
    fn parses_nested_structure() {
        let r = root("a: 1\nlist:\n  - x\n  - y\n");
        assert!(matches!(r.kind, YamlNodeKind::Mapping(_)));
        assert!(matches!(get(&r, "list").kind, YamlNodeKind::Sequence(_)));
    }

    #[test]
    fn empty_indentless_entry_before_a_sibling_key_keeps_its_null() {
        // The composer shares the fast decoder's empty-entry rule: an empty
        // indentless `-` whose sibling mapping key dedents to a bare `Key` (no
        // `BlockEnd`) is a null entry, not a dropped one. Keeping it in the AST is
        // what lets an unmodified document re-emit byte-for-byte.
        let src = "9:\n-\nq:\n";
        let r = root(src);
        let YamlNodeKind::Sequence(items) = &get(&r, "9").kind else {
            panic!("expected a sequence under key 9");
        };
        assert_eq!(items.len(), 1, "the empty entry survives as one null");
        assert!(matches!(items[0].kind, YamlNodeKind::Null));
        let out = crate::roundtrip::emit::emit_roundtrip_with(&r, crate::encode::NullStyle::Null)
            .unwrap();
        assert_eq!(out, src.as_bytes(), "re-emits byte-for-byte");
    }

    #[test]
    fn empty_indentless_entry_before_an_empty_key_keeps_its_null() {
        // An empty key has no `Key` token, so the entry dedents straight to the
        // `Value` of `: v`. That `Value` ends the sequence like a sibling `Key`
        // does, after the empty entry is kept.
        let src = "k:\n- a\n-\n: v\n";
        let r = root(src);
        let YamlNodeKind::Mapping(pairs) = &r.kind else {
            panic!("expected a mapping");
        };
        assert_eq!(pairs.len(), 2, "the empty key is a pair of its own");
        assert!(matches!(pairs[1].0.kind, YamlNodeKind::Null));

        let YamlNodeKind::Sequence(items) = &get(&r, "k").kind else {
            panic!("expected a sequence under key k");
        };
        assert_eq!(items.len(), 2, "the empty entry survives as a null");
        assert!(matches!(items[1].kind, YamlNodeKind::Null));

        let out = crate::roundtrip::emit::emit_roundtrip_with(&r, crate::encode::NullStyle::Null)
            .unwrap();
        assert_eq!(out, src.as_bytes(), "re-emits byte-for-byte");
    }

    #[test]
    fn leading_bom_is_skipped_and_recorded() {
        // The BOM is not content: the first key must be `name`, not `\u{feff}name`.
        let r = root("\u{feff}name: value\n");
        assert!(r.leading_bom());
        assert!(matches!(&get(&r, "name").kind, YamlNodeKind::Scalar(s, _) if s == "value"));

        // And it round-trips byte-for-byte (the emitter restores the mark).
        let src = "\u{feff}name: value\n";
        let out =
            crate::roundtrip::emit::emit_roundtrip_with(&root(src), crate::encode::NullStyle::Null)
                .unwrap();
        assert_eq!(out, src.as_bytes());

        // No BOM means no flag and no emitted mark.
        let plain = root("name: value\n");
        assert!(!plain.leading_bom());
    }

    #[test]
    fn preserves_scalar_styles() {
        let r = root("a: plain\nb: 'single'\nc: \"double\"\n");
        assert_eq!(style(get(&r, "a")), ScalarStyle::Plain);
        assert_eq!(style(get(&r, "b")), ScalarStyle::SingleQuoted);
        assert_eq!(style(get(&r, "c")), ScalarStyle::DoubleQuoted);
    }

    #[test]
    fn preserves_block_scalar_styles() {
        let r = root("lit: |\n  hello\nfold: >\n  world\n");
        assert_eq!(style(get(&r, "lit")), ScalarStyle::Literal);
        assert_eq!(style(get(&r, "fold")), ScalarStyle::Folded);
    }

    #[test]
    fn captures_inline_and_head_comments() {
        let r = root("# leading\nkey: value # trailing\n");
        let YamlNodeKind::Mapping(pairs) = &r.kind else {
            panic!("mapping");
        };
        let (k, v) = &pairs[0];
        // A leading comment before the first key is preserved in head position
        // (on the document root or the key itself, depending on attachment).
        let head_seen = r.comments().head.iter().chain(k.comments().head);
        assert!(head_seen.into_iter().any(|c| c.text.contains("leading")));
        assert_eq!(v.comments().inline, Some("trailing"));
    }

    #[test]
    fn key_line_comment_belongs_to_a_block_value() {
        // `key: # note` trails the entry, so it is the value's inline comment
        // even though the value itself starts on the next line. Filing it as a
        // head comment would hide it from `.comment` and, for a collection,
        // hand it to the first child.
        let r = root("key: # note\n  a: 1\n");
        let v = get(&r, "key");
        assert_eq!(v.comments().inline, Some("note"));
        assert!(v.inline_before_value);
        assert!(v.comments().head.is_empty());
    }

    #[test]
    fn dash_line_comment_belongs_to_the_item() {
        let r = root("- # note\n  a: 1\n");
        let YamlNodeKind::Sequence(items) = &r.kind else {
            panic!("expected a sequence");
        };
        assert_eq!(items[0].comments().inline, Some("note"));
        assert!(items[0].inline_before_value);
    }

    #[test]
    fn standalone_comment_above_a_value_stays_a_head_comment() {
        // Only the introducer's own line counts: a comment on a line of its own
        // still belongs above the value it precedes.
        let r = root("key:\n  # note\n  a: 1\n");
        let v = get(&r, "key");
        assert!(v.comments().inline.is_none());
        assert_eq!(v.comments().head[0].text.as_ref(), "note");
    }

    #[test]
    fn comment_past_a_closing_bracket_belongs_to_the_collection() {
        for source in [
            "k: [1, 2]  # note\n",
            "k: {a: 1}  # note\n",
            "k: {a: }  # note\n",
            "k: [[1], a: 2]  # note\n",
            "k: []  # note\n",
            "k: &x !t [1, 2]  # note\n",
            "k: [1,\n  2]  # note\n",
            "k: {\n  a: 1\n  }  # note\n",
        ] {
            let r = root(source);
            let v = get(&r, "k");
            assert_eq!(v.comments().inline, Some("note"), "{source}");
            assert_eq!(v.comments().inline_spaces, 2, "{source}");
            let entries_commented = match &v.kind {
                YamlNodeKind::Sequence(items) => {
                    items.iter().any(|item| item.comments().inline.is_some())
                }
                YamlNodeKind::Mapping(pairs) => pairs
                    .iter()
                    .any(|(_, value)| value.comments().inline.is_some()),
                _ => panic!("expected a collection: {source}"),
            };
            assert!(!entries_commented, "{source}");
        }
    }

    #[test]
    fn comment_inside_a_flow_collection_stays_with_its_entry() {
        // The pair has no brackets of its own, so the comment is its value's,
        // even where the pair opens or ends with the bracket of its key or
        // value.
        for source in [
            "k: [a: 1 # note\n  ]\n",
            "k: [{a: 1}: 1 # note\n  ]\n",
            "k: [a: [1] # note\n  ]\n",
        ] {
            let r = root(source);
            let YamlNodeKind::Sequence(items) = &get(&r, "k").kind else {
                panic!("expected a sequence: {source}");
            };
            let YamlNodeKind::Mapping(pairs) = &items[0].kind else {
                panic!("expected a pair: {source}");
            };
            assert_eq!(pairs[0].1.comments().inline, Some("note"), "{source}");
        }
    }

    #[test]
    fn comment_behind_the_last_entry_on_a_line_is_that_entry_s() {
        // Only blanks and one `,` stand between the entry and its comment.
        for (source, owner) in [
            ("k: [1, 2 # note\n  ]\n", 1),
            ("k: [1, 2,   # note\n  3]\n", 1),
            ("k: [1, [2, 3] # note\n  ]\n", 1),
            ("k: ['a, b', \"c\" # note\n  ]\n", 1),
            ("k: ['a\n  b', # note\n  1]\n", 0),
        ] {
            let r = root(source);
            let YamlNodeKind::Sequence(items) = &get(&r, "k").kind else {
                panic!("expected a sequence: {source}");
            };
            for (index, item) in items.iter().enumerate() {
                let expected = (index == owner).then_some("note");
                assert_eq!(item.comments().inline, expected, "{source}");
            }
        }
    }

    #[test]
    fn inline_padding_is_what_stands_in_front_of_the_comment() {
        // Not the distance from the value's text, which leaves out quotes,
        // escapes and the `,`.
        for source in [
            "k: 1   # note\n",
            "k: 'q'   # note\n",
            "k: \"a\\nb\"   # note\n",
        ] {
            assert_eq!(
                get(&root(source), "k").comments().inline_spaces,
                3,
                "{source}"
            );
        }
    }

    #[test]
    fn a_block_scalar_holds_the_comment_behind_its_header() {
        // The scanner reads past it, so it comes from the scalar's source.
        for (source, comment, spaces) in [
            ("k: | # note\n  x\n", "note", 1),
            ("k: >-   # note\n  x\n", "note", 3),
            ("k: |2+\t#note  \n    x\n", "note", 1),
            ("k: | #\n  x\n", "", 1),
            ("k: | # note\r\n  x\r\n", "note", 1),
        ] {
            let r = root(source);
            let comments = get(&r, "k").comments();
            assert_eq!(comments.inline, Some(comment), "{source}");
            assert_eq!(comments.inline_spaces, spaces, "{source}");
        }
    }

    #[test]
    fn every_comment_says_whether_it_stands_right_behind_its_sign() {
        // Wherever a node holds a comment. The text is without the space.
        for (sign, unspaced) in [("#", true), ("# ", false)] {
            let source = format!(
                "{sign}head\na: {sign}intro\n  {sign}line\n  | {sign}header\n  x\nb: [1, {sign}in\n  \
                 {sign}closing\n  ] {sign}behind\n{sign}foot\n"
            );
            let r = root(&source);
            let (a, b) = (get(&r, "a").comments(), get(&r, "b").comments());
            let YamlNodeKind::Sequence(items) = &get(&r, "b").kind else {
                panic!("expected a sequence");
            };

            let above = r.comments().head.iter().chain(a.head);
            let below = b.foot.iter().chain(r.comments().foot);
            let behind = [a, items[0].comments(), b];
            let found: Vec<_> = above
                .map(HeadComment::written)
                .chain(below.map(FootComment::written))
                .chain(behind.map(|comments| comments.inline_written().unwrap()))
                .map(|comment| (comment.text, comment.unspaced))
                .collect();

            let expected = [
                "head", "line", "header", "closing", "foot", "intro", "in", "behind",
            ]
            .map(|text| (text, unspaced));
            assert_eq!(found, expected, "{source}");
        }
    }

    #[test]
    fn a_comment_line_says_how_far_from_its_entry_it_stands() {
        // The offsets of the lines above and below every node, in the order
        // the tree has them: those above a node, its entries, those below it.
        fn collect(node: &YamlNode, offsets: &mut Vec<i16>) {
            offsets.extend(node.comments().head.iter().map(|line| line.column_offset));
            match &node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    for (key, value) in pairs {
                        collect(key, offsets);
                        collect(value, offsets);
                    }
                }
                YamlNodeKind::Sequence(items) => {
                    for item in items {
                        collect(item, offsets);
                    }
                }
                _ => {}
            }
            offsets.extend(node.comments().foot.iter().map(|line| line.column_offset));
        }

        for (source, expected) in [
            // From the entry below, whatever stands in front of its key.
            (
                "k:\n  a: 1\n# c\n    # d\n  # e\n  &x b: 2\n",
                vec![-2, 2, 0],
            ),
            ("k:\n  a: 1\n    # c\n  ? b\n   # d\n  : 2\n", vec![2, 1]),
            // From the first entry, a value, or a directive below a key.
            ("k:\n    # c\n  a: 1\n", vec![2]),
            ("k:\n# c\n  &x v\n", vec![-2]),
            ("k:\n   # c\n  !include f\n", vec![1]),
            // Above a dash from the dash, below it from what follows.
            ("- 1\n  # c\n-\n   # d\n  a: 1\n", vec![2, 1]),
            ("- 1\n  # c\n- # n\n   # d\n  a: 1\n", vec![2, 1]),
            // From the entries of the block it ends, and from column 0 below a
            // document that has none.
            ("k:\n  a: 1\n    # c\nz: 1\n", vec![2]),
            ("  v\n # c\n", vec![1]),
            // As far in as the entry in a file with another indentation.
            ("k:\n    a: 1\n      # c\n    b: 2\n", vec![2]),
            // Line breaks and a byte order mark do not count.
            ("\u{feff} # c\r\na: 1\r\n", vec![1]),
            // A tab is no indentation, and a comment behind something else on
            // its line has no column of its own.
            ("k:\n  a: 1\n\t# c\n  b: 2\n", vec![0]),
            ("k: # n\n  v # c\n", vec![0]),
            ("k: # n\n  | # c\n  t\n", vec![0]),
        ] {
            let mut offsets = Vec::new();
            collect(&root(source), &mut offsets);
            assert_eq!(offsets, expected, "{source:?}");
        }
    }

    #[test]
    fn a_column_too_far_off_is_not_kept() {
        let far = " ".repeat(40_000);
        let r = root(&format!("a: 1\n{far}# c\nb: 2\n"));
        let YamlNodeKind::Mapping(pairs) = &r.kind else {
            panic!("expected a mapping");
        };

        assert_eq!(pairs[1].0.comments().head[0].column_offset, 0);
    }

    #[test]
    fn a_comment_line_in_a_block_scalar_is_no_header_comment() {
        for source in ["k: |\n  # text\n", "k: |\n  x\n# below\n", "k: |-\n"] {
            assert_eq!(get(&root(source), "k").comments().inline, None, "{source}");
        }
    }

    #[test]
    fn a_block_scalar_keeps_the_comment_of_its_introducer() {
        // A node holds one comment behind it. The one behind the header is
        // kept with those below the introducer, marked as written there.
        let r = root("k: # intro\n  # line\n  |   # header\n  x\n");
        let comments = get(&r, "k").comments();
        assert_eq!(comments.inline, Some("intro"));
        assert!(comments.inline_before_value);

        assert_eq!(
            comments
                .head_below_introducer()
                .map(|comment| &*comment.text)
                .collect::<Vec<_>>(),
            ["line"]
        );
        assert_eq!(
            comments
                .head_behind_header()
                .map(|comment| (&*comment.text, comment.header_spaces))
                .collect::<Vec<_>>(),
            [("header", 3)]
        );
    }

    #[test]
    fn properties_below_a_commented_introducer_are_told_from_those_on_it() {
        for (source, below) in [
            ("k: # n\n  !t 1\n", true),
            ("k : # n\n  !t 1\n", true),
            ("k:\t# n\n  &x 1\n", true),
            ("k: !t # n\n  1\n", false),
            ("k: &x # n\n  1\n", false),
            // Nothing to place yet: one set later goes in front of the value.
            ("k: # n\n  1\n", true),
        ] {
            let r = root(source);
            let value = get(&r, "k");
            assert!(value.inline_before_value, "{source}");
            assert_eq!(value.properties_below_introducer(), below, "{source}");
        }

        let items = compose("- # n\n  !t 1\n- !t # n\n  1\n").unwrap();
        let YamlNodeKind::Sequence(items) = &items[0].kind else {
            panic!("a sequence");
        };
        assert!(items[0].properties_below_introducer());
        assert!(!items[1].properties_below_introducer());
    }

    #[test]
    fn a_comment_indented_into_a_block_is_its_foot_comment() {
        // Up to the first one that is not: a comment at the next entry's
        // column is written above that entry.
        let r = root("a:\n  b: 1\n  # one\n  # two\n# three\n  # four\nc: 2\n");
        let foot: Vec<&str> = get(&r, "a")
            .comments()
            .foot
            .iter()
            .map(|comment| &*comment.text)
            .collect();
        assert_eq!(foot, ["one", "two"]);

        // Blank lines above it do not change that, and are counted once.
        let r = root("a:\n  b: 1\n\n  # one\n\n\n  # two\n\nc: 2\n");
        let foot: Vec<(&str, u32)> = get(&r, "a")
            .comments()
            .foot
            .iter()
            .map(|comment| (&*comment.text, comment.blank_before))
            .collect();
        assert_eq!(foot, [("one", 1), ("two", 2)]);
        let YamlNodeKind::Mapping(pairs) = &r.kind else {
            panic!("expected a mapping");
        };
        assert_eq!(pairs[1].0.blank_before, 1);
        assert!(pairs[1].0.comments().head.is_empty());
    }

    #[test]
    fn comment_above_a_closing_bracket_is_the_collection_s() {
        for source in [
            "k: [1,\n  # note\n  ] # c\nz: 1\n",
            "k: {x: 1\n  # note\n  } # c\nz: 1\n",
            "k: [\n  # note\n  ] # c\nz: 1\n",
        ] {
            let r = root(source);
            let comments = get(&r, "k").comments();
            assert_eq!(
                comments.foot,
                [FootComment::in_brackets("note")],
                "{source}"
            );
            assert_eq!(comments.inline, Some("c"), "{source}");
        }

        // Of a root, the comment after its bracket ends the document.
        let nodes = compose("[1,\n  # in\n]\n# after\n").unwrap();
        assert_eq!(
            nodes[0].comments().foot,
            [FootComment::in_brackets("in"), FootComment::below("after")]
        );
    }

    #[test]
    fn captures_anchor_and_alias() {
        let r = root("base: &a 1\nuse: *a\n");
        assert_eq!(get(&r, "base").anchor(), Some("a"));
        assert!(matches!(&get(&r, "use").kind, YamlNodeKind::Alias(name) if name == "a"));
    }

    #[test]
    fn captures_tags() {
        let r = root("v: !mytag 5\n");
        assert_eq!(get(&r, "v").tag().map(NodeTag::written), Some("!mytag"));
    }

    #[test]
    fn records_explicit_document_start() {
        assert!(root("---\na: 1\n").explicit_start);
        assert!(!root("a: 1\n").explicit_start);
    }

    /// The blanks recorded on `node`: inside its brackets, then in front of the
    /// indicator behind it and behind the one in front of it.
    fn flow_blanks(node: &YamlNode) -> (&str, &str, &str, Option<&str>) {
        let holds_entries = match &node.kind {
            YamlNodeKind::Mapping(pairs) => !pairs.is_empty(),
            YamlNodeKind::Sequence(items) => !items.is_empty(),
            _ => false,
        };
        let (behind_opener, before_closer) = node.blanks_inside_brackets(holds_entries);
        (
            behind_opener,
            before_closer,
            node.blanks_before_indicator(),
            node.blanks_behind_indicator(),
        )
    }

    /// The items of the list `node`.
    fn items(node: &YamlNode) -> &[YamlNode] {
        let YamlNodeKind::Sequence(items) = &node.kind else {
            panic!("a list: {node:?}");
        };
        items
    }

    /// The pairs of the mapping `node`.
    fn pairs(node: &YamlNode) -> &[(YamlNode, YamlNode)] {
        let YamlNodeKind::Mapping(pairs) = &node.kind else {
            panic!("a mapping: {node:?}");
        };
        pairs
    }

    /// What `list` has behind the comma in front of its item at `index`.
    fn behind_comma(list: &YamlNode, index: usize) -> &str {
        let items = items(list);
        FlowGap::between(list, &items[index - 1], &items[index]).behind_comma
    }

    #[test]
    fn records_the_blanks_in_a_flow_collection() {
        let r = root("a: [ 1 ,2,\t{b :3} ]\nc: {d : 4,e:  5 }\n");

        let list = get(&r, "a");
        assert_eq!(flow_blanks(list), (" ", " ", "", None));
        let YamlNodeKind::Sequence(items) = &list.kind else {
            panic!("a list: {list:?}");
        };
        assert_eq!(flow_blanks(&items[0]), ("", "", " ", None));
        assert_eq!(flow_blanks(&items[1]), ("", "", "", Some("")));
        assert_eq!(flow_blanks(&items[2]), ("", "", "", Some("\t")));

        let mapping = get(&r, "c");
        assert_eq!(flow_blanks(mapping), ("", " ", "", None));
        let YamlNodeKind::Mapping(pairs) = &mapping.kind else {
            panic!("a mapping: {mapping:?}");
        };
        let [(d, four), (e, five)] = pairs.as_slice() else {
            panic!("two pairs: {pairs:?}");
        };
        assert_eq!(flow_blanks(d), ("", "", " ", None));
        assert_eq!(flow_blanks(four), ("", "", "", None));
        assert_eq!(flow_blanks(e), ("", "", "", Some("")));
        assert_eq!(flow_blanks(five), ("", "", "", Some("  ")));
    }

    #[test]
    fn records_the_line_breaks_in_a_flow_collection() {
        let r = root("a: [\n    1,\n    2 ,\n\n  3, 4\n  ]\nb: [1, 2,\n ]\n");

        // Indentation counts from column 1, one past the key.
        let list = get(&r, "a");
        assert_eq!(flow_blanks(list), ("\n   ", "\n ", "", None));
        assert_eq!(list.entry_line(), Some("\n   "));
        assert!(!list.has_trailing_comma());
        assert_eq!(behind_comma(list, 1), "\n   ");
        assert_eq!(items(list)[1].blanks_before_indicator(), " ");
        assert_eq!(behind_comma(list, 2), "\n\n ");
        assert_eq!(behind_comma(list, 3), " ");

        // Only one with another line break holds that itself.
        assert_eq!(flow_blanks(&items(list)[1]).3, None);
        assert_eq!(flow_blanks(&items(list)[2]).3, Some("\n\n "));

        let list = get(&r, "b");
        assert_eq!(flow_blanks(list), ("", "\n", "", None));
        assert_eq!(list.entry_line(), None);
        assert!(list.has_trailing_comma());
    }

    #[test]
    fn counts_the_indentation_of_a_flow_line_from_its_block() {
        let shapes = [
            "[\n  1]\n",
            "a: [\n   1]\n",
            "- [\n   1]\n",
            "- a: [\n     1]\n",
            "a:\n  - [\n     1]\n",
            "a:\n  b:\n    [\n     1]\n",
            "&x a: [\n   1]\n",
            "a: {b: 1}\nc: [\n   1]\n",
        ];
        for source in shapes {
            let r = root(source);
            let mut node = &r;
            while node.style == NodeStyle::Block {
                node = match &node.kind {
                    YamlNodeKind::Mapping(pairs) => &pairs.last().unwrap().1,
                    _ => &items(node)[0],
                };
            }
            assert_eq!(flow_blanks(node).0, "\n  ", "{source:?}");
        }
    }

    #[test]
    fn records_every_line_break_as_a_line_feed() {
        for line_break in ["\n", "\r\n", "\r"] {
            let source = "a: [1, \n \t\n  2]\n".replace('\n', line_break);
            let r = root(&source);
            assert_eq!(behind_comma(get(&r, "a"), 1), " \n \t\n ");
        }
    }

    #[test]
    fn records_the_line_breaks_around_a_colon() {
        let r = root("a: {b\n  : 1, c:\n   2, d:\n }\n");

        let [(b, one), (_, two), (_, left_out)] = pairs(get(&r, "a")) else {
            panic!("three pairs: {r:?}");
        };
        assert_eq!(b.blanks_before_indicator(), "\n ");
        assert_eq!(one.blanks_behind_indicator(), None);
        assert_eq!(two.blanks_behind_indicator(), Some("\n  "));

        // Behind a value left out it is in front of the bracket.
        assert_eq!(left_out.blanks_behind_indicator(), None);
        assert_eq!(flow_blanks(get(&r, "a")).1, "\n");
    }

    #[test]
    fn records_only_the_line_break_of_a_place_with_a_comment() {
        let r = root("a: [ # n\n  1,\n\n  2 # m\n  ,3\n  ]\n");

        let list = get(&r, "a");
        assert_eq!(flow_blanks(list), ("\n ", "\n ", "", None));
        assert_eq!(behind_comma(list, 1), "\n\n ");
        assert_eq!(items(list)[1].blanks_before_indicator(), "\n ");
        assert_eq!(behind_comma(list, 2), "");
    }

    #[test]
    fn an_empty_flow_collection_with_a_comment_records_nothing() {
        // The comment goes behind the brackets, which close on one line then.
        let r = root("a: [ # n\n  ]\nb: [\n  ]\n");
        assert_eq!(flow_blanks(get(&r, "a")).0, "");
        assert_eq!(flow_blanks(get(&r, "b")).0, "\n ");
    }

    /// The blank lines above the `---` of the first document of `source`, the
    /// ones each document opens with, and the ones each ends with.
    fn blank_lines_at_the_edges(source: &str) -> (u32, Vec<u32>, Vec<u32>) {
        let roots = compose(source).expect("valid YAML");
        let spacings: Vec<_> = roots
            .iter()
            .map(|root| root.document_spacing().cloned().unwrap_or_default())
            .collect();
        assert!(spacings[1..]
            .iter()
            .all(|spacing| spacing.above_marker.count == 0));

        (
            spacings[0].above_marker.count,
            spacings
                .iter()
                .map(|spacing| spacing.opening.count)
                .collect(),
            spacings
                .iter()
                .map(|spacing| spacing.closing.count)
                .collect(),
        )
    }

    #[test]
    fn records_the_blank_lines_at_the_edges_of_a_document() {
        for (source, expected) in [
            ("a: 1\n", (0, vec![0], vec![0])),
            ("\n\na: 1\n", (0, vec![2], vec![0])),
            ("\n---\n\n\na: 1\n", (1, vec![2], vec![0])),
            ("\n%YAML 1.2\n---\na: 1\n", (1, vec![0], vec![0])),
            ("---\n\n# c\n\na: 1\n", (0, vec![1], vec![0])),
            // Above an anchor on its own line, not below it.
            ("---\n\n&x\n\n\na: 1\n", (0, vec![1], vec![0])),
            ("a: 1\n\n---\n\n\nb: 2\n\n", (0, vec![0, 2], vec![1, 0])),
            // Around the comments above a `---`, which go back there.
            ("\n# c\n\n---\n\n\na: 1\n", (1, vec![2], vec![0])),
            ("a: 1\n\n# c\n\n\n---\nb: 2\n", (0, vec![0, 0], vec![1, 0])),
            ("a: 1\n# c\n\n---\nb: 2\n", (0, vec![0, 0], vec![0, 0])),
            // The empty document between the two has its own as its text.
            ("a: 1\n\n---\n\n\n---\nb: 2\n", (0, vec![0, 0], vec![1, 0])),
            ("a: 1\n\n---\n\n", (0, vec![0], vec![1])),
            // Below a comment, which the last root holds as its foot.
            ("a: 1\n# c\n\n---\n", (0, vec![0], vec![1])),
            // The block scalar has the one below its text.
            ("a: |\n  x\n\n---\nb: 2\n", (0, vec![0, 0], vec![0, 0])),
            // Only the ones right above the `---` end the document.
            ("? a\n\n:\n\n---\nb: 2\n", (0, vec![0, 0], vec![1, 0])),
        ] {
            for line_break in ["\n", "\r\n", "\r"] {
                let source = source.replace('\n', line_break);
                assert_eq!(blank_lines_at_the_edges(&source), expected, "{source:?}");
            }
        }
    }

    /// The blank lines below a directive have no place to go back to.
    #[test]
    fn records_no_blank_lines_below_a_directive() {
        let roots = compose("%YAML 1.2\n\n---\na: 1\n").expect("valid YAML");
        assert!(roots.iter().all(|root| root.document_spacing().is_none()));
    }

    /// What the line of a `---` goes on with, and the blank lines below it: a
    /// comment has those itself, and none are between the `---` and content.
    #[test]
    fn records_what_is_behind_the_start_marker() {
        for (source, expected, opening) in [
            ("--- \na: 1\n", None, 0),
            ("---  text\n", Some(("  ", MarkerLinePart::Content, "")), 0),
            (
                "---\t!t |\n\n t\n",
                Some(("\t", MarkerLinePart::Content, "")),
                0,
            ),
            ("--- !t # c\n", Some((" ", MarkerLinePart::Content, "")), 0),
            (
                "--- &x\n\na: 1\n",
                Some((" ", MarkerLinePart::Properties, "")),
                1,
            ),
            (
                "--- !t\t# c\n\nb\n",
                Some((" ", MarkerLinePart::Properties, "\t")),
                0,
            ),
            (
                "--- # c\n\na: 1\n",
                Some((" ", MarkerLinePart::Comment, "")),
                0,
            ),
        ] {
            let roots = compose(source).expect("valid YAML");
            let spacing = roots[0].document_spacing().cloned().unwrap_or_default();
            let behind = spacing.behind_marker.as_ref();
            let recorded =
                behind.map(|line| (&*line.blanks, line.part, &*line.blanks_before_comment));

            assert_eq!(recorded, expected, "{source:?}");
            assert_eq!(spacing.opening.count, opening, "{source:?}");
        }
    }

    #[test]
    fn records_the_end_marker_with_what_is_around_it() {
        let source = "a: 1\n# c\n\n... # d \n\n\n# e\nb: 2\n...\n  # f\n";
        for line_break in ["\n", "\r\n", "\r"] {
            let roots = compose(&source.replace('\n', line_break)).expect("valid YAML");
            let spacing: Vec<_> = roots
                .iter()
                .map(|root| root.document_spacing().expect("a closed document"))
                .collect();
            let ends: Vec<_> = spacing
                .iter()
                .map(|spacing| spacing.end.as_ref().expect("an end marker"))
                .collect();

            assert_eq!(ends[0].blank_above.count, 1, "{line_break:?}");
            assert_eq!(&*ends[0].behind, " # d ", "{line_break:?}");
            assert_eq!(spacing[0].closing.count, 2, "{line_break:?}");
            assert_eq!(ends[1].blank_above.count, 0);
            assert_eq!(&*ends[1].behind, "");

            // The comment above the marker stays with the document it ends, and
            // the one on its line with the marker.
            assert_eq!(roots[0].comments().foot, [FootComment::below("c")]);
            let head = &roots[1].comments().head;
            assert_eq!(head.len(), 1, "{line_break:?}");
            assert_eq!(&*head[0].text, "e");

            let foot = &roots[1].comments().foot[0];
            assert!(foot.is_below_end());
            assert_eq!(foot.column_offset, 2);
        }
    }

    #[test]
    fn records_which_comments_stand_above_the_marker() {
        let source = "  # a\n# b\n---\n  # c\n  k: 1\n# d\n--- # e\n# f\n- 1\n...\n# g\nx\n";
        for line_break in ["\n", "\r\n", "\r"] {
            let roots = compose(&source.replace('\n', line_break)).expect("valid YAML");
            let heads: Vec<Vec<_>> = roots
                .iter()
                .map(|root| {
                    let head = root.comments().head.iter();
                    head.map(|line| (&*line.text, line.above_marker, line.column_offset))
                        .collect()
                })
                .collect();

            // Above the marker a column is counted from the start of the line,
            // below it from the entries of the root.
            assert_eq!(
                heads[0],
                [("a", true, 2), ("b", true, 0), ("c", false, 0)],
                "{line_break:?}"
            );
            assert_eq!(heads[1][0], ("d", true, 0));
            assert!(heads[1][1..].iter().all(|line| !line.1));
            // Without a `---` there is nothing to stand above.
            assert_eq!(heads[2], [("g", false, 0)]);
        }
    }

    #[test]
    fn records_the_blanks_on_blank_lines() {
        for line_break in ["\n", "\r\n", "\r"] {
            let source = "a:\n\n \n  b: 1\n\t\n\n  \n\n  # f\nc: 2\n  \n# g\n \t\n\nd: 3\n\ne: 4\n";
            let r = root(&source.replace('\n', line_break));
            let YamlNodeKind::Mapping(pairs) = &r.kind else {
                panic!("expected a mapping");
            };
            let run = |count, whitespace: &str| BlankRun {
                count,
                whitespace: whitespace.into(),
            };

            // Below a key, and above a comment that ends a block. Empty lines
            // behind the last one that holds something are not written out.
            let nested = get(&r, "a");
            assert_eq!(nested.blank_run_below_introducer(), run(2, "\n "));
            assert_eq!(
                nested.comments().foot[0].blank_run_before(),
                run(4, "\t\n\n  ")
            );

            // Above an entry, and below a comment above one.
            let commented = pairs[2].0.comments();
            assert_eq!(commented.blank_run_before(), run(1, "  "));
            assert_eq!(commented.head[0].blank_run_after(), run(2, " \t"));

            // Lines without any leave nothing behind.
            assert_eq!(pairs[3].0.comments().blank_run_before(), run(1, ""));
        }
    }

    #[test]
    fn distinguishes_flow_from_block() {
        let r = root("flow: [1, 2]\nblock:\n  - 1\n");
        assert_eq!(get(&r, "flow").style, NodeStyle::Flow);
        assert_eq!(get(&r, "block").style, NodeStyle::Block);
    }

    #[test]
    fn tracks_source_spans() {
        // "port: 8080" is the second line (0-based line 1); the value 8080
        // starts at column 6 (0-based).
        let r = root("a: 1\nport: 8080\n");
        let port = get(&r, "port");
        assert_eq!(port.span.line, 1);
        assert_eq!(port.span.column, 6);
    }

    #[test]
    fn handles_multiple_documents() {
        assert_eq!(compose("---\na: 1\n---\nb: 2\n").unwrap().len(), 2);
    }

    /// The verbatim text of each empty document a root carries, before and
    /// after it.
    fn empty_texts(node: &YamlNode) -> (Vec<&str>, Vec<&str>) {
        fn texts(documents: &[super::EmptyDocument]) -> Vec<&str> {
            documents
                .iter()
                .map(|document| document.text.as_str())
                .collect()
        }

        node.empty_documents()
            .map_or_else(Default::default, |empty| {
                (texts(&empty.before), texts(&empty.after))
            })
    }

    #[test]
    fn empty_documents_ride_on_the_next_root() {
        let nodes = compose("a: 1\n---\n# one\n---\n# two\n---\nb: 2\n").unwrap();
        assert_eq!(nodes.len(), 2);
        assert!(nodes[0].empty_documents().is_none());
        assert_eq!(
            empty_texts(&nodes[1]),
            (vec!["---\n# one\n", "---\n# two\n"], vec![])
        );
    }

    #[test]
    fn empty_documents_ending_the_stream_ride_on_the_last_root() {
        let nodes = compose("a: 1\n--- # note\n...\n").unwrap();
        assert_eq!(empty_texts(&nodes[0]), (vec![], vec!["--- # note\n...\n"]));
        let after = &nodes[0].empty_documents().unwrap().after[0];
        assert!(after.explicit_end);
        assert!(!after.has_directives);
    }

    #[test]
    fn first_empty_document_owns_what_precedes_its_marker() {
        // A byte order mark is left out: the emitter restores it on its own.
        let nodes = compose("\u{FEFF}# head\n%YAML 1.2\n---\n---\na: 1\n").unwrap();
        assert_eq!(
            empty_texts(&nodes[0]),
            (vec!["# head\n%YAML 1.2\n---\n"], vec![])
        );
        assert!(nodes[0].empty_documents().unwrap().before[0].has_directives);
        assert!(nodes[0].leading_bom());
        assert!(nodes[0].directives().is_empty());
    }

    #[test]
    fn comments_of_an_empty_document_stay_out_of_its_neighbours() {
        let nodes = compose("---\n# above\n---\na: 1\n--- # below\n").unwrap();
        assert_eq!(nodes.len(), 1);
        let a = get(&nodes[0], "a");
        assert!(nodes[0].comments().head.is_empty() && a.comments().head.is_empty());
        assert!(nodes[0].comments().foot.is_empty() && a.comments().foot.is_empty());
    }

    #[test]
    fn a_stream_of_only_empty_documents_has_no_root() {
        // Nothing can carry them; the round-trip document replays its source.
        assert!(compose("---\n# only\n---\n").unwrap().is_empty());
    }

    #[test]
    fn empty_document_before_a_bare_root_ends_at_the_root_line() {
        // The root's first event sits past indentation, properties, or a key;
        // none of that line belongs to the empty document. A comment line
        // between the `...` and the root stays with the empty document.
        for (input, text) in [
            ("---\n...\n  a: 1\n", "---\n...\n"),
            ("---\n...\n&a key: value\n", "---\n...\n"),
            ("---\n...\n!!map\na: 1\n", "---\n...\n"),
            ("---\n...\n  plain\n", "---\n...\n"),
            ("---\n...\n  [1, 2]\n", "---\n...\n"),
            ("---\n...\n|\n  text\n", "---\n...\n"),
            ("---\n...\n# between\na: 1\n", "---\n...\n# between\n"),
            ("---\r\n...\r\n  a: 1\r\n", "---\r\n...\r\n"),
            ("---\r...\r  a: 1\r", "---\r...\r"),
        ] {
            let nodes = compose(input).unwrap();
            assert_eq!(empty_texts(&nodes[0]), (vec![text], vec![]), "{input:?}");
        }
    }

    #[test]
    fn comment_filter_keeps_comments_outside_every_empty_document() {
        let nodes =
            compose("# a\n---\n# x\n---\nk: 1 # b\n---\n# y\n...\n# z\nm: 2 # c\n").unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].comments().head.len(), 0);
        assert_eq!(get(&nodes[0], "k").comments().inline, Some("b"));
        assert_eq!(get(&nodes[1], "m").comments().inline, Some("c"));
        let texts = empty_texts(&nodes[1]).0;
        assert_eq!(texts, vec!["---\n# y\n...\n# z\n"]);
    }

    #[test]
    fn rejects_malformed_input() {
        assert!(compose("a: 'unterminated").is_err());
    }

    #[test]
    fn rejects_a_block_mapping_entry_without_colon() {
        // Same message and zero-based position as the fast decoder.
        for src in [
            "a: 1\n{{ if .X }}\nb: 2\n",
            "a: 1\n[x]\n",
            "a: 1\n!!keep: |+\n x\n",
            "a: &x 1\n*x\n",
            "? a\nb\n",
        ] {
            let err = compose(src).unwrap_err();
            assert_eq!(err.message, "expected ':' after mapping key", "{src:?}");
            assert_eq!((err.span.line, err.span.column), (1, 0), "{src:?}");
        }
    }

    #[test]
    fn rejects_what_reads_past_a_node() {
        // Text the grammar has no place for once a node is complete: a second
        // scalar in a sequence entry, a `?` after a flow node, a key after a
        // property, a plain scalar running into a second `:`. Message and
        // zero-based position, the same the fast decoder reports.
        for (src, message, line, column) in [
            (
                "- \"a\"\n  \"b\"\n",
                "a block sequence entry must start with '-'",
                1,
                2,
            ),
            (
                "[&a ? b : c]\n",
                "expected ',' or the end of the flow collection",
                0,
                4,
            ),
            (
                "{a: [] ? b: c}\n",
                "expected ',' or the end of the flow collection",
                0,
                7,
            ),
            ("&a ? b: c: d\n", "a mapping key is not allowed here", 0, 0),
            (
                "[a]: {b: c d: e}\n",
                "expected ',' or the end of the flow collection",
                0,
                12,
            ),
        ] {
            let err = compose(src).unwrap_err();
            assert_eq!(
                (err.message.as_str(), err.span.line, err.span.column),
                (message, line, column),
                "{src:?}"
            );
        }
    }

    #[test]
    fn indentless_sequence_as_explicit_key() {
        // Test-suite case 6PBE: both sequences sit at the indent of `?` and `:`.
        let roots = compose("---\n?\n- a\n- b\n:\n- c\n- d\n").unwrap();
        let YamlNodeKind::Mapping(pairs) = &roots[0].kind else {
            panic!("expected a mapping");
        };
        assert_eq!(pairs.len(), 1);

        let texts = |node: &YamlNode| match &node.kind {
            YamlNodeKind::Sequence(items) => items
                .iter()
                .map(|item| match &item.kind {
                    YamlNodeKind::Scalar(text, _) => text.clone(),
                    _ => panic!("expected a scalar"),
                })
                .collect::<Vec<_>>(),
            _ => panic!("expected a sequence"),
        };
        assert_eq!(texts(&pairs[0].0), ["a", "b"]);
        assert_eq!(texts(&pairs[0].1), ["c", "d"]);
        assert!(pairs[0].0.explicit_key);
    }

    fn scalar_text<'a>(node: &'a YamlNode, key: &str) -> &'a str {
        match &get(node, key).kind {
            YamlNodeKind::Scalar(text, _) => text,
            _ => panic!("expected a scalar"),
        }
    }

    #[test]
    fn block_scalars_fold_and_chomp_correctly() {
        // Literal keeps newlines; folded joins lines with spaces. This pins the
        // scanner's block-scalar handling.
        let r = root("lit: |\n  line1\n  line2\nfold: >\n  a\n  b\n");
        assert_eq!(scalar_text(&r, "lit"), "line1\nline2\n");
        assert_eq!(scalar_text(&r, "fold"), "a b\n");
    }

    #[test]
    fn plain_scalar_folds_continuation_beginning_with_indicator() {
        // The first line is an ordinary plain scalar; its continuation line
        // begins with `|` (an indicator that is special only at a node's start),
        // which in block context is just a scalar character, so the plain scalar
        // keeps folding. Regression pin for the scanner's continuation rule.
        let r = root("note: hello\n  | round\n");
        assert_eq!(scalar_text(&r, "note"), "hello | round");
    }

    /// Whether `input` repeats a mapping key, by the AST-path duplicate-key
    /// check, in error mode and in warn mode. Both must agree.
    fn repeats_a_key(input: &str, schema: Schema) -> bool {
        let nodes = compose(input).expect("valid YAML");
        let rejected =
            super::check_duplicate_keys(&nodes, schema, false, HandledTags::None).is_err();
        let warned = !super::collect_duplicate_keys(&nodes, schema, false, HandledTags::None)
            .unwrap()
            .is_empty();

        assert_eq!(rejected, warned, "{input:?}: the checks disagree");
        rejected
    }

    #[test]
    fn duplicate_keys_compare_the_way_python_dict_keys_do() {
        let repeated = [
            "a: 1\na: 2\n",
            "'a': 1\n\"a\": 2\n",
            "null: a\n~: b\n",
            "1: a\n1.0: b\n",
            "1: a\n0x1: b\n",
            "1000: a\n1e3: b\n",
            "0: a\n-0.0: b\n",
            "1: a\ntrue: b\n",
            ".nan: a\n.NaN: b\n",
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
            "&x 1: a\n*x : b\n*x : c\n",
            // An alias is the node its anchor names, so it repeats that key,
            // also from inside a collection key.
            "&x [1, 2]: a\n*x : b\n",
            "? &x {a: [1]}\n: 1\n? *x\n: 2\n",
            "&x a: 1\n? [*x, b]\n: 2\n? [a, b]\n: 3\n",
            "v: &x [1]\n? *x\n: 1\n? [1.0]\n: 2\n",
            // A redefined anchor names its nearest definition before the alias.
            "? &x a\n: 1\n? &x b\n: 2\n? *x\n: 3\n",
            "? ? ? k\n: 1\n? ? ? k\n: 2\n",
            "? - ? - k\n: 1\n? - ? - k\n: 2\n",
            "{{{k: 1}: 2}: 3}: a\n{{{k: 1}: 2}: 3}: b\n",
            "outer:\n  ? [x, {y: 1}]\n  : 1\n  ? [x, {y: 1}]\n  : 2\n",
        ];
        for input in repeated {
            assert!(repeats_a_key(input, Schema::Yaml12), "{input:?}");
        }

        let distinct = [
            "a: 1\nb: 2\n",
            "1: a\n'1': b\n",
            "'': a\n~: b\n",
            ".nan: a\n.inf: b\n",
            "2: a\ntrue: b\n",
            "!!str 1: a\n1: b\n",
            // A custom tag reads its scalar as a string, so `!t 1` is the
            // string "1", not the integer.
            "!t 1: a\n1: b\n",
            "!a:s b: 1\n!a s:b: 2\n",
            "[1, 2]: a\n[2, 1]: b\n",
            "[1]: a\n{1: null}: b\n",
            "[a, 1]: x\n{a: 1}: y\n",
            "{a: 1, b: 2}: x\n{b: 2, a: 1}: y\n",
            "[a, b]: 1\n['a, b']: 2\n",
            // An alias to a value, or to a later definition of its name,
            // is not the earlier key.
            "a: &x [1, 2]\n*x : b\n",
            "&x a: 1\nm: &x b\n*x : 3\n",
            "v: &x [1]\n? *x\n: 1\n? [2]\n: 2\n",
            "? ? ? k\n: 1\n? ? ? j\n: 2\n",
            "? ? ? k\n: 1\n? ? k\n: 2\n",
            "a: 1\n<<: {b: 2}\n<<: {c: 3}\n",
        ];
        for input in distinct {
            assert!(!repeats_a_key(input, Schema::Yaml12), "{input:?}");
        }

        for input in ["yes: a\ntrue: b\n", "on: a\n1: b\n"] {
            assert!(repeats_a_key(input, Schema::Yaml11), "{input:?}");
            assert!(!repeats_a_key(input, Schema::Yaml12), "{input:?}");
        }
    }

    #[test]
    fn timestamp_keys_compare_by_instant_when_timestamps_resolve() {
        let input = "2001-12-15 02:59:43Z: 1\n2001-12-15T02:59:43+00:00: 2\n";
        let nodes = compose(input).expect("valid YAML");

        let error = super::check_duplicate_keys(&nodes, Schema::Yaml12, true, HandledTags::None)
            .expect_err("repeats");
        assert_eq!(
            error.message,
            "duplicate mapping key: 2001-12-15T02:59:43+00:00"
        );
        assert_eq!(
            super::collect_duplicate_keys(&nodes, Schema::Yaml12, true, HandledTags::None)
                .unwrap()
                .len(),
            1
        );

        // Off, the two are distinct strings, and a quoted one never resolves.
        assert!(!repeats_a_key(input, Schema::Yaml12));
        let quoted = "'2001-12-15 02:59:43Z': 1\n2001-12-15T02:59:43+00:00: 2\n";
        let nodes = compose(quoted).expect("valid YAML");
        assert!(
            super::check_duplicate_keys(&nodes, Schema::Yaml12, true, HandledTags::None).is_ok()
        );
    }

    #[test]
    fn a_repeated_collection_key_reports_where_it_repeats() {
        let input = "? [1, {a: 1}]\n: x\n? [1.0, {a: true}]\n: y\n";
        let nodes = compose(input).expect("valid YAML");

        let error = super::check_duplicate_keys(&nodes, Schema::Yaml12, false, HandledTags::None)
            .expect_err("repeats");
        assert_eq!(error.message, "duplicate mapping key: [1.0, {a: true}]");
        assert_eq!((error.span.line, error.span.column), (2, 2));

        let warnings =
            super::collect_duplicate_keys(&nodes, Schema::Yaml12, false, HandledTags::None)
                .unwrap();
        let texts: Vec<_> = warnings.iter().map(|warning| warning.text(None)).collect();
        assert_eq!(
            texts,
            ["duplicate mapping key '[1.0, {a: true}]' at line 3, column 3; keeping the last value"]
        );
    }

    #[test]
    fn a_repeated_alias_key_is_named_as_the_value_it_stands_for() {
        let input = "? &k [a]\n: 1\n*k : 2\n";
        let nodes = compose(input).expect("valid YAML");

        let error = super::check_duplicate_keys(&nodes, Schema::Yaml12, false, HandledTags::None)
            .expect_err("repeats");
        assert_eq!(error.message, "duplicate mapping key: [a]");
        assert_eq!((error.span.line, error.span.column), (2, 0));

        let warnings =
            super::collect_duplicate_keys(&nodes, Schema::Yaml12, false, HandledTags::None)
                .unwrap();
        let texts: Vec<_> = warnings.iter().map(|warning| warning.text(None)).collect();
        assert_eq!(
            texts,
            ["duplicate mapping key '[a]' at line 3, column 1; keeping the last value"]
        );
    }

    #[test]
    fn an_alias_key_resolves_within_its_own_document() {
        // The second document defines `k` again, so its alias names that
        // definition, not the first document's.
        let input = "&k a: 1\n--- \n&k b: 1\n? *k\n: 2\n";
        let nodes = compose(input).expect("valid YAML");
        let error = super::check_duplicate_keys(&nodes, Schema::Yaml12, false, HandledTags::None)
            .expect_err("repeats");
        assert_eq!(error.message, "duplicate mapping key: b");
        assert_eq!(error.span.line, 3);
    }

    #[test]
    fn an_alias_bomb_key_signs_each_definition_once() {
        // Every level doubles the one before, so expanding the last alias
        // would sign about 2^levels collections. Signing each definition once
        // signs about one per level.
        let levels = 40;
        let mut input = String::from("a0: &a0 [x, x]\n");
        for level in 1..levels {
            let previous = level - 1;
            input.push_str(&format!(
                "a{level}: &a{level} [*a{previous}, *a{previous}]\n"
            ));
        }
        let last = levels - 1;
        input.push_str(&format!("? *a{last}\n: 1\n? [*a{last}]\n: 2\n"));
        let nodes = compose(&input).expect("valid YAML");

        let before = crate::decode::key_signature::collections_signed();
        assert!(
            super::check_duplicate_keys(&nodes, Schema::Yaml12, false, HandledTags::None).is_ok()
        );
        assert!(
            super::collect_duplicate_keys(&nodes, Schema::Yaml12, false, HandledTags::None)
                .unwrap()
                .is_empty()
        );
        let signed = crate::decode::key_signature::collections_signed() - before;
        assert!(signed <= 4 * levels, "signed {signed} collections");
    }

    /// The comment walk visits each node once, on a stack that grows: a
    /// document near the nesting cap composes on a small thread stack, and the
    /// deepest value still gets the comments around it.
    #[test]
    fn a_deep_commented_document_composes_on_a_small_stack() {
        let depth = 990;
        let mut source: String = (0..depth)
            .map(|level| format!("{}k:   # level {level}\n", " ".repeat(level)))
            .collect();
        source.push_str(&" ".repeat(depth));
        source.push_str("v  # leaf\n");

        let leaf = std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                let roots = compose(&source).expect("valid YAML");
                let mut node = &roots[0];
                while let YamlNodeKind::Mapping(pairs) = &node.kind {
                    node = &pairs[0].1;
                }
                node.to_comments()
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(leaf.inline.as_deref(), Some("level 989"));
        assert_eq!(leaf.inline_spaces, 3);
        assert_eq!(leaf.head[0].text.as_ref(), "leaf");
    }

    /// A composed stream written out, one line per node, indented by depth:
    /// what the node is, where it starts and ends (`line:column@offset`, all
    /// zero-based), and each detail the emitter or the Python API reads that
    /// differs from a fresh node's. A document root also shows its document
    /// details, and the stream its empty documents.
    fn layout(input: &str) -> String {
        let stream =
            compose_stream_with(input, ParseOptions::default()).expect("the input composes");
        let mut lines = Vec::new();
        for root in &stream.roots {
            write_node(root, 0, &mut lines);
        }
        if !stream.empty_documents.is_empty() || stream.leading_bom {
            lines.push(format!(
                "stream: bom {} {:?}",
                stream.leading_bom, stream.empty_documents
            ));
        }

        // What the emitter writes from the tree, as `to_yaml` does once the
        // document is edited.
        let emitted = emit_stream_with(&stream, NullStyle::default()).unwrap();
        lines.push(format!("emits {:?}", String::from_utf8_lossy(&emitted)));
        lines.join("\n")
    }

    fn write_node(node: &YamlNode, depth: usize, lines: &mut Vec<String>) {
        let kind = match &node.kind {
            YamlNodeKind::Scalar(text, style) => format!("{text:?} {style:?}"),
            YamlNodeKind::Sequence(_) => "seq".to_owned(),
            YamlNodeKind::Mapping(_) => "map".to_owned(),
            YamlNodeKind::Alias(name) => format!("*{name}"),
            YamlNodeKind::Null => "null".to_owned(),
        };
        let at = |line: u32, column: u32, offset: usize| format!("{line}:{column}@{offset}");
        let mut line = format!(
            "{}{kind} {}..{}",
            "  ".repeat(depth),
            at(node.span.line, node.span.column, node.span.offset),
            at(node.end_line, node.end_column, node.end_offset)
        );

        if let Some(anchor) = node.anchor() {
            line.push_str(&format!(" &{anchor}"));
        }
        if let Some(tag) = node.tag() {
            line.push_str(&format!(" {tag:?}"));
        }
        if matches!(
            node.kind,
            YamlNodeKind::Sequence(_) | YamlNodeKind::Mapping(_)
        ) {
            line.push_str(&format!(" {:?}", node.style));
        }
        if node.explicit_key {
            line.push_str(" explicit-key");
        }
        let comments = format!("{:?}", node.to_comments());
        if comments != format!("{:?}", Comments::default()) {
            line.push_str(&format!(" {comments}"));
        }
        if depth == 0 {
            line.push_str(&format!(
                " | start {} directives {:?} bom {} {:?}",
                node.explicit_start,
                node.directives(),
                node.leading_bom(),
                node.empty_documents()
            ));
        }
        lines.push(line);

        match &node.kind {
            YamlNodeKind::Mapping(pairs) => {
                for (key, value) in pairs {
                    write_node(key, depth + 1, lines);
                    write_node(value, depth + 1, lines);
                }
            }
            YamlNodeKind::Sequence(items) => {
                for item in items {
                    write_node(item, depth + 1, lines);
                }
            }
            _ => {}
        }
    }

    /// The trees the composer builds for the corner cases of the grammar:
    /// missing values and empty keys (a null at the start of the document,
    /// zero width), properties with no node after them, dashes with nothing
    /// or a comment after them, empty documents, directives, a byte order
    /// mark, block scalars and complex keys. Each is pinned whole, so a
    /// change to any span, style or comment shows up here first.
    #[test]
    fn composed_trees_keep_their_layout() {
        for (input, expected) in [
            (
                "a:\nb: 1\n",
                r#"
map 0:0@0..1:4@7 Block | start false directives [] bom false None
  "a" Plain 0:0@0..0:1@1
  null 0:2@2..0:2@2
  "b" Plain 1:0@3..1:1@4
  "1" Plain 1:3@6..1:4@7 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
emits "a:\nb: 1\n""#,
            ),
            (
                "? a\n",
                r#"
map 0:0@0..0:3@3 Block | start false directives [] bom false None
  "a" Plain 0:2@2..0:3@3 explicit-key
  null 0:3@3..0:3@3
emits "? a\n""#,
            ),
            (
                "?\n: v\n",
                r#"
map 0:0@0..1:3@5 Block | start false directives [] bom false None
  null 0:0@0..0:0@0 explicit-key
  "v" Plain 1:2@4..1:3@5
emits "?\n: v\n""#,
            ),
            (
                ": v\n",
                r#"
map 0:0@0..0:3@3 Block | start false directives [] bom false None
  null 0:0@0..0:0@0
  "v" Plain 0:2@2..0:3@3 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
emits ": v\n""#,
            ),
            (
                "{a, b: , : c}\n",
                r#"
map 0:0@0..0:13@13 Flow | start false directives [] bom false None
  "a" Plain 0:1@1..0:2@2
  null 0:2@2..0:2@2
  "b" Plain 0:4@4..0:5@5
  null 0:6@6..0:6@6
  null 0:9@9..0:9@9
  "c" Plain 0:11@11..0:12@12
emits "{a, b: , : c}\n""#,
            ),
            (
                "[a: , : b, ? c]\n",
                r#"
seq 0:0@0..0:15@15 Flow | start false directives [] bom false None
  map 0:1@1..0:3@3 Flow Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 0, compact: true, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    "a" Plain 0:1@1..0:2@2
    null 0:3@3..0:3@3
  map 0:6@6..0:9@9 Flow Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 0, compact: true, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    null 0:6@6..0:6@6
    "b" Plain 0:8@8..0:9@9
  map 0:11@11..0:14@14 Flow Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 0, compact: true, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    "c" Plain 0:13@13..0:14@14 explicit-key
    null 0:14@14..0:14@14
emits "[a: , {: b}, ? c]\n""#,
            ),
            (
                "[[a]: b, {c: d}: , [e]]\n",
                r#"
seq 0:0@0..0:23@23 Flow | start false directives [] bom false None
  map 0:1@1..0:7@7 Flow Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 0, compact: true, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    seq 0:1@1..0:4@4 Flow
      "a" Plain 0:2@2..0:3@3
    "b" Plain 0:6@6..0:7@7
  map 0:9@9..0:16@16 Flow Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 0, compact: true, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    map 0:9@9..0:15@15 Flow
      "c" Plain 0:10@10..0:11@11
      "d" Plain 0:13@13..0:14@14 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    null 0:16@16..0:16@16
  seq 0:19@19..0:22@22 Flow
    "e" Plain 0:20@20..0:21@21
emits "[[a]: b, {c: d}: , [e]]\n""#,
            ),
            (
                "[&c c: d, !t e: f]\n",
                r#"
seq 0:0@0..0:18@18 Flow | start false directives [] bom false None
  map 0:4@4..0:8@8 Flow Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 0, compact: true, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    "c" Plain 0:4@4..0:5@5 &c
    "d" Plain 0:7@7..0:8@8 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
  map 0:13@13..0:17@17 Flow Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 0, compact: true, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    "e" Plain 0:13@13..0:14@14 "!t"
    "f" Plain 0:16@16..0:17@17 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
emits "[&c c: d, !t e: f]\n""#,
            ),
            (
                "[!t : x, &a\r: y, ? !t : z]\n",
                r#"
seq 0:0@0..1:14@26 Flow | start false directives [] bom false None
  map 0:3@3..0:7@7 Flow Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 0, compact: true, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    null 0:3@3..0:3@3 "!t"
    "x" Plain 0:6@6..0:7@7
  map 0:11@11..1:3@15 Flow Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 0, compact: true, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    null 0:11@11..0:11@11 &a
    "y" Plain 1:2@14..1:3@15
  map 1:5@17..1:13@25 Flow Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 0, compact: true, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    null 1:9@21..1:9@21 "!t" explicit-key
    "z" Plain 1:12@24..1:13@25
emits "[{!t : x}, {&a\n: y}, {? !t : z}]\n""#,
            ),
            (
                "[!:\r:]\n",
                r#"
seq 0:0@0..1:2@6 Flow | start false directives [] bom false None
  map 0:3@3..1:1@5 Flow Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 0, compact: true, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    null 0:3@3..0:3@3 "!:"
    null 1:1@5..1:1@5
emits "[{!:\n:}]\n""#,
            ),
            (
                "-\n- - a\n-   b\n-\n  # note\n  c\n",
                r#"
seq 0:0@0..5:3@28 Block | start false directives [] bom false None
  null 0:0@0..0:0@0
  seq 1:2@4..1:5@7 Block Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 0, compact: true, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    "a" Plain 1:4@6..1:5@7 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
  "b" Plain 2:4@12..2:5@13 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 3, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
  "c" Plain 5:2@27..5:3@28 Comments { blank_before: 0, head: [HeadComment { text: "note", unspaced: false, below_introducer: true, behind_header: false, header_spaces: 0, blank_after: 0, whitespace_after: "", line_end_blanks: "", column_offset: 0, above_marker: false, behind_marker: false, set_by_edit: false }], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 0, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
emits "-\n- - a\n-   b\n-\n  # note\n  c\n""#,
            ),
            (
                "k:\n-\n- x\nq:\n",
                r#"
map 0:0@0..3:2@11 Block | start false directives [] bom false None
  "k" Plain 0:0@0..0:1@1
  seq 1:0@3..2:3@8 Block
    null 1:0@3..1:0@3
    "x" Plain 2:2@7..2:3@8 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
  "q" Plain 3:0@9..3:1@10
  null 3:2@11..3:2@11
emits "k:\n-\n- x\nq:\n""#,
            ),
            (
                "a: &x\nb: !t\nc: *x\n",
                r#"
map 0:0@0..2:5@17 Block | start false directives [] bom false None
  "a" Plain 0:0@0..0:1@1
  null 0:5@5..0:5@5 &x Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
  "b" Plain 1:0@6..1:1@7
  null 1:5@11..1:5@11 "!t" Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
  "c" Plain 2:0@12..2:1@13
  *x 2:3@15..2:5@17 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
emits "a: &x\nb: !t\nc: *x\n""#,
            ),
            (
                "--- # one\n...\n%YAML 1.2\n---\na: 1\n---\n...\n# end\n",
                r#"
map 4:0@28..4:4@32 Block | start true directives ["YAML 1.2"] bom false Some(EmptyDocuments { before: [EmptyDocument { text: "--- # one\n...\n", has_directives: false, explicit_end: true }], after: [EmptyDocument { text: "---\n...\n# end\n", has_directives: false, explicit_end: true }] })
  "a" Plain 4:0@28..4:1@29
  "1" Plain 4:3@31..4:4@32 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
emits "--- # one\n...\n%YAML 1.2\n---\na: 1\n---\n...\n# end\n""#,
            ),
            (
                "\u{feff}--- \n---\n",
                r#"
stream: bom true [EmptyDocument { text: "--- \n", has_directives: false, explicit_end: false }, EmptyDocument { text: "---\n", has_directives: false, explicit_end: false }]
emits "\u{feff}--- \n---\n""#,
            ),
            (
                "%TAG !e! tag:example.com,2000:\n--- !e!x\nv\n",
                r#"
"v" Plain 2:0@40..2:1@41 "!e!x" ("tag:example.com,2000:x") | start true directives ["TAG !e! tag:example.com,2000:"] bom false None
emits "%TAG !e! tag:example.com,2000:\n--- !e!x\nv\n""#,
            ),
            (
                "a: |\n  x\n\n  y\nb: >-\n  z\n  w\nc: one\n  two\n",
                r#"
map 0:0@0..8:5@40 Block | start false directives [] bom false None
  "a" Plain 0:0@0..0:1@1
  "x\n\ny\n" Literal 0:3@3..4:0@14 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: Some("|\n  x\n\n  y\n"), foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
  "b" Plain 4:0@14..4:1@15
  "z w" Folded 4:3@17..7:0@28 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: Some(">-\n  z\n  w\n"), foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
  "c" Plain 7:0@28..7:1@29
  "one two" Plain 7:3@31..8:5@40 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: Some("one\n  two"), foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
emits "a: |\n  x\n\n  y\nb: >-\n  z\n  w\nc: one\n  two\n""#,
            ),
            (
                "{a: 1}: b\n",
                r#"
map 0:0@0..0:9@9 Block | start false directives [] bom false None
  map 0:0@0..0:6@6 Flow
    "a" Plain 0:1@1..0:2@2
    "1" Plain 0:4@4..0:5@5 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
  "b" Plain 0:8@8..0:9@9 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
emits "{a: 1}: b\n""#,
            ),
            (
                "? [1]\n: v\n",
                r#"
map 0:0@0..1:3@9 Block | start false directives [] bom false None
  seq 0:2@2..0:5@5 Flow explicit-key
    "1" Plain 0:3@3..0:4@4
  "v" Plain 1:2@8..1:3@9 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
emits "? [1]\n: v\n""#,
            ),
            (
                "\u{feff}x:\r\n  é: 1\r\n  [a]: b\r\n",
                r#"
map 0:0@3..2:8@24 Block | start false directives [] bom true None
  "x" Plain 0:0@3..0:1@4
  map 1:2@9..2:8@24 Block
    "é" Plain 1:2@9..1:3@11
    "1" Plain 1:5@13..1:6@14 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
    seq 2:2@18..2:5@21 Flow
      "a" Plain 2:3@19..2:4@20
    "b" Plain 2:7@23..2:8@24 Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_unspaced: false, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false, blanks_behind_value: "", blanks_behind_inline: "", blanks_before_inline: "", whitespace_before: "" }
emits "\u{feff}x:\n  é: 1\n  [a]: b\n""#,
            ),
        ] {
            assert_eq!(
                layout(input),
                expected.trim_start_matches('\n'),
                "{input:?}"
            );
        }
    }

    /// The stream `nodes` hold, put back together from each root's source
    /// text and the empty documents around it.
    fn joined_texts(nodes: &[YamlNode]) -> Option<String> {
        let mut joined = String::new();
        for node in nodes {
            let text = node.document_text()?;
            let (before, after) = empty_texts(node);
            joined.push_str(&text.lead);
            joined.extend(before);
            joined.push_str(&text.own);
            joined.extend(after);
        }
        Some(joined)
    }

    #[test]
    fn document_texts_split_the_stream_without_a_gap() {
        // Every byte lands in exactly one root's text or empty document, so
        // writing them all back gives the stream, a byte order mark aside.
        for input in [
            "a: 1\n---\nb: 2\n",
            "# head\na: 1 # x\n\n# between\n...\n# after\n---\n# d\nb: [ 1,   2 ]   # y\n...\n# tail\n",
            "a: |+\n  x\n\n---\nb: 1\n",
            "a: |\n  # not a comment\n---\nb: 1\n",
            "a: \"x\n  # not a comment either\"\n---\nb: 1\n",
            "%YAML 1.1\n---\na: 1\n...\n%YAML 1.1\n---\nb: 1\n",
            "a: 1\n--- # m\n---\n# z\nb: 1\n---\n# trailing empty\n",
            "\u{feff}a: 1\n---\nb: 1",
            "? a\n:\n# c\n---\nb: 1\n",
            "z: [\n  'a'\n  ]\n---\nq: \"one\n  two\"\n",
            "a: 1\n...\nb: 2\n",
        ] {
            let nodes = compose(input).unwrap();
            assert_eq!(
                joined_texts(&nodes).as_deref(),
                Some(input.trim_start_matches('\u{feff}')),
                "{input:?}"
            );
        }
    }

    #[test]
    fn document_texts_follow_the_comments() {
        // A comment above a `...` belongs to the document that ends there, in
        // the tree, so it is in that document's text too. One below it, above
        // a `---`, belongs to the document after it, and opens that text.
        let nodes = compose("a: 1\n# c\n...\n# d\n---\nb: 1\n").unwrap();
        let first = nodes[0].document_text().unwrap();
        let second = nodes[1].document_text().unwrap();
        assert_eq!(first.own, "a: 1\n# c\n...\n");
        assert!(first.own_ends_document);
        assert_eq!(second.lead, "# d\n");
        assert_eq!(second.own, "---\nb: 1\n");
        assert!(!second.own_ends_document);
    }

    #[test]
    fn a_comment_the_split_cannot_place_leaves_no_document_texts() {
        // The blank in front of the comment is still the block scalar's, so
        // the line it is on is the first document's. The tree gives the
        // comment to the second one. No split can hold it once, so neither
        // document keeps a text.
        let nodes = compose("a: |\n  t\n # c\n---\nb: 1\n").unwrap();
        assert!(nodes.iter().all(|node| node.document_text().is_none()));

        // The comments above and after a closing bracket are the first
        // document's, like the bracket.
        let nodes = compose("a: [\n  1\n  # in\n  ] # c\n---\nb: 1\n").unwrap();
        assert!(nodes.iter().all(|node| node.document_text().is_some()));
    }

    #[test]
    fn a_stream_in_one_line_break_keeps_its_document_texts() {
        // The writer turns the `\n` the emitter writes into the stream's own
        // line break, so its texts can be kept next to rebuilt documents.
        for input in ["a: 1\r\n---\r\nb: 2\r\n", "a: 1\r---\rb: 2\r"] {
            let nodes = compose(input).unwrap();
            assert!(
                nodes.iter().all(|node| node.document_text().is_some()),
                "{input:?}"
            );
        }
    }

    #[test]
    fn a_stream_that_mixes_line_breaks_leaves_no_document_texts() {
        // Its rebuilt documents have no one line break to be written in, and
        // kept texts next to them would mix line endings more. The stream is
        // rebuilt whole.
        for input in ["a: 1\n---\nb: 2\r\n", "a: 1\r\n---\rb: 2\r\n"] {
            let nodes = compose(input).unwrap();
            assert!(
                nodes.iter().all(|node| node.document_text().is_none()),
                "{input:?}"
            );
        }
    }
}
