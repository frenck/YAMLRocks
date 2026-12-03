use std::collections::{HashMap, HashSet};
use std::marker::PhantomData;

use crate::decode::key_signature::{Collection, KeySignature, KeySignatures, SeenKeys};
use crate::decode::{DecodeError, TagHandles};
use crate::parser::validate::{self, MAX_DEPTH};
use crate::parser::{Event, EventKind, ParseOptions, Parser};
use crate::resolver::{ResolvedValue, Schema};
use crate::scanner::{Comment, ScalarStyle, ScanError, Span};

use super::ast::{
    Comments, EmptyDocument, EmptyDocuments, HeadComment, NodeStyle, NodeTag, YamlNode,
    YamlNodeKind,
};
use super::data_rules::{DataReading, DataRules};
use super::value::plain_timestamp;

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
/// instead, and [`emit_stream_with`] writes them back.
///
/// [`emit_stream_with`]: super::emit::emit_stream_with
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
}

/// Like [`compose_with`], keeping the empty documents of a stream that has no
/// root (see [`ComposedStream`]).
pub fn compose_stream_with(
    input: &str,
    options: ParseOptions,
) -> Result<ComposedStream, ScanError> {
    let mut parser = Parser::new(input).with_options(options);
    let (events, mut comments) = parser.parse_all_with_comments()?;
    let mut composer = Composer::new(input);
    let mut roots = composer
        .compose_stream(&events, false)
        .map_err(grammar_error)?;
    retain_node_comments(&mut comments, &composer.empty_document_ranges);
    attach_comments(
        &mut roots,
        &comments,
        input,
        &composer.line_starts,
        &composer.dash_positions,
    );
    mark_leading_bom(&mut roots, parser.had_bom());

    let leading_bom = roots.is_empty() && parser.had_bom();
    Ok(ComposedStream {
        roots,
        empty_documents: composer.rootless_empty_documents,
        leading_bom,
    })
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
            first.leading_bom = true;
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
    let mut parser = Parser::new(input).with_options(options);
    let (events, comments) = parser.parse_all_with_comments()?;
    let mut composer = Composer::new(input);
    composer.data = data;
    let mut nodes = composer.compose_stream(&events, true)?;
    attach_comments(
        &mut nodes,
        &comments,
        input,
        &composer.line_starts,
        &composer.dash_positions,
    );
    mark_leading_bom(&mut nodes, parser.had_bom());
    Ok(nodes)
}

/// Compose every document together with its verbatim source slice. Boundaries
/// come from the parser's document/directive events, never from scanning lines.
pub fn compose_all_with_source(
    input: &str,
    options: ParseOptions,
) -> Result<Vec<(YamlNode, String)>, ScanError> {
    let mut parser = Parser::new(input).with_options(options);
    let (events, comments) = parser.parse_all_with_comments()?;
    let mut composer = Composer::new(input);
    let mut nodes = composer
        .compose_stream(&events, true)
        .map_err(grammar_error)?;
    attach_comments(
        &mut nodes,
        &comments,
        input,
        &composer.line_starts,
        &composer.dash_positions,
    );
    mark_leading_bom(&mut nodes, parser.had_bom());
    composer.document_starts.push(input.len());
    Ok(nodes
        .into_iter()
        .zip(composer.document_starts.windows(2))
        .map(|(node, range)| (node, input[range[0]..range[1]].to_owned()))
        .collect())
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
    let mut parser = Parser::new_with_file_id(input, file_id).with_options(options);
    let (events, mut comments) = parser.parse_all_with_comments()?;
    let mut composer = Composer::new(input);
    composer.data = data;
    let mut nodes = composer.compose_stream(&events, false)?;
    retain_node_comments(&mut comments, &composer.empty_document_ranges);
    attach_comments(
        &mut nodes,
        &comments,
        input,
        &composer.line_starts,
        &composer.dash_positions,
    );
    mark_leading_bom(&mut nodes, parser.had_bom());
    Ok(nodes)
}

/// A composer error as the grammar error it is. Only a read under
/// [`DataRules`] reports any other kind, so a plain composition loses nothing.
fn grammar_error(error: DecodeError) -> ScanError {
    ScanError::new(error.message, error.span)
}

/// Reject any block/flow mapping in the composed AST that repeats a key, the
/// AST-path equivalent of the fast decoder's `OPT_DUPLICATE_KEYS_ERROR`. The
/// merge key `<<` is exempt, matching the fast path. Keys are compared by their
/// resolved value, so `1` and `"1"` are distinct but `1` and `0x1` are not.
/// With `resolve_timestamps` set, a plain timestamp key compares by the
/// date or datetime it reads as, so two spellings of one instant repeat.
pub fn check_duplicate_keys(
    nodes: &[YamlNode],
    schema: Schema,
    resolve_timestamps: bool,
) -> Result<(), ScanError> {
    let mut signer = KeySigner::new(schema, resolve_timestamps);
    for node in nodes {
        check_node_duplicate_keys(node, &mut signer)?;
    }
    Ok(())
}

fn check_node_duplicate_keys<'tree>(
    node: &'tree YamlNode,
    signer: &mut KeySigner<'tree>,
) -> Result<(), ScanError> {
    // Grow the native stack on demand: this recurses once per nesting level over
    // attacker-controlled AST depth (bounded by the composer's MAX_DEPTH), so a
    // small thread stack could otherwise overflow. See [`crate::stack`].
    crate::stack::guard(|| check_node_duplicate_keys_inner(node, signer))
}

fn check_node_duplicate_keys_inner<'tree>(
    node: &'tree YamlNode,
    signer: &mut KeySigner<'tree>,
) -> Result<(), ScanError> {
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            // A `HashSet` of key signatures gives O(1) membership; a linear scan
            // made a large mapping quadratic. `<<` is exempt and never recorded.
            let mut seen =
                SeenKeys::with_capacity_and_hasher(pairs.len(), ahash::RandomState::new());
            for (key, val) in pairs {
                let signature = signer.signature(key);
                if !signer.is_merge_key(signature) && !seen.insert(signature) {
                    return Err(ScanError::new(
                        format!("duplicate mapping key: {}", signer.key_text(key)),
                        key.span,
                    ));
                }
                check_node_duplicate_keys(key, signer)?;
                check_node_duplicate_keys(val, signer)?;
            }
            Ok(())
        }
        YamlNodeKind::Sequence(items) => {
            for item in items {
                check_node_duplicate_keys(item, signer)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Collect a non-fatal diagnostic for every repeated mapping key, the warn-mode
/// counterpart to [`check_duplicate_keys`]: it walks the whole tree rather than
/// stopping at the first duplicate, and never errors. Each message names the key
/// and its 1-based line/column, for the caller to emit through Python logging.
pub fn collect_duplicate_keys(
    nodes: &[YamlNode],
    schema: Schema,
    resolve_timestamps: bool,
) -> Vec<String> {
    let mut signer = KeySigner::new(schema, resolve_timestamps);
    let mut out = Vec::new();
    for node in nodes {
        collect_node_duplicate_keys(node, &mut signer, &mut out);
    }
    out
}

fn collect_node_duplicate_keys<'tree>(
    node: &'tree YamlNode,
    signer: &mut KeySigner<'tree>,
    out: &mut Vec<String>,
) {
    // Grow the native stack on demand (see `check_node_duplicate_keys`); this
    // recurses over attacker-controlled AST depth.
    crate::stack::guard(|| collect_node_duplicate_keys_inner(node, signer, out))
}

fn collect_node_duplicate_keys_inner<'tree>(
    node: &'tree YamlNode,
    signer: &mut KeySigner<'tree>,
    out: &mut Vec<String>,
) {
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            // `HashSet` membership is O(1); a linear scan made a large mapping
            // quadratic. `<<` is exempt and never recorded.
            let mut seen =
                SeenKeys::with_capacity_and_hasher(pairs.len(), ahash::RandomState::new());
            for (key, val) in pairs {
                let signature = signer.signature(key);
                if !signer.is_merge_key(signature) && !seen.insert(signature) {
                    out.push(format!(
                        "duplicate mapping key '{}' at line {}, column {}; keeping the last value",
                        signer.key_text(key),
                        key.span.line + 1,
                        key.span.column + 1
                    ));
                }
                collect_node_duplicate_keys(key, signer, out);
                collect_node_duplicate_keys(val, signer, out);
            }
        }
        YamlNodeKind::Sequence(items) => {
            for item in items {
                collect_node_duplicate_keys(item, signer, out);
            }
        }
        _ => {}
    }
}

/// Collect a diagnostic for every plain scalar whose resolved type differs
/// between YAML 1.1 and 1.2 (the 1.1-only constructs a migration must find), for
/// the caller to emit through Python logging. The AST-path counterpart to the
/// fast decoder's per-scalar check; both share [`crate::resolver::yaml_11_divergence`].
pub fn collect_yaml_11_divergences(nodes: &[YamlNode], schema: Schema) -> Vec<String> {
    let mut out = Vec::new();
    for node in nodes {
        collect_node_divergences(node, schema, &mut out);
    }
    out
}

fn collect_node_divergences(node: &YamlNode, schema: Schema, out: &mut Vec<String>) {
    match &node.kind {
        YamlNodeKind::Scalar(text, style) => {
            if let Some((t11, t12)) =
                crate::resolver::yaml_11_divergence(schema, text, *style, node.resolved_tag())
            {
                out.push(format!(
                    "YAML 1.1 syntax '{text}' resolves as {t11} in 1.1 but {t12} in 1.2 \
                     at line {}, column {}",
                    node.span.line + 1,
                    node.span.column + 1
                ));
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

/// Signs the mapping keys of one composed tree for the duplicate-key checks.
///
/// A signature is canonical and type-tagged, so equal keys collide and
/// differently-typed keys (`1` vs `"1"`) do not. Numeric keys collapse the way
/// Python's `dict` does (`1`, `1.0`, and `True` are one key), so the check
/// catches a collision that only appears once the mapping becomes a `dict`.
///
/// A collection is signed from its children's signatures (see
/// [`KeySignatures`]), once: its signature is remembered by the node's
/// address, so a mapping inside a key reuses what signing the key worked out
/// instead of walking the same levels again. The tree stays borrowed for as
/// long as the signer lives, so an address names the same node throughout.
struct KeySigner<'tree> {
    schema: Schema,
    /// Read a plain, untagged timestamp as the date or datetime the value
    /// conversion gives Python, rather than as a string.
    resolve_timestamps: bool,
    signatures: KeySignatures,
    /// The signature of every collection signed so far, by its address.
    signed: HashMap<*const YamlNode, KeySignature>,
    /// The signature of the plain merge key `<<`. A mapping may repeat a merge
    /// key, so the checks let this one through.
    merge_key: KeySignature,
    tree: PhantomData<&'tree YamlNode>,
}

impl<'tree> KeySigner<'tree> {
    fn new(schema: Schema, resolve_timestamps: bool) -> Self {
        let mut signatures = KeySignatures::default();
        let merge_key = scalar_signature(&mut signatures, ResolvedValue::String("<<".into()));

        Self {
            schema,
            resolve_timestamps,
            signatures,
            signed: HashMap::new(),
            merge_key,
            tree: PhantomData,
        }
    }

    /// Whether `signature` is the plain merge key's, which may repeat.
    fn is_merge_key(&self, signature: KeySignature) -> bool {
        signature == self.merge_key
    }

    /// A repeated `key` as message text, read the way it was signed.
    fn key_text(&self, key: &YamlNode) -> String {
        crate::key_text::node_key_text(key, self.schema, self.resolve_timestamps)
    }

    /// The signature of `node`, a mapping key or part of one.
    fn signature(&mut self, node: &'tree YamlNode) -> KeySignature {
        let address: *const YamlNode = node;
        if let Some(&signature) = self.signed.get(&address) {
            return signature;
        }

        let untagged = match &node.kind {
            // A key can be as deep as the document, so grow the native stack on
            // the way down. See [`crate::stack`].
            YamlNodeKind::Sequence(items) => crate::stack::guard(|| {
                let items = items.iter().map(|item| self.signature(item)).collect();
                self.signatures.collection(Collection::Sequence(items))
            }),
            YamlNodeKind::Mapping(pairs) => crate::stack::guard(|| {
                let pairs = pairs
                    .iter()
                    .flat_map(|(key, value)| [key, value])
                    .map(|node| self.signature(node))
                    .collect();
                self.signatures.collection(Collection::Mapping(pairs))
            }),
            // The rest are cheap to sign again, and most keys are scalars, so
            // only collections are remembered.
            YamlNodeKind::Scalar(text, style) => {
                // Signed as the fast decoder signs a timestamp, so the two
                // paths agree on which spellings are one key.
                let timestamp =
                    plain_timestamp(text, *style, node.resolved_tag(), self.resolve_timestamps);
                if let Some(timestamp) = timestamp {
                    return self
                        .signatures
                        .scalar(format_args!("ts:{}", timestamp.to_iso()));
                }

                let resolved = self.schema.resolve(text, *style, node.resolved_tag());
                let untagged = scalar_signature(&mut self.signatures, resolved);
                return self.tagged(node, untagged);
            }
            // An empty node is null unless a tag says otherwise: `? !!str`
            // is the empty string, as the value conversion and the fast
            // decoder read it, so it is not the same key as `? ~`.
            YamlNodeKind::Null => {
                let resolved = match node.resolved_tag() {
                    Some(tag) => self.schema.resolve("", ScalarStyle::Plain, Some(tag)),
                    None => ResolvedValue::Null,
                };
                let untagged = scalar_signature(&mut self.signatures, resolved);
                return self.tagged(node, untagged);
            }
            YamlNodeKind::Alias(name) => {
                let untagged = self.signatures.scalar(format_args!("alias:{name}"));
                return self.tagged(node, untagged);
            }
        };

        let signature = self.tagged(node, untagged);
        self.signed.insert(address, signature);
        signature
    }

    /// `untagged`, the signature of `node`'s value, with its custom tag.
    fn tagged(&mut self, node: &YamlNode, untagged: KeySignature) -> KeySignature {
        // A custom tag is part of the key: `!a 5` and `!b 5` are two keys, as
        // they are for the fast decoder, which keeps the tag around the value.
        match node.resolved_tag() {
            Some(tag) if crate::decode::is_custom_tag(tag) => self
                .signatures
                .collection(Collection::Tagged(tag.to_owned(), untagged)),
            _ => untagged,
        }
    }
}

/// The signature of a resolved scalar, without its custom tag.
fn scalar_signature(signatures: &mut KeySignatures, resolved: ResolvedValue) -> KeySignature {
    match resolved {
        ResolvedValue::Null => signatures.scalar(format_args!("null")),
        // Python: `True == 1`, `False == 0`, so a bool collides with the matching
        // integer; an integral float collides with the integer.
        ResolvedValue::Bool(b) => signatures.scalar(format_args!("n:{}", i64::from(b))),
        ResolvedValue::Int(i) => signatures.scalar(format_args!("n:{i}")),
        ResolvedValue::BigInt(s) => signatures.scalar(format_args!("n:{s}")),
        ResolvedValue::Float(f) => {
            if f.is_finite()
                && f.fract() == 0.0
                && (-9.223_372_036_854_776e18..9.223_372_036_854_776e18).contains(&f)
            {
                signatures.scalar(format_args!("n:{}", f as i64))
            } else {
                signatures.scalar(format_args!("f:{}", f.to_bits()))
            }
        }
        // The length marks where the string ends.
        ResolvedValue::String(s) => signatures.scalar(format_args!("s:{}:{s}", s.len())),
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
///   comment.
///
/// Any comments left after the walk (trailing the final node) become foot
/// comments on the last top-level node.
fn attach_comments(
    nodes: &mut [YamlNode],
    comments: &[Comment],
    input: &str,
    line_starts: &[usize],
    dash_positions: &std::collections::HashSet<(u32, u32)>,
) {
    // Unlike comment attachment, blank-line spacing must be recorded even for a
    // document with no comments at all, so this walk always runs.
    //
    // Blank source lines are collected up front (a line is blank when it has no
    // non-whitespace content). A node's leading blank count is then the size of
    // the intersection of the gap before it with this set, rather than
    // `approximate_end` arithmetic, which is only a best-effort estimate for
    // block scalars and would miscount the content lines of a `|`/`>` block as
    // blanks. The lines are the scanner's (see [`build_line_starts`]: a lone
    // `\r` ends one too), so their numbers line up with the nodes' spans.
    let blank_lines: std::collections::HashSet<u32> = line_starts
        .iter()
        .enumerate()
        .filter(|&(line, &start)| {
            let end = line_starts.get(line + 1).copied().unwrap_or(input.len());
            input[start..end].trim().is_empty()
        })
        .map(|(line, _)| line as u32)
        .collect();
    let context = CommentContext {
        comments,
        blank_lines: &blank_lines,
        dash_positions,
    };
    let mut state = WalkState {
        cursor: 0,
        prev_line: None,
    };
    for node in nodes.iter_mut() {
        visit_for_comments(node, &context, &mut state, true, Intro::None);
    }
    if state.cursor < comments.len() {
        if let Some(last) = nodes.last_mut() {
            for comment in &comments[state.cursor..] {
                // Route each trailing comment to the deepest block it is indented
                // into, so a comment at the end of a nested final block is owned
                // by that block and re-emits at its indent instead of flattening
                // to column 0 once the document is edited. A comment at the
                // document's own indent stays on the outermost node.
                let target = foot_target(&mut *last, comment.span.column);
                target.comments.foot.push(comment.text.clone());
            }
        }
    }
}

/// The node a trailing comment at `column` belongs to: the deepest block
/// collection reachable by descending through last children whose own column is
/// no greater than the comment's. A comment aligned with a nested block's
/// contents lands on that block; one at the document's indent stays on `node`.
fn foot_target(node: &mut YamlNode, column: u32) -> &mut YamlNode {
    // Descends the last-child spine only, so recursion is bounded by the
    // document's nesting depth (the composer already caps that at `MAX_DEPTH`);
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
}

impl WalkState {
    /// Raise the running "last source line seen" to at least `line`.
    fn bump(&mut self, line: u32) {
        self.prev_line = Some(self.prev_line.map_or(line, |prev| prev.max(line)));
    }
}

/// Flag a block-sequence item that opened on its parent's dash line (`- - 1`),
/// the compact nested form, so the emitter keeps it on that line instead of
/// breaking to the next. `dash_line` is the source line of the parent `-`; a
/// block sequence whose own first `-` shares that line was written compactly.
fn mark_compact_nested_sequence(node: &mut YamlNode, dash_line: u32) {
    if matches!(node.kind, YamlNodeKind::Sequence(_))
        && node.style == NodeStyle::Block
        && node.span.line == dash_line
    {
        node.comments.compact = true;
    }
}

/// Capture the padding between a block sequence `-` and an inline item sharing
/// its line (`-    item`), mirroring the mapping `:` rule. Skipped for a block
/// item, or one carrying an anchor or tag (emitted between the dash and the
/// item), where `node.span.column` would overcount the gap.
fn mark_dash_pad(node: &mut YamlNode, dash_span: Span) {
    let inline = matches!(node.kind, YamlNodeKind::Scalar(..) | YamlNodeKind::Alias(_))
        || node.style == NodeStyle::Flow;
    if inline
        && node.span.line == dash_span.line
        && node.span.column > dash_span.column
        && node.anchor.is_none()
        && node.tag.is_none()
    {
        node.comments.value_pad = node.span.column - dash_span.column - 1;
    }
}

/// Count the blank source lines strictly between `prev` and `block_start`.
fn blanks_between(
    blank_lines: &std::collections::HashSet<u32>,
    prev: u32,
    block_start: u32,
) -> u32 {
    ((prev + 1)..block_start)
        .filter(|line| blank_lines.contains(line))
        .count() as u32
}

/// The read-only source facts the comment walk consults at every node, bundled
/// into one reference. The walk recurses once per level of nesting, so passing
/// three separate references would put their width on the stack a thousand times
/// over on a deeply nested document.
struct CommentContext<'a> {
    /// The document's comments, in source order.
    comments: &'a [Comment],
    /// The source lines that hold no content, for measuring section spacing.
    blank_lines: &'a std::collections::HashSet<u32>,
    /// See [`Composer::dash_positions`].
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
    /// the composer recorded in [`Composer::dash_positions`].
    AfterDash(u32),
}

/// The column just past the introducer when `comment` was written on the
/// introducer's own line, or `None` when it is a standalone line above the node.
fn introducer_gap(intro: Intro, comment: &Comment, context: &CommentContext<'_>) -> Option<u32> {
    let after_intro = match intro {
        Intro::None => return None,
        // The `:` follows the key directly, so the introducer ends one column
        // past the key's exact end.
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
        _ => return None,
    };
    (comment.span.column >= after_intro).then_some(after_intro)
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
fn attach_comment_above(
    node: &mut YamlNode,
    comment: &Comment,
    intro: Intro,
    context: &CommentContext<'_>,
) {
    match introducer_gap(intro, comment, context) {
        Some(after_intro) if node.comments.inline.is_none() => {
            node.comments.inline = Some(comment.text.clone());
            // Alignment padding, measured from just past the `:`/`-`. An anchor
            // or tag is emitted in that gap (`key: &a # note`), so measuring
            // across it would overcount; those fall back to a single space, as
            // the `value_pad` rule does.
            if node.anchor.is_none() && node.tag.is_none() {
                node.comments.inline_spaces = comment.span.column - after_intro;
            }
            node.comments.inline_before_value = true;
        }
        // A standalone line above the node. One reaching here *after* the
        // introducer's own comment was claimed was written below it.
        _ => node.comments.head.push(HeadComment {
            text: comment.text.as_str().into(),
            below_introducer: node.comments.inline_before_value,
        }),
    }
}

/// Walk a single node, recording its leading blank lines, consuming head
/// comments before it, and capturing an inline comment (with its spacing) after
/// it. `is_value` marks nodes that may own a trailing inline comment (mapping
/// values, sequence items, document roots); mapping keys never do. `intro` says
/// what introduced this node, for a comment left on that line.
///
/// Returns the node's [`approximate_end`], so the parent can derive its own end
/// from its children's without walking the subtree a second time.
fn visit_for_comments(
    node: &mut YamlNode,
    context: &CommentContext<'_>,
    state: &mut WalkState,
    is_value: bool,
    intro: Intro,
) -> (u32, u32) {
    // Grow the native stack on demand so reattaching comments over a deeply
    // nested document cannot overflow a small thread stack. See [`crate::stack`].
    crate::stack::guard(|| visit_for_comments_inner(node, context, state, is_value, intro))
}

fn visit_for_comments_inner(
    node: &mut YamlNode,
    context: &CommentContext<'_>,
    state: &mut WalkState,
    is_value: bool,
    intro: Intro,
) -> (u32, u32) {
    let line = node.span.line;
    let column = node.span.column;
    let style = node.style;

    // This node's leading block starts at the first comment above it (its
    // introducer's own comment, or a standalone one) or at the node's own line.
    // Blank source lines between the previous content and that start are
    // preserved so section spacing survives. Measured before the claim below,
    // which advances past the introducer's line: the blank lines above a
    // commented `-` still belong to this entry.
    let block_start = match context.comments.get(state.cursor) {
        Some(comment) if comment.span.line < line => comment.span.line,
        _ => line,
    };
    if let Some(prev) = state.prev_line {
        node.comments.blank_before = blanks_between(context.blank_lines, prev, block_start);
    }

    // The comments above this node's own line: the one written on the line that
    // introduced it trails this entry, the rest are standalone lines above it.
    while let Some(comment) = context.comments.get(state.cursor) {
        if comment.span.line >= line {
            break;
        }
        attach_comment_above(node, comment, intro, context);
        state.bump(comment.span.line);
        state.cursor += 1;
    }
    state.bump(line);

    // Recurse into children in document order, keeping the furthest child end:
    // that is where this collection ends.
    let mut children_end = None;
    match &mut node.kind {
        YamlNodeKind::Mapping(pairs) => {
            for (key, val) in pairs.iter_mut() {
                let key_end = visit_for_comments(key, context, state, false, Intro::None);
                // Padding between the key's `:` and an inline value sharing its
                // line (`example:      true`). The colon sits just past the key,
                // so the gap is the value column minus the key end, less one.
                // Restricted to a plain scalar key (its end column equals its
                // source width, with no quotes or escapes to throw off the math)
                // whose value carries no anchor or tag (those are emitted between
                // the colon and the value, overcounting `val.span.column`).
                let (key_end_line, key_end_col) = key_end;
                let plain_key = matches!(&key.kind, YamlNodeKind::Scalar(_, ScalarStyle::Plain));
                if plain_key
                    && key_end_line == val.span.line
                    && val.span.column > key_end_col
                    && val.anchor.is_none()
                    && val.tag.is_none()
                {
                    val.comments.value_pad = val.span.column - key_end_col - 1;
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
                let val_end = visit_for_comments(val, context, state, true, intro);
                children_end = children_end.max(Some(key_end.max(val_end)));
            }
        }
        YamlNodeKind::Sequence(items) => {
            for item in items.iter_mut() {
                let item_end =
                    visit_for_comments(item, context, state, true, Intro::AfterDash(column));
                children_end = children_end.max(Some(item_end));
            }
        }
        _ => {}
    }
    let end = approximate_end(node, children_end);

    // Advance past this node. A block scalar's approximate end underestimates
    // (its text is folded/chomped), so use the line span of its verbatim source
    // instead; this also covers the trailing blank lines that source includes,
    // so the next node's `blank_before` does not re-count them.
    match &node.comments.raw {
        Some(raw) => state.bump(line + count_line_breaks(raw)),
        None => state.bump(end.0),
    }

    // Inline: a comment trailing this value on its own start line.
    if is_value {
        if let Some(comment) = context.comments.get(state.cursor) {
            if comment.span.line == line && comment.span.column > column {
                // Preserve the gap between the value's end and the `#` so
                // alignment padding survives a re-emit. The value ends on this
                // line for the single-line scalars inline comments attach to;
                // otherwise the gap is left uncaptured (re-emits as one space).
                let (end_line, end_col) = end;
                if end_line == comment.span.line && comment.span.column > end_col {
                    node.comments.inline_spaces = comment.span.column - end_col;
                }
                node.comments.inline = Some(comment.text.clone());
                state.cursor += 1;
            }
        }
    }

    end
}

/// The node's approximate 0-based end position `(line, column)`: the point just
/// past its last character, mirroring PyYAML's `end_mark`. For a scalar this is
/// its start plus the text length (accounting for embedded newlines); for a
/// collection it is `children_end`, the furthest end of any child (the end of
/// the block). Empty collections, aliases, and null nodes report their own
/// start.
///
/// The column is derived from the (post-scan) scalar text, so for a quoted or
/// escaped scalar it approximates the source span rather than landing on the
/// closing quote. The comment walk is calibrated against this basis. The exact
/// source position is [`YamlNode::end_line`] / [`YamlNode::end_column`].
///
/// The caller hands in the children's end instead of this walking them: the
/// comment walk visits every child anyway, so taking their ends from it keeps
/// this O(1) per node, and free of a second, unguarded recursion that a deeply
/// nested document would overflow the stack with.
fn approximate_end(node: &YamlNode, children_end: Option<(u32, u32)>) -> (u32, u32) {
    let start = (node.span.line, node.span.column);
    match &node.kind {
        YamlNodeKind::Scalar(text, _) => {
            let newlines = text.matches('\n').count() as u32;
            if newlines == 0 {
                (start.0, start.1 + text.chars().count() as u32)
            } else {
                let last = text.rsplit('\n').next().unwrap_or("");
                (start.0 + newlines, last.chars().count() as u32)
            }
        }
        YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_) => children_end.unwrap_or(start),
        _ => start,
    }
}

/// The byte offset at which each source line begins, for turning a byte offset
/// into an `(line, column)` pair. Line breaks are counted exactly as the scanner's
/// reader counts them: `\r\n` and `\r` are single breaks, and a leading BOM is not
/// content, so line 0 begins just after it (matching `column == 0` at the first
/// real character).
fn build_line_starts(input: &str) -> Vec<usize> {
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
                starts.push(i + 1);
                i += 1;
            }
            b'\r' => {
                // `\r\n` is one break; the next line starts past both bytes.
                if bytes.get(i + 1) == Some(&b'\n') {
                    starts.push(i + 2);
                    i += 2;
                } else {
                    starts.push(i + 1);
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    starts
}

struct Composer<'input> {
    /// The original source, so a block scalar's verbatim slice can be captured
    /// for round-trip replay.
    input: &'input str,
    /// Byte offset of the start of each source line, so a node's exact
    /// `end_offset` can be turned into an `(end_line, end_column)` pair. Built
    /// once from `input`; see [`build_line_starts`].
    line_starts: Vec<usize>,
    pos: usize,
    pending_tag: Option<String>,
    pending_anchor: Option<String>,
    pending_comments: Vec<String>,
    depth: usize,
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
    /// The decoder's data rules, for a load that hands the documents over as
    /// data. `None` for a round-trip document, which keeps aliases and complex
    /// keys as written.
    data: Option<DataReading>,
}

/// An empty document whose end is not known yet: it runs until the next
/// document starts, which the stream loop only learns later.
struct PendingEmptyDocument {
    start: usize,
    has_directives: bool,
    explicit_end: bool,
}

impl<'input> Composer<'input> {
    fn new(input: &'input str) -> Self {
        Self {
            input,
            line_starts: build_line_starts(input),
            pos: 0,
            pending_tag: None,
            pending_anchor: None,
            pending_comments: Vec::new(),
            depth: 0,
            anchors_seen: HashSet::new(),
            tag_handles: TagHandles::new(),
            dash_positions: HashSet::new(),
            document_starts: Vec::new(),
            empty_document_ranges: Vec::new(),
            rootless_empty_documents: Vec::new(),
            data: None,
        }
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
        node.empty_documents = Some(Box::new(EmptyDocuments {
            before,
            after: Vec::new(),
        }));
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
    fn end_position(&self, offset: usize) -> (u32, u32) {
        // The line is the one whose start is the greatest offset not exceeding
        // `offset`; binary_search lands on it directly (exact hit = line start,
        // column 0) or just past it (take the preceding line).
        let line = match self.line_starts.binary_search(&offset) {
            Ok(line) => line,
            Err(next) => next.saturating_sub(1),
        };
        let line_start = self.line_starts[line].min(offset);
        let column = self.input[line_start..offset].chars().count();
        (line as u32, column as u32)
    }

    /// Start a new document: anchors do not cross a document boundary, so a
    /// `*alias` cannot reach an `&anchor` from an earlier one.
    fn start_document(&mut self) {
        self.anchors_seen.clear();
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

    fn compose_stream(
        &mut self,
        events: &[Event],
        keep_empty: bool,
    ) -> Result<Vec<YamlNode>, DecodeError> {
        let mut documents = Vec::new();
        // Directives (`%YAML`/`%TAG`) appear before the `---` of the document
        // they introduce; collect them until that document's node exists, then
        // hand them over so re-emission can replay them.
        let mut pending_directives: Vec<String> = Vec::new();
        let mut directive_start = None;
        // The `%TAG` handles of the pending directives, for the document they
        // introduce.
        let mut pending_tag_handles = TagHandles::new();
        // Empty documents that are not kept as null nodes, since the last root.
        // The next root carries them, or the last root when they end the stream.
        let mut empty_run: Vec<PendingEmptyDocument> = Vec::new();

        while self.pos < events.len() {
            match &events[self.pos].kind {
                EventKind::StreamStart | EventKind::StreamEnd => {
                    self.pos += 1;
                }
                EventKind::DocumentStart => {
                    let marker_span = events[self.pos].span;
                    let document_start = directive_start.take().unwrap_or(marker_span.offset);
                    self.pos += 1;
                    // Anchors are document-scoped: a `*alias` cannot reach an
                    // `&anchor` from an earlier document. So are `%TAG` handles.
                    self.start_document();
                    self.tag_handles = std::mem::take(&mut pending_tag_handles);
                    let root = self.compose_node(events, false)?;
                    validate::expect_document_boundary(events, self.pos)?;
                    if let Some(mut node) = root {
                        // An explicit `---` produces this event; record it so the
                        // marker is preserved on re-emission.
                        node.explicit_start = true;
                        node.directives = std::mem::take(&mut pending_directives);
                        self.attach_empty_run(&mut node, &mut empty_run, document_start);
                        self.document_starts.push(if documents.is_empty() {
                            0
                        } else {
                            document_start
                        });
                        documents.push(node);
                    } else if keep_empty {
                        // A lone/trailing `---` with no body is still a document
                        // (a null one) when the caller counts documents.
                        let mut node = YamlNode::new(YamlNodeKind::Null, marker_span);
                        node.explicit_start = true;
                        node.directives = std::mem::take(&mut pending_directives);
                        self.document_starts.push(if documents.is_empty() {
                            0
                        } else {
                            document_start
                        });
                        documents.push(node);
                    } else {
                        // Without a node of its own, an empty document is kept as
                        // its verbatim text for a neighbouring root to carry. The
                        // first document of the stream also owns whatever comes
                        // before its `---`, up to a byte order mark (the emitter
                        // writes that mark itself).
                        let start = if documents.is_empty() && empty_run.is_empty() {
                            if self.input.starts_with('\u{FEFF}') {
                                '\u{FEFF}'.len_utf8()
                            } else {
                                0
                            }
                        } else {
                            document_start
                        };
                        empty_run.push(PendingEmptyDocument {
                            start,
                            has_directives: !pending_directives.is_empty(),
                            explicit_end: self.pos < events.len()
                                && matches!(events[self.pos].kind, EventKind::DocumentEnd),
                        });
                        // Its directives are replayed with its text; clear them
                        // so the next document does not replay them as well.
                        pending_directives.clear();
                    }
                    if self.pos < events.len()
                        && matches!(events[self.pos].kind, EventKind::DocumentEnd)
                    {
                        self.pos += 1;
                    }
                }
                EventKind::Directive(_) => {
                    // The whole run at once: it is checked as one, and ends at
                    // the `---` of the document it introduces.
                    let run = validate::directive_run(events, self.pos)?;
                    directive_start = Some(events[self.pos].span.offset);
                    pending_directives.extend(events[self.pos..run.end].iter().filter_map(
                        |event| match &event.kind {
                            EventKind::Directive(text) => Some(text.clone()),
                            _ => None,
                        },
                    ));
                    pending_tag_handles = run.tag_handles;
                    self.pos = run.end;
                }
                // A further `...` after an empty document still closes it.
                EventKind::DocumentEnd if !empty_run.is_empty() => {
                    if let Some(last) = empty_run.last_mut() {
                        last.explicit_end = true;
                    }
                    self.pos += 1;
                }
                _ => {
                    // A directive run always ends at a `---`, so a document
                    // without one has no directives and starts at its first
                    // event.
                    let start_pos = self.pos;
                    let document_start = events[self.pos].span.offset;
                    // It still starts fresh: its anchors and `%TAG` handles must
                    // not leak from a previous document.
                    self.start_document();
                    self.tag_handles.clear();
                    if let Some(mut node) = self.compose_node(events, false)? {
                        validate::expect_document_boundary(events, self.pos)?;
                        // A root without a `---` starts at its first event, which
                        // can sit past the line's indentation, an anchor or tag,
                        // or a key (`  &a key: v`). The root re-emits that whole
                        // line itself, so the empty documents before it end at
                        // the start of the line.
                        let line_start = line_start_of(self.input, document_start);
                        self.attach_empty_run(&mut node, &mut empty_run, line_start);
                        self.document_starts.push(if documents.is_empty() {
                            0
                        } else {
                            document_start
                        });
                        documents.push(node);
                    }
                    // Force progress past a stray terminator so the stream loop
                    // always terminates.
                    if self.pos <= start_pos {
                        self.pos += 1;
                    }
                }
            }
        }

        // Empty documents that end the stream go to the last root. A stream of
        // nothing but empty documents has no root to carry them, so the stream
        // keeps them itself.
        if !empty_run.is_empty() {
            let run = self.finish_empty_run(&mut empty_run, self.input.len());
            match documents.last_mut() {
                Some(last) => {
                    last.empty_documents
                        .get_or_insert_with(Default::default)
                        .after = run;
                }
                None => self.rootless_empty_documents = run,
            }
        }

        Ok(documents)
    }

    /// Compose one node. `allow_indentless_seq` is set only in a mapping-value
    /// position, where a block sequence may sit at the key's own indent with no
    /// `SequenceStart` of its own (`k:\n- a`). Elsewhere (a sequence entry, a
    /// key, the root) a bare `SequenceEntry` belongs to an enclosing sequence, so
    /// a tagged empty entry (`- !!str` before a sibling `-`) is an empty scalar,
    /// not a nested sequence. Mirrors the fast decoder's `decode_node`.
    fn compose_node(
        &mut self,
        events: &[Event],
        allow_indentless_seq: bool,
    ) -> Result<Option<YamlNode>, DecodeError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            let span = events.get(self.pos).map(|e| e.span).unwrap_or_default();
            self.depth -= 1;
            return Err(validate::nesting_too_deep(span).into());
        }
        // Grow the native stack if it is running low, so deeply nested input
        // (bounded above by `MAX_DEPTH`) cannot overflow a small thread stack
        // before the cap fires. See [`crate::stack`].
        let result = crate::stack::guard(|| self.compose_node_inner(events, allow_indentless_seq));
        self.depth -= 1;
        result
    }

    fn compose_node_inner(
        &mut self,
        events: &[Event],
        allow_indentless_seq: bool,
    ) -> Result<Option<YamlNode>, DecodeError> {
        if self.pos >= events.len() {
            return Ok(None);
        }

        // Consume annotations
        loop {
            if self.pos >= events.len() {
                return Ok(None);
            }
            match &events[self.pos].kind {
                EventKind::Tag(tag) => {
                    validate::check_tag_handle(tag, &self.tag_handles, events[self.pos].span)?;
                    self.pending_tag = Some(tag.clone());
                    self.pos += 1;
                }
                EventKind::Anchor(name) => {
                    // A node can carry only one anchor; a second with no
                    // intervening node (`&a\n&b value`) is invalid.
                    if self.pending_anchor.is_some() {
                        return Err(validate::two_anchors(events[self.pos].span).into());
                    }
                    self.pending_anchor = Some(name.clone());
                    self.pos += 1;
                }
                _ => break,
            }
        }

        if self.pos >= events.len() {
            return Ok(None);
        }

        let event = &events[self.pos];
        let span = event.span;
        let event_end = event.end_offset;
        let tag = self.pending_tag.take();
        let anchor = self.pending_anchor.take();
        let comments = Comments {
            head: std::mem::take(&mut self.pending_comments)
                .into_iter()
                .map(HeadComment::above)
                .collect(),
            ..Comments::default()
        };

        let mut node = match &event.kind {
            EventKind::Scalar(value, style) => {
                self.pos += 1;
                // The round-trip AST owns its scalar text (the document outlives
                // the borrowed input), so materialize the borrowed `Cow` here.
                YamlNode::new(YamlNodeKind::Scalar(value.to_string(), *style), span)
            }

            EventKind::MappingStart { flow, .. } => {
                self.pos += 1;
                let style = if *flow {
                    NodeStyle::Flow
                } else {
                    NodeStyle::Block
                };
                let pairs = self.compose_mapping(events, *flow)?;
                YamlNode::new(YamlNodeKind::Mapping(pairs), span).with_style(style)
            }

            EventKind::SequenceStart { flow, .. } => {
                self.pos += 1;
                let style = if *flow {
                    NodeStyle::Flow
                } else {
                    NodeStyle::Block
                };
                let items = self.compose_sequence(events, *flow)?;
                YamlNode::new(YamlNodeKind::Sequence(items), span).with_style(style)
            }

            EventKind::Alias(name) => {
                // An alias is a bare reference: it cannot carry its own anchor or
                // tag (`&b *a` / `!t *a` are invalid), and it must name an anchor
                // already defined in this document (an unknown or forward
                // reference is an error, not a silent null). Mirrors the fast
                // decoder and PyYAML.
                if anchor.is_some() || tag.is_some() {
                    return Err(validate::alias_with_properties(span).into());
                }
                if !self.anchors_seen.contains(name) {
                    return Err(ScanError::new(format!("unknown alias: *{name}"), span).into());
                }
                if let Some(data) = &mut self.data {
                    data.read_alias(name, span)?;
                }
                self.pos += 1;
                YamlNode::new(YamlNodeKind::Alias(name.clone()), span)
            }

            EventKind::SequenceEntry if allow_indentless_seq => {
                let items = self.compose_block_sequence(events)?;
                YamlNode::new(YamlNodeKind::Sequence(items), span)
            }

            // Terminators: return without consuming so the enclosing collection
            // loop can observe them. A bare `Key` means an empty value followed
            // by a sibling key (a nested mapping is always preceded by
            // `MappingStart`), so it is a null value, not a new mapping. A bare
            // `SequenceEntry` reaches here only outside a mapping-value position
            // (the guarded arm above), where it is a sibling of an enclosing
            // sequence: this node is empty, so leave the marker for that loop.
            // A `FlowEntry` (the `,` in `[a: , b]` or `[&a , b]`) likewise ends
            // an empty node; skipping it would make the next entry its value.
            EventKind::SequenceEntry
            | EventKind::FlowEntry
            | EventKind::Key { .. }
            | EventKind::StreamEnd
            | EventKind::DocumentEnd
            | EventKind::DocumentStart
            | EventKind::BlockEnd
            | EventKind::MappingEnd
            | EventKind::SequenceEnd
            | EventKind::Value => {
                // A tag or anchor with no following node still yields a node, so
                // the property is not silently dropped: `key: !include` with no
                // argument becomes a tagged null the include resolver rejects,
                // and `key: &a` an anchored null. Without a pending property
                // there is genuinely no node, so the terminator is left for the
                // enclosing collection to observe.
                if tag.is_none() && anchor.is_none() {
                    return Ok(None);
                }
                YamlNode::new(YamlNodeKind::Null, span)
            }

            _ => {
                self.pos += 1;
                return self.compose_node(events, allow_indentless_seq);
            }
        };

        // Record this node's anchor only now, after its children are composed, so
        // a self-referential alias (`&a [*a]`) is still an unknown reference when
        // the inner `*a` is reached, matching the fast decoder.
        if let Some(name) = &anchor {
            self.anchors_seen.insert(name.clone());
        }
        node.anchor = anchor;
        node.tag = tag.map(|tag| NodeTag::resolving(tag, &self.tag_handles));
        node.comments = comments;
        // The data rules measure the node with its tag, so record it after.
        if let (Some(name), Some(data)) = (&node.anchor, &mut self.data) {
            data.define_anchor(name, &node);
        }

        // Record the node's exact source end. A scalar event carries its own end;
        // a collection spans to the furthest end of any child (matching the
        // line/column basis of [`approximate_end`]); everything else is
        // zero-width.
        node.end_offset = match &node.kind {
            YamlNodeKind::Scalar(..) => event_end,
            YamlNodeKind::Mapping(pairs) => pairs
                .iter()
                .flat_map(|(k, v)| [k.end_offset, v.end_offset])
                .max()
                .unwrap_or(span.offset),
            YamlNodeKind::Sequence(items) => items
                .iter()
                .map(|child| child.end_offset)
                .max()
                .unwrap_or(span.offset),
            _ => span.offset,
        };

        // Exact end line/column, derived from the exact end byte offset. Unlike
        // `approximate_end`, this is correct for quoted and escaped scalars (it
        // lands past the closing quote, not at the unescaped value's length).
        //
        // An alias ends where it starts, a position the scanner already placed.
        // Taking that position skips counting the line from its start, which on
        // one long line of aliases (an alias bomb written as one flow sequence)
        // would cost the line's length per alias.
        // `aliases_end_where_the_line_count_puts_them` holds the two alike.
        let (end_line, end_column) = if matches!(node.kind, YamlNodeKind::Alias(_)) {
            (span.line, span.column)
        } else {
            self.end_position(node.end_offset)
        };
        node.end_line = end_line;
        node.end_column = end_column;

        // A block scalar cannot be reconstructed (folding a `>` discards the
        // original line breaks), so keep its verbatim source for the emitter to
        // replay.
        if let YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded) = &node.kind {
            if event_end > span.offset {
                node.comments.raw = self.input.get(span.offset..event_end).map(|raw| {
                    without_next_line_indent(raw, event_end < self.input.len()).to_owned()
                });
            }
        }

        // A plain or quoted scalar written across several lines loses those line
        // breaks once folded into its value, so keep its source too. The emitter
        // replays it where the layout around it still holds it; single-line
        // scalars rebuild exactly from their value and need no copy.
        if let YamlNodeKind::Scalar(
            _,
            ScalarStyle::Plain | ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted,
        ) = &node.kind
        {
            node.comments.raw = self
                .input
                .get(span.offset..event_end)
                .filter(|raw| raw.contains(['\n', '\r']))
                .map(str::to_owned);
        }

        Ok(Some(node))
    }

    fn compose_mapping(
        &mut self,
        events: &[Event],
        flow: bool,
    ) -> Result<Vec<(YamlNode, YamlNode)>, DecodeError> {
        let mut pairs = Vec::new();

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
                    let explicit = *explicit;
                    let key_span = events[self.pos].span;
                    self.pos += 1;
                    // An explicit `?` key's sequence may sit at the `?`'s own
                    // indent, as a mapping value's may (test-suite case 6PBE).
                    let mut key = self
                        .compose_node(events, explicit)?
                        .unwrap_or_else(|| YamlNode::new(YamlNodeKind::Null, Span::default()));
                    // Remember an author-written `?` so re-emission after an edit
                    // keeps the explicit-key form instead of collapsing it.
                    key.explicit_key = explicit;

                    // Only a `:` introduces a value. Without one the value is
                    // null (`? a` alone), and whatever follows is the next
                    // entry, checked as such, not this key's value.
                    let val = if self.pos < events.len()
                        && matches!(events[self.pos].kind, EventKind::Value)
                    {
                        self.pos += 1;
                        self.compose_node(events, true)?
                            .unwrap_or_else(|| YamlNode::new(YamlNodeKind::Null, Span::default()))
                    } else {
                        YamlNode::new(YamlNodeKind::Null, Span::default())
                    };
                    self.check_key(&key, key_span)?;
                    pairs.push((key, val));
                }
                EventKind::StreamEnd | EventKind::DocumentEnd | EventKind::DocumentStart => {
                    break;
                }
                _ => {
                    let start_pos = self.pos;
                    let key_span = events[self.pos].span;
                    // In a block mapping, an entry without a `Key` marker can
                    // only be an empty key (`: value`); anything else lacks its
                    // `:`. The same shared check as the fast decoder, so both
                    // paths agree on what is valid. A flow mapping allows a key
                    // alone (`{a, b}`).
                    if !flow {
                        crate::parser::check_unkeyed_block_entry(events, self.pos)?;
                    }
                    let key = match self.compose_node(events, false)? {
                        Some(node) => node,
                        // An implicit key with no node of its own (`: value`) has
                        // no source text to point at. Place it at the `:` that
                        // introduces the pair, so its position - and the
                        // introducer a trailing comment is measured against - is
                        // the real one rather than the start of the document.
                        None => {
                            let span = events
                                .get(self.pos)
                                .filter(|event| matches!(event.kind, EventKind::Value))
                                .map_or_else(Span::default, |event| event.span);
                            YamlNode::new(YamlNodeKind::Null, span)
                        }
                    };
                    let has_value = self.pos < events.len()
                        && matches!(events[self.pos].kind, EventKind::Value);
                    if has_value {
                        self.pos += 1;
                    }
                    // A flow-mapping entry with a key but no `:` (`{a, b}`) has a
                    // null value; composing one here would wrongly absorb the next
                    // entry as this key's value.
                    let val = if has_value {
                        self.compose_node(events, true)?
                            .unwrap_or_else(|| YamlNode::new(YamlNodeKind::Null, Span::default()))
                    } else {
                        YamlNode::new(YamlNodeKind::Null, Span::default())
                    };
                    self.check_key(&key, key_span)?;
                    pairs.push((key, val));
                    // Guard against a stuck cursor (e.g. trailing terminators).
                    if self.pos <= start_pos {
                        break;
                    }
                }
            }
        }

        Ok(pairs)
    }

    fn compose_sequence(
        &mut self,
        events: &[Event],
        flow: bool,
    ) -> Result<Vec<YamlNode>, DecodeError> {
        let mut items = Vec::new();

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
                    let dash_span = events[self.pos].span;
                    // Only a block `-` entry can be empty-as-null; a flow `,`
                    // keeps the flow-pair-aware item path.
                    let block = matches!(events[self.pos].kind, EventKind::SequenceEntry);
                    self.pos += 1;
                    let item = if block {
                        self.compose_block_entry(events, dash_span)?
                    } else {
                        self.compose_sequence_item(events, flow)?
                    };
                    if let Some(mut node) = item {
                        mark_compact_nested_sequence(&mut node, dash_span.line);
                        if block {
                            mark_dash_pad(&mut node, dash_span);
                            self.record_detached_dash(&node, dash_span);
                        }
                        items.push(node);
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
                    let start_pos = self.pos;
                    if let Some(node) = self.compose_sequence_item(events, flow)? {
                        items.push(node);
                    } else {
                        break;
                    }
                    if self.pos <= start_pos {
                        break;
                    }
                }
            }
        }

        Ok(items)
    }

    /// Compose one sequence element, preserving the flow single-pair mapping form.
    /// In a flow sequence `a: b` is a one-entry mapping (`[a: b]` is `[{a: b}]`):
    /// a `Key` marker, or a `:` following a bare node, introduces the pair, which
    /// is wrapped in a single-element flow mapping so the structure survives the
    /// round-trip (mirrors the fast path's `decode_sequence_item`).
    fn compose_sequence_item(
        &mut self,
        events: &[Event],
        flow: bool,
    ) -> Result<Option<YamlNode>, DecodeError> {
        let null = |span| YamlNode::new(YamlNodeKind::Null, span);

        // An explicit `Key` marker (`[a: b]`, `[? a : b]`) opens a single-pair
        // mapping element.
        if let Some(EventKind::Key { explicit }) =
            (self.pos < events.len() && flow).then(|| &events[self.pos].kind)
        {
            let explicit = *explicit;
            let pair_span = events[self.pos].span;
            self.pos += 1;
            let mut key = self
                .compose_node(events, false)?
                .unwrap_or_else(|| null(pair_span));
            key.explicit_key = explicit;
            if self.pos < events.len() && matches!(events[self.pos].kind, EventKind::Value) {
                self.pos += 1;
            }
            let val = self
                .compose_node(events, false)?
                .unwrap_or_else(|| null(pair_span));
            self.check_key(&key, pair_span)?;
            return Ok(Some(
                YamlNode::new(YamlNodeKind::Mapping(vec![(key, val)]), pair_span)
                    .with_style(NodeStyle::Flow),
            ));
        }

        // An implicit single-pair mapping with an empty key (`[: v]`): a `:` with
        // no preceding node opens the pair, so the key is null (mirrors the fast
        // path's empty-key handling in `decode_sequence_item`).
        if flow && self.pos < events.len() && matches!(events[self.pos].kind, EventKind::Value) {
            let pair_span = events[self.pos].span;
            self.pos += 1;
            let val = self
                .compose_node(events, false)?
                .unwrap_or_else(|| null(pair_span));
            return Ok(Some(
                YamlNode::new(
                    YamlNodeKind::Mapping(vec![(null(pair_span), val)]),
                    pair_span,
                )
                .with_style(NodeStyle::Flow),
            ));
        }

        // The decoder reports a complex key here at the key's first event, which
        // is its anchor or tag when it has one, not the node itself.
        let key_span = events.get(self.pos).map(|e| e.span).unwrap_or_default();
        let Some(key) = self.compose_node(events, false)? else {
            return Ok(None);
        };
        // An implicit single-pair mapping with no `Key` marker (`[&c c: d]`): a
        // `:` follows the composed node.
        if flow && self.pos < events.len() && matches!(events[self.pos].kind, EventKind::Value) {
            let pair_span = key.span;
            self.pos += 1;
            let val = self
                .compose_node(events, false)?
                .unwrap_or_else(|| null(pair_span));
            self.check_key(&key, key_span)?;
            return Ok(Some(
                YamlNode::new(YamlNodeKind::Mapping(vec![(key, val)]), pair_span)
                    .with_style(NodeStyle::Flow),
            ));
        }
        Ok(Some(key))
    }

    /// Compose the value of a block sequence entry whose `-` was just consumed.
    /// An empty entry (the next event is a sibling `-`, a terminator, or a sibling
    /// mapping key) is a null node, mirroring the fast decoder's
    /// `decode_block_sequence`. Returning here keeps
    /// [`compose_node`](Self::compose_node) from absorbing the sibling `-` as a
    /// nested sequence, so `-\n-\n-` stays three nulls, not `[[[]]]`. `Key`
    /// covers the indentless case: an empty entry whose sibling mapping key sits
    /// at the sequence's own column dedents straight to a `Key` with no
    /// `BlockEnd` (the sequence shares the mapping's level), e.g. `9:\n-\nq:`.
    /// `Value` is the same case with an empty sibling key: the scanner gives an
    /// empty implicit key no `Key` token, so `k:\n-\n: v` dedents straight to the
    /// `:`. A non-empty `- key: val` or `- : val` entry opens with
    /// `MappingStart`, never a bare `Key` or `Value`, so this never drops real
    /// content.
    fn compose_block_entry(
        &mut self,
        events: &[Event],
        dash_span: Span,
    ) -> Result<Option<YamlNode>, DecodeError> {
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
            return Ok(Some(YamlNode::new(YamlNodeKind::Null, dash_span)));
        }
        self.compose_node(events, false)
    }

    fn compose_block_sequence(&mut self, events: &[Event]) -> Result<Vec<YamlNode>, DecodeError> {
        let mut items = Vec::new();

        loop {
            if self.pos >= events.len() {
                break;
            }
            match &events[self.pos].kind {
                EventKind::SequenceEntry => {
                    let dash_span = events[self.pos].span;
                    self.pos += 1;
                    if let Some(mut node) = self.compose_block_entry(events, dash_span)? {
                        mark_compact_nested_sequence(&mut node, dash_span.line);
                        mark_dash_pad(&mut node, dash_span);
                        self.record_detached_dash(&node, dash_span);
                        items.push(node);
                    }
                }
                EventKind::BlockEnd => {
                    // An implicit block sequence shares its parent mapping's
                    // indent level (see the fast decoder's `decode_block_sequence`
                    // for the full rationale), so the `BlockEnd` belongs to that
                    // mapping: break without consuming it.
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

        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::{compose, Composer};
    use crate::resolver::Schema;
    use crate::roundtrip::ast::{NodeStyle, YamlNode, YamlNodeKind};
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
    fn aliases_end_where_the_line_count_puts_them() {
        // An alias takes its end from the position the scanner gave it, not
        // from counting its line (see `compose_node`). The two must agree on
        // every line layout: after a byte order mark, after `\r\n` and `\r`
        // breaks, past multibyte characters and tabs, in flow and block.
        for input in [
            "a: &a 1\nb: *a\n",
            "\u{feff}a: &a 1\nb: [*a, *a]\n",
            "a: &a 1\r\nb: *a\r\nc: {k: *a}\r\n",
            "a: &a 1\rb: *a\r",
            "é: &a ü\nß: [x, \"✓\", *a]\n",
            "a: &a 1\nb:\t*a\n",
            "- &a [1, 2]\n- - *a\n  - *a\n",
            "a: &a 1\n? *a\n: *a\n",
        ] {
            let roots = compose(input).expect("valid YAML");
            let composer = Composer::new(input);

            let mut found = Vec::new();
            for root in &roots {
                aliases(root, &mut found);
            }
            assert!(!found.is_empty(), "{input:?} holds aliases");

            for alias in found {
                assert_eq!(
                    (alias.end_line, alias.end_column),
                    composer.end_position(alias.span.offset),
                    "{input:?} at offset {}",
                    alias.span.offset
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
        let out = crate::roundtrip::emit::emit_roundtrip_with(&r, crate::encode::NullStyle::Null);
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

        let out = crate::roundtrip::emit::emit_roundtrip_with(&r, crate::encode::NullStyle::Null);
        assert_eq!(out, src.as_bytes(), "re-emits byte-for-byte");
    }

    #[test]
    fn leading_bom_is_skipped_and_recorded() {
        // The BOM is not content: the first key must be `name`, not `\u{feff}name`.
        let r = root("\u{feff}name: value\n");
        assert!(r.leading_bom);
        assert!(matches!(&get(&r, "name").kind, YamlNodeKind::Scalar(s, _) if s == "value"));

        // And it round-trips byte-for-byte (the emitter restores the mark).
        let src = "\u{feff}name: value\n";
        let out =
            crate::roundtrip::emit::emit_roundtrip_with(&root(src), crate::encode::NullStyle::Null);
        assert_eq!(out, src.as_bytes());

        // No BOM means no flag and no emitted mark.
        let plain = root("name: value\n");
        assert!(!plain.leading_bom);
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
        let head_seen = r.comments.head.iter().chain(&k.comments.head);
        assert!(head_seen.into_iter().any(|c| c.text.contains("leading")));
        assert_eq!(v.comments.inline.as_deref(), Some("trailing"));
    }

    #[test]
    fn key_line_comment_belongs_to_a_block_value() {
        // `key: # note` trails the entry, so it is the value's inline comment
        // even though the value itself starts on the next line. Filing it as a
        // head comment would hide it from `.comment` and, for a collection,
        // hand it to the first child.
        let r = root("key: # note\n  a: 1\n");
        let v = get(&r, "key");
        assert_eq!(v.comments.inline.as_deref(), Some("note"));
        assert!(v.comments.inline_before_value);
        assert!(v.comments.head.is_empty());
    }

    #[test]
    fn dash_line_comment_belongs_to_the_item() {
        let r = root("- # note\n  a: 1\n");
        let YamlNodeKind::Sequence(items) = &r.kind else {
            panic!("expected a sequence");
        };
        assert_eq!(items[0].comments.inline.as_deref(), Some("note"));
        assert!(items[0].comments.inline_before_value);
    }

    #[test]
    fn standalone_comment_above_a_value_stays_a_head_comment() {
        // Only the introducer's own line counts: a comment on a line of its own
        // still belongs above the value it precedes.
        let r = root("key:\n  # note\n  a: 1\n");
        let v = get(&r, "key");
        assert!(v.comments.inline.is_none());
        assert_eq!(v.comments.head[0].text.as_ref(), "note");
    }

    #[test]
    fn captures_anchor_and_alias() {
        let r = root("base: &a 1\nuse: *a\n");
        assert_eq!(get(&r, "base").anchor.as_deref(), Some("a"));
        assert!(matches!(&get(&r, "use").kind, YamlNodeKind::Alias(name) if name == "a"));
    }

    #[test]
    fn captures_tags() {
        let r = root("v: !mytag 5\n");
        assert_eq!(get(&r, "v").tag.as_deref(), Some("!mytag"));
    }

    #[test]
    fn records_explicit_document_start() {
        assert!(root("---\na: 1\n").explicit_start);
        assert!(!root("a: 1\n").explicit_start);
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

        node.empty_documents
            .as_deref()
            .map_or_else(Default::default, |empty| {
                (texts(&empty.before), texts(&empty.after))
            })
    }

    #[test]
    fn empty_documents_ride_on_the_next_root() {
        let nodes = compose("a: 1\n---\n# one\n---\n# two\n---\nb: 2\n").unwrap();
        assert_eq!(nodes.len(), 2);
        assert!(nodes[0].empty_documents.is_none());
        assert_eq!(
            empty_texts(&nodes[1]),
            (vec!["---\n# one\n", "---\n# two\n"], vec![])
        );
    }

    #[test]
    fn empty_documents_ending_the_stream_ride_on_the_last_root() {
        let nodes = compose("a: 1\n--- # note\n...\n").unwrap();
        assert_eq!(empty_texts(&nodes[0]), (vec![], vec!["--- # note\n...\n"]));
        let after = &nodes[0].empty_documents.as_deref().unwrap().after[0];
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
        assert!(nodes[0].empty_documents.as_deref().unwrap().before[0].has_directives);
        assert!(nodes[0].leading_bom);
        assert!(nodes[0].directives.is_empty());
    }

    #[test]
    fn comments_of_an_empty_document_stay_out_of_its_neighbours() {
        let nodes = compose("---\n# above\n---\na: 1\n--- # below\n").unwrap();
        assert_eq!(nodes.len(), 1);
        let a = get(&nodes[0], "a");
        assert!(nodes[0].comments.head.is_empty() && a.comments.head.is_empty());
        assert!(nodes[0].comments.foot.is_empty() && a.comments.foot.is_empty());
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
        assert_eq!(nodes[0].comments.head.len(), 0);
        assert_eq!(get(&nodes[0], "k").comments.inline.as_deref(), Some("b"));
        assert_eq!(get(&nodes[1], "m").comments.inline.as_deref(), Some("c"));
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
        let rejected = super::check_duplicate_keys(&nodes, schema, false).is_err();
        let warned = !super::collect_duplicate_keys(&nodes, schema, false).is_empty();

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
            "[1, 2]: a\n[1, 2.0]: b\n",
            "{a: 1}: x\n{a: true}: y\n",
            "[[1], {k: [2]}]: a\n[[1], {k: [2]}]: b\n",
            "!t [1]: a\n!t [1.0]: b\n",
            "? !t {a: [1]}\n: x\n? !t {a: [1]}\n: y\n",
            "&x 1: a\n*x : b\n*x : c\n",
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
            "!t 1: a\n1: b\n",
            "!t 1: a\n!u 1: b\n",
            "!a:s b: 1\n!a s:b: 2\n",
            "[1, 2]: a\n[2, 1]: b\n",
            "[1]: a\n{1: null}: b\n",
            "[]: a\n{}: b\n",
            "{a: 1, b: 2}: x\n{b: 2, a: 1}: y\n",
            "[a, b]: 1\n['a, b']: 2\n",
            "!t [1]: a\n!u [1]: b\n",
            "!t [1]: a\n[1]: b\n",
            // An alias key is compared by the anchor it names, not by the
            // node it stands for.
            "&x [1, 2]: a\n*x : b\n",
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

        let error = super::check_duplicate_keys(&nodes, Schema::Yaml12, true).expect_err("repeats");
        assert_eq!(
            error.message,
            "duplicate mapping key: 2001-12-15T02:59:43+00:00"
        );
        assert_eq!(
            super::collect_duplicate_keys(&nodes, Schema::Yaml12, true).len(),
            1
        );

        // Off, the two are distinct strings, and a quoted one never resolves.
        assert!(!repeats_a_key(input, Schema::Yaml12));
        let quoted = "'2001-12-15 02:59:43Z': 1\n2001-12-15T02:59:43+00:00: 2\n";
        let nodes = compose(quoted).expect("valid YAML");
        assert!(super::check_duplicate_keys(&nodes, Schema::Yaml12, true).is_ok());
    }

    #[test]
    fn a_repeated_collection_key_reports_where_it_repeats() {
        let input = "? [1, {a: 1}]\n: x\n? [1.0, {a: true}]\n: y\n";
        let nodes = compose(input).expect("valid YAML");

        let error =
            super::check_duplicate_keys(&nodes, Schema::Yaml12, false).expect_err("repeats");
        assert_eq!(error.message, "duplicate mapping key: [1.0, {a: true}]");
        assert_eq!((error.span.line, error.span.column), (2, 2));

        let warnings = super::collect_duplicate_keys(&nodes, Schema::Yaml12, false);
        assert_eq!(
            warnings,
            ["duplicate mapping key '[1.0, {a: true}]' at line 3, column 3; keeping the last value"]
        );
    }

    /// The comment walk takes each collection's end from its children as it
    /// visits them, instead of walking every subtree again: a document near
    /// the nesting cap composes on a small thread stack, and the spacing
    /// before an inline comment still comes out of those ends.
    #[test]
    fn a_deep_commented_document_composes_on_a_small_stack() {
        let depth = 990;
        let mut source: String = (0..depth)
            .map(|level| format!("{}k:   # level {level}\n", " ".repeat(level)))
            .collect();
        source.push_str(&" ".repeat(depth));
        source.push_str("v  # leaf\n");

        let leaf_spaces = std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                let roots = compose(&source).expect("valid YAML");
                let mut node = &roots[0];
                while let YamlNodeKind::Mapping(pairs) = &node.kind {
                    node = &pairs[0].1;
                }
                node.comments.inline_spaces
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(leaf_spaces, 2);
    }
}
