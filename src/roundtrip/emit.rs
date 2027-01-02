//! Round-trip emitter: serializes a rich [`YamlNode`] AST back to YAML bytes,
//! preserving comments, scalar styles, anchors, tags, and block/flow layout.
//!
//! The emitter mirrors the structure of the fast-path encoder but additionally
//! threads comments through every node. Head comments are emitted on their own
//! lines above a node, inline comments trail a value on the same line, and foot
//! comments follow a node after a blank line.

use std::borrow::Cow;
use std::path::PathBuf;

use super::ast::{
    BehindMarker, BlankRun, Comments, CommentsView, DirectoryChange, DirectoryForm,
    DirectoryMember, DocumentEnd, DocumentLayout, DocumentText, EmptyDocument, FlowGap,
    FootComment, HeadComment, IncludeSource, IncludedDirectory, IncludedStream, MarkerLinePart,
    MemberDocument, NodeStyle, SecretOrigin, SourcePlace, YamlNode, YamlNodeKind, FLOW_SPACE,
};
use super::composer::{compose_with, ComposedStream};
use super::layout::Layout;
use super::source_text::{text_of, FileSources};
use super::splice::{
    below_foot_comments, flow_gap_for_added, keeps_line_breaks_at_end, replace_in_source,
};
use crate::encode::NullStyle;
use crate::fallible::{self, OutOfMemory, Output};
use crate::parser::ParseOptions;
use crate::scanner::{CommentText, ScalarStyle, ScanErrorKind, Span};

/// Indentation step (spaces per nesting level) for emitted block structures.
const STEP: usize = 2;

/// The UTF-8 encoding of a byte order mark (U+FEFF), restored at the head of the
/// stream when the source carried one so a round-trip stays byte-for-byte.
const BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

/// Emit a single document AST to YAML bytes, rendering synthetic (edited-in)
/// nulls in `null_style`. It starts in column 0: `node` can be a value from
/// further down a document, which says how far it stood from its key.
pub fn emit_roundtrip_with(node: &YamlNode, null_style: NullStyle) -> Result<Vec<u8>, OutOfMemory> {
    let dump = DumpConfig::laid_out_like(std::slice::from_ref(node));
    run_emitter(null_style, dump, |emitter| {
        if node.leading_bom() {
            emitter.buf.extend_from_slice(BOM);
        }
        emitter.emit_above_marker(node);
        emitter.emit_document(node, 0);
    })
}

/// Run `write` on a fresh emitter and return what it wrote.
///
/// A keep-chomped block scalar (`|+`) that ended the input without a line
/// break is replayed from its source, and the emitter drops the line break it
/// closes that line with again in [`finish`](RoundTripEmitter::finish). When
/// anything follows it in the output, though (a `:` for an explicit key, a key
/// added after it), that line break stays and keep chomping adds it to the
/// value. That is only known once the output is written, so the stream is
/// then written once more with that scalar rebuilt from its value.
fn run_emitter(
    null_style: NullStyle,
    dump: DumpConfig,
    write: impl Fn(&mut RoundTripEmitter),
) -> Result<Vec<u8>, OutOfMemory> {
    let mut emitter = RoundTripEmitter::new(null_style, dump);
    write(&mut emitter);
    if !emitter.unterminated_keep_followed() {
        return emitter.finish();
    }

    // Release the first attempt's output before writing the stream again, so
    // a large document does not hold two copies of it.
    drop(emitter);

    let mut emitter = RoundTripEmitter::new(null_style, dump);
    emitter.replay_unterminated_keep = false;
    write(&mut emitter);
    emitter.finish()
}

/// Emit multiple document ASTs, separated by `---` markers, rendering synthetic
/// nulls in `null_style`.
///
/// The empty documents a root carries (see [`EmptyDocuments`]) are replayed
/// around it, so the stream keeps every document its source had.
///
/// [`EmptyDocuments`]: super::ast::EmptyDocuments
pub fn emit_roundtrip_all_with(
    nodes: &[YamlNode],
    null_style: NullStyle,
) -> Result<Vec<u8>, OutOfMemory> {
    run_emitter(null_style, DumpConfig::laid_out_like(nodes), |emitter| {
        write_stream(emitter, nodes, Rebuild::All);
    })
}

/// Like [`emit_roundtrip_all_with`], writing each document that did not
/// change as its source text (see [`DocumentText`]), so only the documents
/// that did change are rebuilt from the tree.
///
/// `nodes` must still be the stream the texts were split from: the same
/// documents, in the same order.
pub fn emit_changed_documents_with(
    nodes: &[YamlNode],
    null_style: NullStyle,
) -> Result<Vec<u8>, OutOfMemory> {
    run_emitter(null_style, DumpConfig::laid_out_like(nodes), |emitter| {
        write_stream(emitter, nodes, Rebuild::Changed);
    })
}

/// Like [`emit_changed_documents_with`], writing the edits of a document that
/// changed into its source text where that holds them (see
/// [`replace_in_source`]), and rebuilding it only where it does not.
///
/// What it writes depends on how the source was laid out. Two copies of one
/// tree, read from files laid out apart, are told equal by
/// [`emit_changed_documents_with`], which does not.
pub fn emit_changed_documents_in_place(
    nodes: &[YamlNode],
    null_style: NullStyle,
) -> Result<Vec<u8>, OutOfMemory> {
    run_emitter(null_style, DumpConfig::laid_out_like(nodes), |emitter| {
        write_stream(emitter, nodes, Rebuild::ChangedInPlace);
    })
}

/// The text of `node` without its anchor and tag, as written within a line:
/// empty for a value that is written as nothing (`key:`).
///
/// A flow collection loaded over several lines is joined onto that line.
///
/// `in_flow` says the line is inside a flow collection, and `opens_line` that
/// nothing is in front of the value on it, which a plain scalar can need
/// quotes for.
pub fn emit_inline_value(
    node: &YamlNode,
    null_style: NullStyle,
    in_flow: bool,
    opens_line: bool,
) -> Result<Vec<u8>, OutOfMemory> {
    let mut emitter = RoundTripEmitter::new(null_style, DumpConfig::default());
    if !in_flow && emitter.is_empty_entry(node) {
        return Ok(Vec::new());
    }

    emitter.on_one_line = true;
    emitter.flow_depth = usize::from(in_flow);
    // Only the value: the comments on its line are the caller's to write.
    emitter.header_comments_settled = Some(node.comments().identity());
    if opens_line {
        emitter.emit_inline_content(node, 0);
        return emitter.finish();
    }
    emitter.buf.push(b' ');
    emitter.emit_inline_content(node, 0);
    Ok(without_first_byte(emitter.finish()?))
}

/// The item `node` of a flow sequence, with its anchor and tag, as written
/// between the commas of its sequence. `opens_line` says it starts a line in
/// column 0, where a plain scalar can need quotes.
pub fn emit_flow_item(
    node: &YamlNode,
    null_style: NullStyle,
    opens_line: bool,
) -> Result<Vec<u8>, OutOfMemory> {
    let mut emitter = RoundTripEmitter::new(null_style, DumpConfig::default());
    emitter.on_one_line = true;
    emitter.flow_depth = 1;
    if opens_line {
        emitter.emit_flow_node(node, 0);
        return emitter.finish();
    }
    emitter.buf.push(b' ');
    emitter.emit_flow_node(node, 0);
    Ok(without_first_byte(emitter.finish()?))
}

/// `text` without its first byte.
fn without_first_byte(mut text: Vec<u8>) -> Vec<u8> {
    text.remove(0);
    text
}

/// The one line break `text` ends its lines with: `\n`, `\r\n`, or a lone
/// `\r`. `\n` for a text without any, and `None` for one that mixes them.
pub fn line_break_of(text: &str) -> Option<&'static str> {
    let bytes = text.as_bytes();
    let mut found: Option<&'static str> = None;
    let mut at = 0;
    while let Some(offset) = bytes[at..].iter().position(|&b| b == b'\n' || b == b'\r') {
        let position = at + offset;
        let line_break = match &bytes[position..] {
            [b'\r', b'\n', ..] => "\r\n",
            [b'\r', ..] => "\r",
            _ => "\n",
        };
        if found.is_some_and(|found| found != line_break) {
            return None;
        }

        found = Some(line_break);
        at = position + line_break.len();
    }
    Some(found.unwrap_or("\n"))
}

/// `bytes`, written for a source that ends its lines with `line_break`
/// throughout, with every line break in it written as that.
///
/// The text copied from the source has it already. The rest is the `\n` the
/// emitter ends its own lines with, and text copied from another source,
/// like a scalar detached from an included file, which can end its lines in
/// any of them. A line break inside a scalar reads as `\n` whichever it is,
/// so its value stays.
///
/// A `\r\n` is one line break. That holds for a `\r` copied from a source
/// that ends its lines in `\r` too, as the emitter writes no `\n` right
/// behind one (see `RoundTripEmitter::end_line`).
pub fn with_line_break(bytes: Vec<u8>, line_break: &str) -> Result<Vec<u8>, OutOfMemory> {
    if line_break == "\n" && !bytes.contains(&b'\r') {
        return Ok(bytes);
    }

    let mut written = Output::with_capacity(bytes.len() + bytes.len() / 16);
    let mut rest = bytes.as_slice();
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        match byte {
            b'\r' => {
                if let Some(after_crlf) = rest.strip_prefix(b"\n") {
                    rest = after_crlf;
                }
                written.extend_from_slice(line_break.as_bytes());
            }
            b'\n' => written.extend_from_slice(line_break.as_bytes()),
            _ => written.push(byte),
        }
    }
    written.into_bytes()
}

/// `bytes`, written for `source`, in the line break the source ends its
/// lines with, where it has one throughout. See [`with_line_break`].
pub fn in_line_break_of(bytes: Vec<u8>, source: Option<&str>) -> Result<Vec<u8>, OutOfMemory> {
    match source.and_then(line_break_of) {
        Some(line_break) => with_line_break(bytes, line_break),
        None => Ok(bytes),
    }
}

/// What `source`, read as `roots`, ends in below the last line that holds
/// something: the line break of that line and the blank lines below it, as
/// they are written. Empty where that line has no line break. Blanks at the
/// end of that line are no part of it.
///
/// Below the text of a block scalar the blank lines are the scalar's own, kept
/// in its source text. Only a missing last line break counts there.
///
/// `None` for a source that ends in one line break, as every stream written
/// does, and for one that holds no such line.
pub fn ending_of<'a>(source: &'a str, roots: &[YamlNode]) -> Option<&'a str> {
    let (content, ending) = split_ending(source)?;
    if matches!(ending, "\n" | "\r\n" | "\r") {
        return None;
    }

    if block_scalar_at_end(roots, content.as_bytes()).is_some() {
        return (!ending.ends_with(['\n', '\r'])).then_some("");
    }
    Some(ending)
}

/// `source` in two parts: up to the end of its last line that holds something,
/// and the line break of that line with the blank lines below it. Blanks at
/// the end of that line are in neither. `None` when it has no such line.
fn split_ending(source: &str) -> Option<(&str, &str)> {
    let text = source.strip_prefix('\u{feff}').unwrap_or(source);
    let content = text.trim_end_matches([' ', '\t', '\n', '\r']);
    if content.is_empty() {
        return None;
    }

    let ending = text[content.len()..].trim_start_matches([' ', '\t']);
    Some((content, ending))
}

/// `bytes`, the stream `roots` written for a source that ends in `ending`
/// (see [`ending_of`]), ending the same way: without a line break, or with
/// the blank lines the source has at its end.
///
/// Below the text of a block scalar less changes, as a line there can be part
/// of its value: see [`block_scalar_at_end`].
pub fn with_ending(
    mut bytes: Vec<u8>,
    roots: &[YamlNode],
    ending: &str,
) -> Result<Vec<u8>, OutOfMemory> {
    if roots.is_empty() {
        return Ok(bytes);
    }

    // The blank lines written at the end go, down to the last line that holds
    // something. The blanks that line ends in are its own.
    let is_blank = |byte: &u8| matches!(byte, b' ' | b'\t');
    let is_line_break = |byte: &u8| matches!(byte, b'\n' | b'\r');
    let blank_lines = bytes
        .iter()
        .rev()
        .take_while(|byte| is_blank(byte) || is_line_break(byte))
        .count();
    let last_line_end = bytes.len() - blank_lines;
    let blanks = bytes[last_line_end..]
        .iter()
        .take_while(|byte| is_blank(byte))
        .count();
    let content_end = last_line_end + blanks;

    match block_scalar_at_end(roots, &bytes[..last_line_end]) {
        // Its last line break is part of its value.
        Some(BlockScalarEnd::LineBreak) => return Ok(bytes),
        // A blank line below it can be a line of its text, so none is taken
        // off or added. Only the line break at its end goes, for a source
        // that ends without one.
        Some(BlockScalarEnd::Text) => {
            if !ending.ends_with(['\n', '\r']) {
                while bytes.last().is_some_and(is_line_break) {
                    bytes.pop();
                }
            }
            return Ok(bytes);
        }
        None => {}
    }

    bytes.truncate(content_end);
    bytes.try_reserve(ending.len())?;
    bytes.extend_from_slice(ending.as_bytes());

    Ok(bytes)
}

/// What the text of a block scalar ends in, where it is the last thing written.
enum BlockScalarEnd {
    /// A line break that is part of its value.
    LineBreak,
    /// Its last line of text, with no line break in its value below it.
    Text,
}

/// How the block scalar ends that is the last thing written for `roots`, if
/// one is. See [`written_last_block_scalar`].
///
/// Read back here, a clipped text (`|`) has its line break without it too, but
/// other readers go by what is there. So only a text that has no line break at
/// its end (`|-`), or is empty, can do without. So can one that ended its source
/// without a line break, as it reads the way it did there.
fn block_scalar_at_end(roots: &[YamlNode], written: &[u8]) -> Option<BlockScalarEnd> {
    let last = written_last_block_scalar(roots, written)?;

    // A value set in its place has no source text of its own, and one restyled
    // into a block has that of a quoted or plain text. One that ends in only
    // blanks has a line break above those.
    let ended_source = last.comments().raw.is_some_and(|raw| {
        raw.starts_with(['|', '>']) && !raw.trim_end_matches([' ', '\t']).ends_with(['\n', '\r'])
    });

    let ends_in_line_break =
        matches!(&last.kind, YamlNodeKind::Scalar(text, _) if text.ends_with('\n'));
    Some(if ends_in_line_break && !ended_source {
        BlockScalarEnd::LineBreak
    } else {
        BlockScalarEnd::Text
    })
}

/// The block scalar that is the last thing written for `roots`, if one is.
/// `written` is all of it up to the blank lines at its end.
fn written_last_block_scalar<'a>(roots: &'a [YamlNode], written: &[u8]) -> Option<&'a YamlNode> {
    let mut last = roots.last()?;
    let has_document_below = last
        .empty_documents()
        .is_some_and(|empty| !empty.after.is_empty());
    let has_end_marker = last
        .document_spacing()
        .is_some_and(|spacing| spacing.end.is_some());
    if has_document_below || has_end_marker {
        return None;
    }

    loop {
        // An included value ends in its directive, and a comment below a node
        // comes after all of its text.
        if last.source().is_some() || below_foot_comments(last).next().is_some() {
            return None;
        }

        last = match &last.kind {
            YamlNodeKind::Mapping(pairs) if last.is_filled_block_collection() => {
                let (key, value) = &pairs[pairs.len() - 1];
                // The source can leave out the `:` of an empty value, and then
                // the key ends it (`? |`).
                let ends_in_key = key.explicit_key
                    && is_loaded_empty(value)
                    && !ends_in_value_indicator(written, key);
                if ends_in_key {
                    key
                } else {
                    value
                }
            }
            YamlNodeKind::Sequence(items) if last.is_filled_block_collection() => {
                &items[items.len() - 1]
            }
            YamlNodeKind::Scalar(text, ScalarStyle::Literal | ScalarStyle::Folded) => {
                // A text a block scalar cannot hold is quoted.
                return fits_block_scalar(text, keeps_raw_yaml_11_breaks(last)).then_some(last);
            }
            _ => return None,
        };
    }
}

/// Whether the last line of `written` is the `:` of the explicit key `key`,
/// alone or with a comment behind it, and not a line of the key's own text.
///
/// The text of a block scalar key can hold such a line too (`? |` above an
/// indented `:`), and a folded one breaks its lines at any blank. Nothing in
/// the line tells the two apart. So a key with a `:` that stands by itself
/// anywhere in its text counts as text, which keeps its line break. A key
/// that is a collection can end in such a text at any depth, and always does.
fn ends_in_value_indicator(written: &[u8], key: &YamlNode) -> bool {
    let last_line = written
        .rsplit(|byte| matches!(byte, b'\n' | b'\r'))
        .next()
        .unwrap_or(written);
    let is_indicator = matches!(
        last_line.trim_ascii_start(),
        [b':'] | [b':', b' ' | b'\t', ..]
    );

    let key_can_end_in_one = match &key.kind {
        YamlNodeKind::Scalar(text, _) => text.split_whitespace().any(|word| word == ":"),
        YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_) => true,
        _ => false,
    };

    is_indicator && !key_can_end_in_one
}

/// Whether a block scalar can hold `value`. One that it cannot is quoted.
/// `keeps_raw_breaks` is that of [`keeps_raw_yaml_11_breaks`].
fn fits_block_scalar(value: &str, keeps_raw_breaks: bool) -> bool {
    if keeps_raw_breaks {
        crate::emit_util::loaded_block_scalar_capable(value)
    } else {
        crate::emit_util::block_scalar_capable(value)
    }
}

/// The text of `key` without its anchor and tag, as written in front of the
/// `:` of its entry. `in_flow` says the entry is inside a flow collection.
pub fn emit_key_text(
    key: &YamlNode,
    null_style: NullStyle,
    in_flow: bool,
) -> Result<Vec<u8>, OutOfMemory> {
    let mut emitter = RoundTripEmitter::new(null_style, DumpConfig::default());
    emitter.on_one_line = true;
    emitter.flow_depth = usize::from(in_flow);
    emitter.key_before_colon = Some(key as *const YamlNode);
    emitter.emit_key(key, 0);
    emitter.finish()
}

/// Everything behind the `:` of a mapping entry with the value `node`, through
/// the end of its last line, in a block mapping at the column `indent`. New
/// collections in it are laid out as `layout` says. `explicit_key` says the key
/// is written as `? key`, which has the comments above the value above the `:`.
pub fn emit_mapping_value(
    node: &YamlNode,
    explicit_key: bool,
    null_style: NullStyle,
    layout: Layout,
    indent: usize,
) -> Result<Vec<u8>, OutOfMemory> {
    run_emitter(null_style, DumpConfig::with_layout(layout), |emitter| {
        if explicit_key {
            emitter.emit_value_after_colon(node, indent);
        } else {
            emitter.emit_value_after_implicit_key(node, indent);
        }
    })
}

/// The block mapping entry `key: value`, with the comments above it, through
/// the end of its last line, in a mapping at the column `indent`. New
/// collections in it are laid out as `layout` says.
pub fn emit_pair(
    key: &YamlNode,
    value: &YamlNode,
    null_style: NullStyle,
    layout: Layout,
    indent: usize,
) -> Result<Vec<u8>, OutOfMemory> {
    run_emitter(null_style, DumpConfig::with_layout(layout), |emitter| {
        emitter.emit_comments_above_key(key, comment_behind_key(key), indent);
        emitter.write_indent(indent);
        // What goes below it is not known here.
        let place = PairPlace {
            is_first: false,
            colon_below: true,
        };
        emitter.emit_block_pair(key, value, place, indent);
    })
}

/// The comments a rebuild writes above the dash of the block sequence item
/// `node`, which [`emit_item`] leaves out.
pub(super) fn comments_above_dash(node: &YamlNode, null_style: NullStyle) -> Vec<&HeadComment> {
    RoundTripEmitter::new(null_style, DumpConfig::default()).head_above_dash(node)
}

/// The comments above the dash of an item that has others below that dash. One
/// behind the header of a block scalar is written there: a copied scalar has it
/// without the mark of a line below the dash.
fn comments_above_open_dash(comments: CommentsView<'_>) -> impl Iterator<Item = &HeadComment> {
    comments
        .head_above_introducer()
        .filter(|comment| !comment.behind_header)
}

/// The comments a rebuild writes between an explicit key (`? key`) and the `:`
/// of its value `val`, which [`emit_mapping_value`] leaves out. Only a block
/// collection writes its head itself, above its first entry.
pub(super) fn head_above_colon(val: &YamlNode) -> impl Iterator<Item = &HeadComment> {
    let comments = written_comments(val);
    let writes_its_own = val.source().is_none() && val.is_filled_block_collection();

    // Those below a commented `:` follow it. A copied sequence item has lines
    // marked as below its bare dash, which is no place here.
    comments.head.iter().filter(move |comment| {
        !writes_its_own && !(comments.inline_before_value && comment.below_introducer)
    })
}

/// The block sequence item `node` with its dash, through the end of its last
/// line, in a sequence at the column `indent`. New collections in it are laid
/// out as `layout` says.
pub fn emit_item(
    node: &YamlNode,
    null_style: NullStyle,
    layout: Layout,
    indent: usize,
) -> Result<Vec<u8>, OutOfMemory> {
    run_emitter(null_style, DumpConfig::with_layout(layout), |emitter| {
        emitter.emit_sequence_item_body(node, indent);
    })
}

/// The block sequence item `node` an edit added, with the comments above its
/// dash, through the end of its last line, in a sequence whose dashes are at
/// the column `indent`. New collections in it are laid out as `layout` says.
pub fn emit_added_item(
    node: &YamlNode,
    null_style: NullStyle,
    layout: Layout,
    indent: usize,
) -> Result<Vec<u8>, OutOfMemory> {
    run_emitter(null_style, DumpConfig::with_layout(layout), |emitter| {
        emitter.emit_head_above_dash(node, indent);
        emitter.write_indent(indent);
        emitter.emit_sequence_item_body(node, indent);
    })
}

/// Emit a whole composed stream, rendering synthetic nulls in `null_style`.
/// Its roots are written as [`emit_roundtrip_all_with`] writes them. A stream
/// without a root still holds its empty documents, which are replayed instead,
/// so the stream keeps as many documents as its source had.
pub fn emit_stream_with(
    stream: &ComposedStream,
    null_style: NullStyle,
) -> Result<Vec<u8>, OutOfMemory> {
    if !stream.roots.is_empty() {
        return emit_roundtrip_all_with(&stream.roots, null_style);
    }

    emit_rootless_stream(
        &stream.empty_documents,
        &stream.text_without_documents,
        stream.leading_bom,
    )
}

/// Emit a stream that has no root, only `empty_documents` (see
/// [`ComposedStream`]), behind a byte order mark when `leading_bom` says the
/// source had one. Their verbatim text holds nothing to render a null in, so
/// no null style is needed.
///
/// A stream without any document is `text_without_documents`: its comment
/// lines and blank lines, or nothing at all.
pub fn emit_rootless_stream(
    empty_documents: &[EmptyDocument],
    text_without_documents: &str,
    leading_bom: bool,
) -> Result<Vec<u8>, OutOfMemory> {
    // A stream of nothing but a byte order mark still has that mark.
    if empty_documents.is_empty() {
        let mut output = Vec::new();
        output.try_reserve_exact(BOM.len() + text_without_documents.len())?;
        if leading_bom {
            output.extend_from_slice(BOM);
        }
        output.extend_from_slice(text_without_documents.as_bytes());
        return Ok(output);
    }

    let mut emitter = RoundTripEmitter::new(NullStyle::default(), DumpConfig::default());
    if leading_bom {
        emitter.buf.extend_from_slice(BOM);
    }
    let mut stream_end = StreamEnd::Nothing;
    for document in empty_documents {
        stream_end = emitter.emit_empty_document(document, stream_end);
    }
    emitter.finish()
}

/// Whether `node`, an item or value of a flow collection, is written with a
/// bracket first: a flow collection of its own with nothing in front of it. A
/// pair without braces (`[a: 1]`) starts with its key.
fn opens_with_bracket(node: &YamlNode) -> bool {
    node.is_flow_collection()
        && bare_pair(node).is_none()
        && !node.explicit_key
        && node.anchor().is_none()
        && node.tag().is_none()
        && node.source().is_none()
}

/// Which documents [`write_stream`] rebuilds from the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rebuild {
    /// Every document.
    All,
    /// Only the ones that changed. The rest are written as their source text.
    Changed,
    /// Like [`Rebuild::Changed`], but a document that changed is written as
    /// its source text with its edits in it, where that holds them.
    ChangedInPlace,
}

/// Write `nodes` as a stream of documents, with the empty documents they carry.
fn write_stream(emitter: &mut RoundTripEmitter, nodes: &[YamlNode], rebuild: Rebuild) {
    if nodes.first().is_some_and(YamlNode::leading_bom) {
        emitter.buf.extend_from_slice(BOM);
    }

    let mut stream_end = StreamEnd::Nothing;
    let mut changed_before: Option<&YamlNode> = None;
    // The document before, and whether its source text was written.
    let mut previous: Option<(&YamlNode, bool)> = None;
    for node in nodes {
        let text = match rebuild {
            Rebuild::Changed | Rebuild::ChangedInPlace => node.document_text().and_then(|text| {
                if !place_modified(node) {
                    return Some(Cow::Borrowed(text));
                }
                if rebuild == Rebuild::Changed {
                    return None;
                }
                let replaced = with_replacements(node, text, emitter.null_style);
                // Without memory for it there is none for a rebuild either,
                // and which of the two gets written may not depend on that.
                replaced
                    .unwrap_or_else(|OutOfMemory| {
                        emitter.buf.fail();
                        None
                    })
                    .map(Cow::Owned)
            }),
            Rebuild::All => None,
        };
        let text = text.as_deref();

        // The lines that lead up to the document come before its empty
        // documents, where the source has them.
        if let Some(text) = text {
            // The document before may have been rebuilt and end in a
            // keep-chomped block scalar (`|+`), which takes the blank lines
            // after it, and indented comment lines between them, into its
            // value. The source had other content between the two, so a `...`
            // closes that document before the lead is written as it was.
            // A document before that changed, spliced or rebuilt, can end in
            // a new block scalar, which would read the indented lines of the
            // lead as its own: they move out to column 0. One that keeps its
            // line breaks would still take the blank lines in, and an empty
            // one has no text to set its indentation by, so as a document of
            // its own it reads on in column 0 too.
            // Below the `...` that document has itself, none of this can
            // happen.
            let ends_in = changed_before
                .filter(|_| stream_end == StreamEnd::OpenDocument)
                .and_then(last_block_scalar);
            let keeps = emitter.follows_keep_chomped_scalar()
                || ends_in.is_some_and(|scalar| keeps_line_breaks(scalar) || is_empty(scalar));
            if keeps && !text.lead.is_empty() {
                emitter.buf.extend_from_slice(b"...\n");
                stream_end = StreamEnd::ClosedDocument;
            }
            if ends_in.is_some() && !keeps {
                emitter
                    .buf
                    .extend_from_slice(outdented_lead(&text.lead).as_bytes());
            } else {
                emitter.buf.extend_from_slice(text.lead.as_bytes());
            }
        }

        let empty_documents = node.empty_documents();
        let empty_before = empty_documents.map_or(&[][..], |empty| &empty.before);
        // The lead of a source text holds the blank lines and the comments
        // above it. Behind a `...` that is only written because directives need
        // one above them, the blank lines are not kept.
        let opens_with_directives = empty_before
            .first()
            .map_or(!node.directives().is_empty(), |empty| empty.has_directives);
        if text.is_none() {
            if let Some((previous, as_text)) = previous {
                if as_text && stream_end == StreamEnd::OpenDocument {
                    emitter.note_block_scalar_at_end(previous);
                }
                if !opens_with_directives || stream_end == StreamEnd::ClosedDocument {
                    emitter.emit_closing_blank_lines(previous);
                }

                let ends_document = opens_with_directives
                    || emitter.first_comment_joins_root_block_scalar(node, previous);
                if stream_end == StreamEnd::OpenDocument && ends_document {
                    emitter.buf.extend_from_slice(b"...\n");
                    stream_end = StreamEnd::ClosedDocument;
                }
            }
            emitter.emit_above_marker(node);
        }
        for document in empty_before {
            stream_end = emitter.emit_empty_document(document, stream_end);
        }

        if stream_end == StreamEnd::OpenDocument {
            // A directive (`%TAG`/`%YAML`) is only valid at the stream start or
            // right after a `...` end marker, so a document carrying directives
            // needs the previous one closed first. `emit_document` then emits the
            // directives and the `---`.
            if !node.directives().is_empty() {
                emitter.buf.extend_from_slice(b"...\n");
            } else if !node.explicit_start {
                // Documents need a `---` separator. A document that carries its
                // own explicit start marker emits it in `emit_document`, so only
                // add the separator for one that does not (avoiding a double
                // `---`).
                emitter.buf.extend_from_slice(b"---\n");
            }
        }
        stream_end = match text {
            Some(text) => {
                // An edit leaves what is in front of the content as it was.
                let start = node
                    .document_text()
                    .and_then(|loaded| content_start(node, loaded));
                emitter.root_content_start = emitter.buf.len() + start.unwrap_or_default();
                emit_document_text(emitter, text)
            }
            None => emitter.emit_document(node, emitter.root_column(node)),
        };

        // Only the last root has empty documents behind it, and its source text
        // runs up to them.
        let empty_after = empty_documents.map_or(&[][..], |empty| &empty.after);
        let space_below = text.is_none()
            && empty_after.first().is_some_and(|empty| {
                !empty.has_directives || stream_end == StreamEnd::ClosedDocument
            });
        if space_below {
            emitter.emit_closing_blank_lines(node);
        }
        for document in empty_after {
            stream_end = emitter.emit_empty_document(document, stream_end);
        }
        changed_before = (text.is_none() || place_modified(node)).then_some(node);
        previous = Some((node, text.is_some()));
    }
}

/// The block scalar `node` ends in, its last entry at any depth, or `None`
/// when it ends in anything else. An included value ends in its directive,
/// whatever the file it reads holds.
fn last_block_scalar(node: &YamlNode) -> Option<&YamlNode> {
    let mut last = node;
    loop {
        if last.source().is_some() {
            return None;
        }
        last = match &last.kind {
            YamlNodeKind::Mapping(pairs) if !pairs.is_empty() => &pairs[pairs.len() - 1].1,
            YamlNodeKind::Sequence(items) if !items.is_empty() => &items[items.len() - 1],
            YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded) => {
                return Some(last);
            }
            _ => return None,
        };
    }
}

/// Whether the block scalar `node` is written keeping the line breaks at its
/// end (`|+`). One written as it was keeps the header of its source, even
/// with a single line break at the end; a new one keeps them when there is
/// more than one, or nothing but line breaks.
fn keeps_line_breaks(node: &YamlNode) -> bool {
    if let Some(raw) = node.comments().raw {
        if node.replays_raw() && block_header_keeps(raw) {
            return true;
        }
    }

    matches!(&node.kind, YamlNodeKind::Scalar(text, _) if keeps_line_breaks_at_end(text))
}

/// Whether the scalar `node` holds no text at all.
fn is_empty(node: &YamlNode) -> bool {
    matches!(&node.kind, YamlNodeKind::Scalar(text, _) if text.is_empty())
}

/// `lead` with its lines up to the first one in column 0 moved out there:
/// a comment line starts the line, and a line of only blanks is empty.
fn outdented_lead(lead: &str) -> Cow<'_, str> {
    let indented = lead
        .split_inclusive(['\n', '\r'])
        .take_while(|line| line.starts_with([' ', '\t', '\n', '\r']))
        .map(str::len)
        .sum::<usize>();
    if indented == 0 {
        return Cow::Borrowed(lead);
    }
    let mut outdented = String::with_capacity(lead.len());
    for line in lead[..indented].split_inclusive(['\n', '\r']) {
        outdented.push_str(line.trim_start_matches([' ', '\t']));
    }
    outdented.push_str(&lead[indented..]);
    Cow::Owned(outdented)
}

/// The text of `node`, a document that changed, with its edits written in it
/// (see [`replace_in_source`]). `None` when that cannot hold every change, and
/// the document is rebuilt from the tree.
///
/// The text is split at the start of the line the document's content starts
/// on. Before that are its directives, which the upgrade can have stamped
/// `%YAML 1.2`, and its `---`, written as they are. From there on the text is
/// still the source. Content on the line of its `---` is rebuilt: the
/// splicer would see an entry there without the line it starts.
fn with_replacements(
    node: &YamlNode,
    text: &DocumentText,
    null_style: NullStyle,
) -> Result<Option<DocumentText>, OutOfMemory> {
    let Some((content_start, before_content)) =
        content_start(node, text).and_then(|start| Some((start, text.own.get(..start)?)))
    else {
        return Ok(None);
    };
    let indentation = before_content.len() - before_content.trim_end_matches([' ', '\t']).len();
    let line_start = content_start - indentation;
    if line_start > 0 && !text.own[..line_start].ends_with(['\n', '\r']) {
        return Ok(None);
    }

    let (head, content) = text.own.split_at(line_start);
    let content = replace_in_source(
        std::slice::from_ref(node),
        content,
        node.span.offset - indentation,
        null_style,
    )?;
    let Some(content) = content
        .as_deref()
        .and_then(|text| std::str::from_utf8(text).ok())
    else {
        return Ok(None);
    };

    let mut own = fallible::copy_text(head)?;
    fallible::push_text(&mut own, content)?;
    Ok(Some(DocumentText {
        lead: fallible::copy_text(&text.lead)?,
        own,
        ..*text
    }))
}

/// Where in `text`, the source text of `node`, its content starts.
fn content_start(node: &YamlNode, text: &DocumentText) -> Option<usize> {
    let content_length = text.own_end.checked_sub(node.span.offset)?;
    text.own.len().checked_sub(content_length)
}

/// Write a document that did not change as its source text, and return how
/// the stream ends after it. Its directives and `---` are part of the text,
/// as is a `%YAML 1.2` the upgrade stamped on it.
fn emit_document_text(emitter: &mut RoundTripEmitter, text: &DocumentText) -> StreamEnd {
    emitter.buf.extend_from_slice(text.own.as_bytes());
    if text.own_ends_document {
        StreamEnd::ClosedDocument
    } else {
        StreamEnd::OpenDocument
    }
}

/// How the stream emitted so far ends, which decides what separator the next
/// document needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamEnd {
    /// Nothing emitted yet: the next document opens the stream.
    Nothing,
    /// A document that is still open: the next one needs a `---`, or a `...`
    /// first when it starts with directives.
    OpenDocument,
    /// A document closed by an explicit `...`: the next one may start bare or
    /// with directives.
    ClosedDocument,
}

/// Dump-shaping options for a *synthetic* tree emitted through the round-trip
/// emitter (the `dumps(represent=...)` path). They only affect edited-in nodes
/// with no source layout to preserve, so the fidelity guarantee for loaded
/// documents (which use [`emit_roundtrip_with`], leaving these at their default)
/// is untouched.
#[derive(Debug, Clone, Copy, Default)]
pub struct DumpConfig {
    /// Indent a block sequence a step under its key (`k:\n  - a`, the PyYAML
    /// style) rather than at the key's own column. Synthetic sequences have no
    /// recorded source column, so without this they emit flush.
    pub indent_sequences: bool,
    /// Emit an explicit `...` end marker after the document (`OPT_EXPLICIT_END`).
    /// The `---` start marker is carried on the root node's `explicit_start`.
    pub explicit_end: bool,
    /// Spaces per nesting level for mappings and block scalars under a key: the
    /// default two, or four when `OPT_INDENT_4` is set. Zero means "unset", read
    /// through [`RoundTripEmitter::step`] as the default [`STEP`]. Block-sequence
    /// item content is always two columns past the dash regardless, matching the
    /// fast encoder.
    pub indent: usize,
    /// Align a block sequence under a key with the key's own column instead of
    /// indenting it a step (`OPT_INDENTLESS_SEQUENCES`). Only consulted on the
    /// dump path (`indent_sequences`).
    pub indentless: bool,
    /// Prefer single quotes when the emitter must quote a scalar on its own (a
    /// flow-unsafe or BOM-leading plain), mirroring `OPT_SINGLE_QUOTES` and the
    /// fast encoder's quote preference. The default (off) keeps the loaded-
    /// document behavior: double quotes, which can escape anything.
    pub single_quotes: bool,
    /// Soft output width; zero leaves lines unwrapped.
    pub width: usize,
    /// How the document lays out its block collections, which the ones an
    /// edit adds follow. Default (no example) on the dump path.
    pub layout: Layout,
}

impl DumpConfig {
    /// The configuration for writing the documents `roots` back, with new
    /// collections laid out like theirs.
    pub fn laid_out_like(roots: &[YamlNode]) -> Self {
        Self {
            layout: Layout::of(roots),
            ..Self::default()
        }
    }

    /// The configuration for writing part of a document whose collections
    /// are laid out as `layout` says.
    fn with_layout(layout: Layout) -> Self {
        Self {
            layout,
            ..Self::default()
        }
    }
}

/// Emit a single synthetic document tree with dump-shaping options applied. Used
/// by the `represent` emitter path, which builds edited-in nodes and wants a
/// PyYAML-style dump rather than round-trip fidelity.
pub fn emit_roundtrip_dump(
    node: &YamlNode,
    null_style: NullStyle,
    dump: DumpConfig,
) -> Result<Vec<u8>, OutOfMemory> {
    run_emitter(null_style, dump, |emitter| {
        if node.leading_bom() {
            emitter.buf.extend_from_slice(BOM);
        }
        emitter.emit_above_marker(node);
        let stream_end = emitter.emit_document(node, 0);
        if dump.explicit_end && stream_end != StreamEnd::ClosedDocument {
            emitter.buf.extend_from_slice(b"...\n");
        }
    })
}

/// Something written that reads on into the comment lines right below it, those
/// from a column on.
#[derive(Clone, Copy)]
struct ReadsOn {
    /// Where it ends in the buffer.
    end: usize,
    /// The lowest column it reads on from. For a block scalar, the lowest one
    /// its text can be in: a comment there is a line of that text. For a block
    /// collection, that of its entries: a comment there is one that ends it.
    column: usize,
    /// Whether it is a block collection, not a block scalar.
    is_collection: bool,
    /// The lowest column the text of the block scalar can be in that this is,
    /// or that ends this block collection. `None` for one that ends in
    /// anything else.
    text_column: Option<usize>,
}

impl ReadsOn {
    /// The block scalar this is or ends in, without the collection around it.
    fn text_at_end(self) -> Option<Self> {
        self.text_column.map(|column| Self {
            column,
            is_collection: false,
            ..self
        })
    }
}

struct RoundTripEmitter {
    buf: Output,
    /// Dump-shaping options for a synthetic tree (the `represent` path). Default
    /// (all off) preserves the fidelity behavior for loaded documents.
    dump: DumpConfig,
    /// How a synthetic (edited-in) null is rendered. Loaded nulls ignore this and
    /// re-emit in their original form.
    null_style: NullStyle,
    /// Depth of flow collections (`{}`/`[]`) currently open. When non-zero, a
    /// plain scalar that contains a flow indicator (`,` `[` `]` `{` `}` `: `) must
    /// be quoted: those characters are ordinary text in block context (a loaded
    /// plain scalar may hold them) but would end the entry or collection early
    /// inside flow. An edited-in value assigned into a flow collection is the case
    /// that reaches here as a bare plain scalar.
    flow_depth: usize,
    emitting_key: bool,
    /// The key being written right before its `:` (see
    /// [`emit_inline_key`](Self::emit_inline_key)), compared by address. The
    /// `:` that follows changes how its text reads: a lone `-` or `?` there is
    /// a plain scalar (`-: v`), where anywhere else it would open an entry or
    /// a key. Only that key itself, not the content of a flow collection key.
    key_before_colon: Option<*const YamlNode>,
    /// The comments whose inline comment was written last, by their
    /// [`identity`](CommentsView::identity). A block scalar's inline comment
    /// can be written in two places: on the `key:` line when the scalar starts
    /// below it, or on the scalar's own header line. Both paths check this so
    /// the comment is written once, by whichever comes first. Compared by
    /// address; nodes do not move while emitting.
    inline_comment_written: Option<*const ()>,
    /// The comments whose comment behind a block scalar header is written, or
    /// is not this emitter's to write, by the same identity. Such a comment
    /// is a line above a node written with all of its comment lines (a key),
    /// and stays out of a value written without its line.
    header_comments_settled: Option<*const ()>,
    /// Where a replayed block scalar ended without a line break of its own. That
    /// only happens at the very end of the input, and the emitter still closes
    /// the line after it. If nothing else follows in the output either, that
    /// line break is dropped again in [`finish`](Self::finish): under keep
    /// chomping (`|+`) it would otherwise become part of the scalar's value.
    unterminated_raw_end: Option<usize>,
    /// Whether the block scalar at [`unterminated_raw_end`](Self::unterminated_raw_end)
    /// is keep-chomped (`|+`), so a line break written after it would change
    /// its value.
    unterminated_raw_keeps: bool,
    /// Whether an earlier such keep-chomped scalar already had output after it
    /// when a later one took its place in the two fields above. A source's
    /// last scalar can be written more than once (a detached copy of an
    /// anchored node replays the same source), and only the last is tracked.
    earlier_keep_followed: bool,
    /// Whether a keep-chomped block scalar that ended the input without a line
    /// break may be replayed from its source. Cleared for the second pass of
    /// [`run_emitter`], which rebuilds it from its value instead.
    replay_unterminated_keep: bool,
    /// Where the last keep-chomped block scalar written (`|+`, `>+`) ended in
    /// the buffer, so no blank line is written right after it (see
    /// [`emit_blank_before`](Self::emit_blank_before)).
    keep_chomped_end: Option<usize>,
    /// Where the last other block scalar replayed from its source ended in the
    /// buffer. That source holds the blank lines below the scalar, which are
    /// not part of its value (see [`emit_blank_before`](Self::emit_blank_before)).
    replayed_scalar_end: Option<usize>,
    /// Where the last block scalar written, of any kind, ended in the buffer,
    /// so the blank lines right after it are written without spaces or tabs
    /// (see [`emit_blank_before`](Self::emit_blank_before)).
    block_scalar_end: Option<usize>,
    /// The block scalar or block collection written last, which a comment line
    /// right below it can be read as part of.
    reads_on: Option<ReadsOn>,
    /// Where the content of the document written last starts in the buffer,
    /// behind its `---`, anchor and tag. Only for a root that is no block
    /// collection.
    root_content_start: usize,
    /// Where the last comment line ended that was kept out of what is above
    /// it. The deeper ones right below that line stay in line with it.
    kept_out_end: Option<usize>,
    /// The lowest column a continuation line of a multi-line plain or quoted
    /// scalar may start at in the block position being written: one past the
    /// column of the mapping key or sequence dash that holds it, zero at the
    /// document root. A replayed source line left of it would end the enclosing
    /// collection instead of continuing the scalar. Flow collections inherit it
    /// from the block position they sit in. A block scalar's content must
    /// start at it too, and its indentation indicator counts from the column
    /// just left of it (see [`parent_indent`](Self::parent_indent)).
    continuation_floor: usize,
    /// Whether what is written has to stay on one line: the content of a key
    /// without a `?`, and a value a caller writes into a line of its own. The
    /// line breaks a flow collection was loaded with are left out there.
    on_one_line: bool,
    /// Where a plain text in a flow collection ended in the buffer whose last
    /// line is a bare `---` or `...` in column 0. That is text only as long as
    /// no blank and no line break follows it (see
    /// [`settle_marker_line`](Self::settle_marker_line)).
    marker_line_end: Option<usize>,
}

impl RoundTripEmitter {
    fn new(null_style: NullStyle, dump: DumpConfig) -> Self {
        Self {
            buf: Output::with_capacity(256),
            dump,
            null_style,
            flow_depth: 0,
            emitting_key: false,
            key_before_colon: None,
            inline_comment_written: None,
            header_comments_settled: None,
            unterminated_raw_end: None,
            unterminated_raw_keeps: false,
            earlier_keep_followed: false,
            replay_unterminated_keep: true,
            keep_chomped_end: None,
            replayed_scalar_end: None,
            block_scalar_end: None,
            reads_on: None,
            root_content_start: 0,
            kept_out_end: None,
            continuation_floor: 0,
            on_one_line: false,
            marker_line_end: None,
        }
    }

    /// Whether a keep-chomped block scalar replayed without its final line
    /// break has output after it, which the line break closing its line then
    /// joins (see [`run_emitter`]).
    fn unterminated_keep_followed(&self) -> bool {
        self.earlier_keep_followed || self.tracked_keep_followed()
    }

    /// The same question for the one scalar currently tracked.
    fn tracked_keep_followed(&self) -> bool {
        self.unterminated_raw_keeps
            && self
                .unterminated_raw_end
                .is_some_and(|end| self.buf.len() > end + 1)
    }

    /// The layout `node` follows: the document's, for a collection an edit
    /// added, which has no columns of its own. One that was loaded keeps its
    /// own.
    fn laid_out(&self, node: &YamlNode) -> Layout {
        if node.serial() == 0 {
            return Layout::default();
        }
        self.dump.layout
    }

    /// How far the loaded collection `node` stood from what introduces it
    /// (see [`YamlNode::indentation`]). `None` for one an edit added, which
    /// follows [`laid_out`](Self::laid_out), and on the dump path, where the
    /// options say how everything is indented.
    fn loaded_indentation(&self, node: &YamlNode) -> Option<usize> {
        if !self.keeps_loaded_layout(node) {
            return None;
        }
        node.indentation()
    }

    /// Whether `node` is written where it was loaded: not one an edit added,
    /// and not on the dump path.
    fn keeps_loaded_layout(&self, node: &YamlNode) -> bool {
        let is_dump = self.dump.indent > 0 || self.dump.indent_sequences;

        !is_dump && node.serial() == 0
    }

    /// The same for a place that needs the collection further in than its
    /// introducer: a mapping below a key, a flow collection on a line of its
    /// own, and any collection below a dash. A list in the column of its key
    /// can end up there.
    fn loaded_step(&self, node: &YamlNode) -> Option<usize> {
        self.loaded_indentation(node).filter(|&step| step > 0)
    }

    /// Whether the block collection `item` was loaded on a line below its
    /// dash, where it stays. That holds without a recorded distance too: one
    /// further in than is recorded moves, but not onto the line of its dash.
    fn loaded_below_its_dash(&self, item: &YamlNode) -> bool {
        self.keeps_loaded_layout(item) && !item.compact
    }

    /// Spaces per nesting level for mappings and block scalars under a key: the
    /// dump config's indent when set (four for `OPT_INDENT_4`), else the default
    /// [`STEP`] of two. Block-sequence item content is always `+2` past the dash
    /// (the fast encoder's fixed offset) and does not go through here. Neither
    /// does a collection that keeps the indentation it was loaded with.
    fn step(&self) -> usize {
        if self.dump.indent > 0 {
            self.dump.indent
        } else {
            STEP
        }
    }

    /// The null style for `node` if it is a synthetic null, else `None` (a loaded
    /// null, which always keeps its original rendering).
    fn synthetic_null(&self, node: &YamlNode) -> Option<NullStyle> {
        if node.synthetic && matches!(node.kind, YamlNodeKind::Null) {
            Some(self.null_style)
        } else {
            None
        }
    }

    /// The token a null node is written with, or `None` for a null written as
    /// its properties alone (see [`is_property_only_null`]). A synthetic null
    /// styled `~` renders as the tilde indicator; every other null (loaded, or
    /// styled `null`/empty in a position where empty is unsafe) renders as the
    /// `null` keyword.
    fn null_token(&self, node: &YamlNode) -> Option<&'static [u8]> {
        if is_property_only_null(node) {
            return None;
        }

        if matches!(self.synthetic_null(node), Some(NullStyle::Tilde)) {
            Some(b"~")
        } else {
            Some(b"null")
        }
    }

    /// Whether a mapping value or sequence item is written as an empty entry
    /// (`key:`, `-`), followed only by its properties and its comment.
    ///
    /// That is a null written as its properties alone, a loaded null (written
    /// empty in its source), and any other empty node that reads back the same
    /// without a token: a synthetic null in the `empty` style, or an empty
    /// plain scalar. Those last two are left to the general value arms when
    /// they carry a comment of their own.
    ///
    /// A loaded null stays empty comment and all (`key:  # note`): spelling it
    /// `null` would put a token on a line the author left without one.
    fn is_empty_entry(&self, node: &YamlNode) -> bool {
        if is_property_only_null(node) || is_loaded_empty(node) {
            return true;
        }

        is_empty_scalar(node)
            && node.comments().inline.is_none()
            && self
                .synthetic_null(node)
                .is_none_or(|style| style == NullStyle::Empty)
    }

    // -- Document entry --

    /// The finished output. A block scalar replayed from source without a final
    /// line break (it ended the input) stays that way when nothing follows it in
    /// the output: the line break [`end_line`](Self::end_line) added after it is
    /// not part of the source, and under keep chomping it would change the value.
    fn finish(mut self) -> Result<Vec<u8>, OutOfMemory> {
        if let Some(end) = self.unterminated_raw_end {
            if self.buf.len() == end + 1 && self.buf[end] == b'\n' {
                self.buf.truncate(end);
            }
        }
        self.buf.into_bytes()
    }

    /// Replay an empty document from its source text, after `stream_end`, and
    /// return how the stream ends once it is written. The text carries its own
    /// `---` and comments; only a closing `...` for an open document before it
    /// can be missing, where an edit took the document that had one.
    fn emit_empty_document(
        &mut self,
        document: &EmptyDocument,
        stream_end: StreamEnd,
    ) -> StreamEnd {
        if stream_end == StreamEnd::OpenDocument && document.has_directives {
            self.buf.extend_from_slice(b"...\n");
        }
        self.buf.extend_from_slice(document.text.as_bytes());

        if document.explicit_end {
            StreamEnd::ClosedDocument
        } else {
            StreamEnd::OpenDocument
        }
    }

    /// The column the document root `node` goes in: the one it was loaded at,
    /// for a block collection. What an include directive resolved to stands so
    /// in its own file, and the directive itself in column 0.
    fn root_column(&self, node: &YamlNode) -> usize {
        if node.source().is_some() || !node.is_filled_block_collection() {
            return 0;
        }
        self.loaded_indentation(node).unwrap_or(0)
    }

    /// Write what stands above the `---` of the document `node`, and above the
    /// directives and the empty documents in front of that: the blank lines at
    /// the start of the stream, and the comments that were loaded there.
    fn emit_above_marker(&mut self, node: &YamlNode) {
        if let Some(spacing) = node.document_spacing() {
            self.emit_blank_run(&spacing.above_marker);
        }

        // No comment here is read as one of the document above, however deep
        // it stands. The text of a block scalar there does take it in.
        self.reads_on = self.reads_on.and_then(ReadsOn::text_at_end);
        self.emit_head_lines(written_comments(node), 0, |comment| {
            goes_above_marker(node, comment)
        });
    }

    /// Write one document, with a block collection for its root at
    /// `root_column`, and return how the stream ends after it: open, unless the
    /// document was closed with a `...`.
    fn emit_document(&mut self, node: &YamlNode, root_column: usize) -> StreamEnd {
        // Directives precede the `---` that opens their document. A `%TAG` handle
        // is in scope only for this document, so replaying it keeps a tagged node
        // (`!e!foo`) resolvable when the edited document reloads.
        for directive in node.directives() {
            self.buf.push(b'%');
            self.buf.extend_from_slice(directive.as_bytes());
            self.buf.push(b'\n');
        }
        let marker_line = marker_line(node);
        if node.explicit_start {
            self.buf.extend_from_slice(b"---");
            self.emit_behind_start_marker(node, marker_line.as_ref());
        }
        // Content on the line of the `---` has nothing above it.
        let holds_content = marker_line.as_ref().is_some_and(|line| line.content);
        if let Some(spacing) = node.document_spacing().filter(|_| !holds_content) {
            self.emit_blank_run(&spacing.opening);
        }
        let comment_written = marker_line.as_ref().and_then(|line| line.comment);
        let properties_written = marker_line.as_ref().is_some_and(|line| line.properties);
        let opens_line = node.source().is_none() && !holds_content && !properties_written;
        let line_start = if opens_line {
            node.blanks_at_line_start()
        } else {
            ""
        };
        self.emit_head_lines(written_comments(node), root_column, |comment| {
            !goes_above_marker(node, comment)
                && !comment_written.is_some_and(|written| std::ptr::eq(written, comment))
        });
        if let Some(source) = node.source() {
            self.emit_directive(node, source);
            self.emit_behind_value(written_comments(node));
            self.buf.push(b'\n');
            return self.emit_below_document(node, 0);
        }
        // A synthetic (dump-path) root block collection that carries a tag emits
        // the tag on its own line, then its body indented one step under it, so
        // the tag binds to the collection on reload, matching the fast encoder's
        // `!tag` + `emit_value_after_colon(inner, 0)`. A loaded collection keeps
        // its source column, and any other untagged root sits flush.
        let tagged_root = node.synthetic && node.tag().is_some();
        if !node.is_filled_block_collection() {
            self.buf.extend_from_slice(line_start.as_bytes());
        }
        match &node.kind {
            YamlNodeKind::Mapping(pairs) if node.style == NodeStyle::Block && !pairs.is_empty() => {
                if !properties_written {
                    self.emit_anchor_tag_line(node, 0, line_start, 0);
                }
                let body = if tagged_root {
                    self.step()
                } else {
                    root_column
                };
                self.emit_block_mapping(pairs, body);
            }
            YamlNodeKind::Sequence(items)
                if node.style == NodeStyle::Block && !items.is_empty() =>
            {
                if !properties_written {
                    self.emit_anchor_tag_line(node, 0, line_start, 0);
                }
                // Indentless keeps the dashes flush with the tag even for a tagged
                // root sequence, as the fast encoder does.
                let body = if tagged_root && !self.dump.indentless {
                    self.step()
                } else {
                    root_column
                };
                self.emit_block_sequence(items, body);
            }
            // A tagged empty root keeps just its properties on its own line
            // (`!t`): the `null` token (`!t null`) would reload as the string
            // "null" rather than an empty value. A bare (untagged) null still
            // renders in its null style via the inline arm below.
            YamlNodeKind::Null if is_property_only_null(node) => {
                self.emit_properties(node, Some(0));
                if node.comments().inline.is_none() {
                    let blanks = node.blanks_behind_properties();
                    self.buf.extend_from_slice(blanks.as_bytes());
                }
                self.emit_inline_comment(node.comments());
                self.buf.push(b'\n');
            }
            _ => {
                if !properties_written {
                    self.emit_anchor_tag(node, 0);
                }
                self.continuation_floor = 0;
                self.root_content_start = self.buf.len();
                // A root block scalar's body sits one step in, matching the fast
                // encoder's `emit_literal_block(s, step())`.
                self.emit_inline_content(node, self.step());
                self.emit_behind_value(node.comments());
                self.end_line();
            }
        }
        self.emit_below_document(node, root_column)
    }

    /// Write what the line of the `---` of `node`, just written, goes on with:
    /// what `line` says, or only the blanks it ends in. Ends the line, unless
    /// the content of the document is to follow on it.
    fn emit_behind_start_marker(&mut self, node: &YamlNode, line: Option<&MarkerLine<'_>>) {
        let Some(line) = line else {
            // A value an include directive resolved to has those of its file.
            if node.source().is_none() {
                let blanks = node.blanks_behind_start_marker();
                self.buf.extend_from_slice(blanks.as_bytes());
            }
            self.buf.push(b'\n');
            return;
        };

        self.buf.extend_from_slice(line.behind.blanks.as_bytes());
        if line.content {
            return;
        }

        if line.properties {
            // The comment ends the line of the marker, so they all stay on it.
            let floor = line.comment.is_none().then_some(0);
            self.emit_properties(node, floor);
        }
        let Some(comment) = line.comment else {
            let blanks = node.blanks_behind_properties();
            self.buf.extend_from_slice(blanks.as_bytes());
            self.buf.push(b'\n');
            return;
        };

        if line.properties {
            // None are recorded where the two did not share a line before.
            let blanks = match &*line.behind.blanks_before_comment {
                "" => " ",
                blanks => blanks,
            };
            self.buf.extend_from_slice(blanks.as_bytes());
        }
        push_comment(&mut self.buf, comment.written());
        self.buf.push(b'\n');
        self.emit_blank_lines(comment.blank_after, &comment.whitespace_after);
    }

    /// Write what stands below the content of the document `node`, just
    /// written: its foot comments, at `indent`, and the `...` that closes it.
    /// Returns how the stream ends after it.
    fn emit_below_document(&mut self, node: &YamlNode, indent: usize) -> StreamEnd {
        let comments = written_comments(node);
        let end = node
            .document_spacing()
            .and_then(|spacing| spacing.end.as_ref());
        let above_end = |comment: &FootComment| end.is_none() || !comment.is_below_end();

        // A comment that would be read as text of the document goes below a
        // `...`, its own where it has one.
        let first_above = comments.foot.iter().find(|comment| above_end(comment));
        let joins =
            first_above.is_some_and(|foot| self.joins_root_block_scalar(node, foot.written()));
        if joins {
            self.emit_end_marker(end);
            self.emit_foot(comments, indent);
            return StreamEnd::ClosedDocument;
        }

        self.emit_foot_lines(comments, indent, above_end);
        let Some(end) = end else {
            return StreamEnd::OpenDocument;
        };
        self.emit_blank_run(&end.blank_above);
        self.emit_end_marker(Some(end));
        self.emit_foot_lines(comments, indent, |comment| comment.is_below_end());
        StreamEnd::ClosedDocument
    }

    /// Write a `...`, with what `end` has behind it on its line.
    fn emit_end_marker(&mut self, end: Option<&DocumentEnd>) {
        self.buf.extend_from_slice(b"...");
        if let Some(end) = end {
            self.buf.extend_from_slice(end.behind.as_bytes());
        }
        self.buf.push(b'\n');
    }

    /// Whether the first comment line that `node` has above its `---` would be
    /// read as a line of the content of `previous`, the document above it.
    fn first_comment_joins_root_block_scalar(&self, node: &YamlNode, previous: &YamlNode) -> bool {
        written_comments(node)
            .head
            .iter()
            .find(|comment| goes_above_marker(node, comment))
            .is_some_and(|comment| self.joins_root_block_scalar(previous, comment.written()))
    }

    /// Whether `comment`, written right after the root block scalar `node` in
    /// column 0, would be read as a line of its content. At the root a block
    /// scalar's lines may start at column 0, where its source ended it with a
    /// marker that an edit can take away; an empty one takes its indentation
    /// from the first line that follows. The scalar is the document written
    /// last, so it starts at `root_content_start`.
    fn joins_root_block_scalar(&self, node: &YamlNode, comment: CommentText<'_>) -> bool {
        let YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded) = node.kind else {
            return false;
        };
        // An included one is written as its directive.
        if node.source().is_some() {
            return false;
        }
        let content = self.buf.get(self.root_content_start..).unwrap_or_default();
        let Ok(written) = std::str::from_utf8(content) else {
            return false;
        };

        let joins = || {
            let mut followed = fallible::copy_text(written)?;
            fallible::push_text(&mut followed, comment.sign())?;
            fallible::push_text(&mut followed, comment.text)?;
            fallible::push_char(&mut followed, '\n')?;

            let alone = crate::scanner::reread_block_scalar(written, -1)?;
            let with_comment = crate::scanner::reread_block_scalar(&followed, -1)?;
            Ok(alone.is_some() && alone != with_comment)
        };
        self.answered(joins())
    }

    /// The answer to a question about what to write. Without the memory to
    /// work it out, the output fails: what is written may not depend on how
    /// much memory there was.
    fn answered(&self, answer: Result<bool, OutOfMemory>) -> bool {
        answer.unwrap_or_else(|OutOfMemory| {
            self.buf.fail();
            false
        })
    }

    // -- Block mapping --

    /// Emit the `count` blank source lines recorded before a node or above a
    /// comment below one, preserving the author's section spacing on re-emit,
    /// with the `whitespace` on them (see [`BlankRun`](super::ast::BlankRun)).
    ///
    /// Not right after a keep-chomped block scalar (`|+`): there they would be
    /// read back as its trailing empty lines. In the source such lines belong
    /// to the scalar; a node can still record some when its own line is not
    /// where its entry starts (`? !t`, the blank lines, then the key).
    ///
    /// Any other block scalar replayed from its source brings the blank lines
    /// that stood below it. After an edit took out what was in between, those
    /// went along with that: only the ones counted here are written.
    ///
    /// Right after a block scalar of any kind they are written empty: a line of
    /// spaces and tabs there can be read as a line of its text.
    fn emit_blank_before(&mut self, count: u32, whitespace: &str) {
        if count == 0 || self.follows_keep_chomped_scalar() {
            return;
        }
        let whitespace = if self.only_line_break_since(self.block_scalar_end) {
            ""
        } else {
            whitespace
        };

        if self.replayed_scalar_end == Some(self.buf.len()) {
            self.drop_blank_lines_at_end();
            self.keep_scalar_ends_within_text();
        }
        self.emit_blank_lines(count, whitespace);
    }

    /// Emit a run of blank lines at the edge of a document, as
    /// [`emit_blank_before`](Self::emit_blank_before) does.
    fn emit_blank_run(&mut self, blank_lines: &BlankRun) {
        self.emit_blank_before(blank_lines.count, &blank_lines.whitespace);
    }

    /// Emit the blank lines the document `node`, just written, ends with,
    /// above the next one.
    fn emit_closing_blank_lines(&mut self, node: &YamlNode) {
        if let Some(spacing) = node.document_spacing() {
            self.emit_blank_run(&spacing.closing);
        }
    }

    /// Note where the block scalar ends that the source text of `node`, just
    /// written, ends in. The emitter did not write that scalar itself, and the
    /// blank lines below it may not become part of it (see
    /// [`emit_blank_before`](Self::emit_blank_before)), nor the comment lines.
    fn note_block_scalar_at_end(&mut self, node: &YamlNode) {
        let written = self.buf.trim_ascii_end();
        let Some(scalar) = written_last_block_scalar(std::slice::from_ref(node), written) else {
            return;
        };

        let text_end = Some(self.buf.len());
        self.block_scalar_end = text_end;
        // A text that did not change stands in the column it was loaded in,
        // and a comment left of that ends it. The ones loaded below it are
        // there, and one that an edit brings, with a document set over the
        // next, may not go deeper. A new text can be in any column but the
        // first.
        let text_column = if place_modified(node) {
            None
        } else {
            loaded_text_column(scalar)
        };
        self.note_block_scalar(text_column.map_or(1, |column| column.max(1)));
        // The text has the header it was loaded with, also below a comment an
        // edit set. A text restyled into a block has the source of a plain or
        // quoted one, which is no header to read.
        let header_keeps = scalar
            .comments()
            .raw
            .is_some_and(|raw| raw.starts_with(['|', '>']) && block_header_keeps(raw));
        if header_keeps || keeps_line_breaks(scalar) {
            self.keep_chomped_end = text_end;
        } else {
            self.replayed_scalar_end = text_end;
        }
    }

    /// Emit the blank lines above the entry that `comments` are of.
    fn emit_blank_lines_above(&mut self, comments: CommentsView<'_>) {
        self.emit_blank_before(comments.blank_before, comments.whitespace_before);
    }

    /// Take the blank lines off the end of the buffer, down to the line break
    /// that ends the last line with text on it.
    fn drop_blank_lines_at_end(&mut self) {
        let ends_line = |text: &[u8]| matches!(text.last(), Some(b'\n' | b'\r'));

        while ends_line(&self.buf) {
            let line_break = if self.buf.ends_with(b"\r\n") { 2 } else { 1 };
            let without_last = self.buf.len() - line_break;
            if !ends_line(&self.buf[..without_last]) {
                return;
            }
            self.buf.truncate(without_last);
        }
    }

    /// Move the ends kept of the last block scalars back to where the text
    /// ends now, after blank lines were dropped from the end of one. An end
    /// left past the text would count everything written up to it as the line
    /// break that closes the scalar.
    fn keep_scalar_ends_within_text(&mut self) {
        let text_end = self.buf.len();

        for end in [&mut self.block_scalar_end, &mut self.keep_chomped_end] {
            *end = end.map(|end| end.min(text_end));
        }
        if let Some(above) = &mut self.reads_on {
            above.end = above.end.min(text_end);
        }
    }

    /// Write `count` blank lines, each with its line of `whitespace` while that
    /// has one. The cursor sits at the start of a line. Below a block scalar
    /// replayed from a source that ends its lines in a lone `\r`, a `\n` would
    /// be the second half of that line break.
    fn emit_blank_lines(&mut self, count: u32, whitespace: &str) {
        let line_break = match self.buf.last() {
            Some(b'\r') => b'\r',
            _ => b'\n',
        };
        let mut lines = whitespace.split('\n');
        for _ in 0..count {
            let blanks = lines.next().unwrap_or_default();
            self.buf.extend_from_slice(blanks.as_bytes());
            self.buf.push(line_break);
        }
    }

    /// End the line of the `key:` or `-` that introduces `node`, which goes
    /// on below it, with the blank lines the author left there.
    fn end_introducer_line(&mut self, node: &YamlNode) {
        self.close_introducer_line(node);
        self.emit_blank_lines_below_introducer(node);
    }

    /// Write the blank lines the author left below the line that introduces
    /// `node`.
    fn emit_blank_lines_below_introducer(&mut self, node: &YamlNode) {
        // They are between its anchor and tag, and written with those.
        if breaks_introducer_line(node) {
            return;
        }
        self.emit_blank_lines(
            node.blank_below_introducer(),
            node.whitespace_below_introducer(),
        );
    }

    /// End just the line that introduces `node`, with the blanks behind it. A
    /// comment written on the line has its own blanks.
    fn close_introducer_line(&mut self, node: &YamlNode) {
        let comment_on_line =
            self.inline_comment_written == Some(written_comments(node).identity());
        let replaced_by_properties =
            matches!(node.kind, YamlNodeKind::Null) && node.gained_properties();
        if !comment_on_line && !replaced_by_properties {
            // The ones behind the `:` or `-` are with the anchor and tag that
            // go on below it, and the last of these ends its own line.
            let blanks = if breaks_introducer_line(node) {
                node.blanks_behind_properties()
            } else {
                node.blanks_behind_introducer()
            };
            self.buf.extend_from_slice(blanks.as_bytes());
        }
        self.buf.push(b'\n');
    }

    fn emit_block_mapping(&mut self, pairs: &[(YamlNode, YamlNode)], indent: usize) {
        for (i, (key, val)) in pairs.iter().enumerate() {
            self.emit_blank_lines_above(key.comments());
            self.emit_comments_above_key(key, comment_behind_key(key), indent);
            self.write_indent(indent);
            self.emit_block_pair(key, val, place_in_mapping(pairs, i), indent);
        }
    }

    /// Emit a mapping whose first pair shares the line opened by a sequence
    /// dash (`- key: value`). `indent` is the key column.
    fn emit_block_mapping_after_dash(&mut self, pairs: &[(YamlNode, YamlNode)], indent: usize) {
        for (i, (key, val)) in pairs.iter().enumerate() {
            // The first pair shares the dash line: the caller has already left
            // the cursor at the key column, so do not re-indent it. Later pairs
            // open their own line.
            if i > 0 {
                self.emit_blank_lines_above(key.comments());
                self.emit_comments_above_key(key, comment_behind_key(key), indent);
                self.write_indent(indent);
            }
            self.emit_block_pair(key, val, place_in_mapping(pairs, i), indent);
        }
    }

    /// Emit one block mapping pair, the cursor at the key column: inline
    /// (`key: value`) where the key can be implicit, the explicit `? key` /
    /// `: value` form where it cannot (see [`key_needs_explicit`]). Whether a
    /// key is too long to be implicit shows only once it is written, so a key
    /// that turns out longer than that is written again in the explicit form.
    /// Taking the inline attempt back is safe: it only adds to the buffer. A
    /// key holding a comment or a block scalar, the parts that record what was
    /// written, already went explicit above.
    fn emit_block_pair(&mut self, key: &YamlNode, val: &YamlNode, place: PairPlace, indent: usize) {
        if key_needs_explicit(key, place.is_first) {
            self.emit_explicit_key_pair(key, val, place, indent);
            return;
        }

        let key_start = self.buf.len();
        let outer = std::mem::replace(&mut self.on_one_line, true);
        self.emit_inline_key(key, key.blanks_before_indicator(), indent);
        self.on_one_line = outer;
        if self.key_too_long(key_start) {
            self.buf.truncate(key_start);
            self.emit_explicit_key_pair(key, val, place, indent);
            return;
        }

        self.emit_value_after_implicit_key(val, indent);
    }

    /// Emit everything after the `:` of an implicit key: a value the author
    /// wrote on a line below the key stays below it.
    fn emit_value_after_implicit_key(&mut self, val: &YamlNode, indent: usize) {
        if self.goes_below_key(val) {
            self.emit_value_below_key(val, indent);
            self.emit_foot_left_behind(val, indent);
            return;
        }

        if let Some(source) = val.source() {
            if directive_goes_below_key(val) {
                let child = indent + self.step();
                self.emit_directive_value(val, source, child, DirectiveHead::AllBelowKey);
                return;
            }
        }
        self.emit_value_after_colon(val, indent);
    }

    /// Whether the mapping value `val` goes on a line of its own below its
    /// implicit key: the author wrote it there, or it has comment lines above
    /// it (`key:`, `# note`, `value`), which it holds as its head. A block
    /// collection writes its head itself, above its first entry, and a value
    /// below a comment on the key's line has its own way there.
    fn goes_below_key(&self, val: &YamlNode) -> bool {
        if val.source().is_some() || val.inline_before_value || val.is_filled_block_collection() {
            return false;
        }

        // An empty value has nothing to write on a line of its own.
        val.comments().head_below_key().next().is_some()
            || (val.starts_below_introducer()
                && !self.is_empty_entry(val)
                && !breaks_introducer_line(val))
    }

    /// Emit a value that goes below its key (see
    /// [`goes_below_key`](Self::goes_below_key)) on a line of its own, under
    /// the comment lines between the two. The cursor sits just past the `:`.
    /// Its anchor and tag stay on the line they were written on.
    fn emit_value_below_key(&mut self, val: &YamlNode, indent: usize) {
        let child = indent + self.loaded_step(val).unwrap_or(self.step());
        let empty = self.is_empty_entry(val);
        self.emit_properties_on_introducer(val, indent);
        // An empty value has nothing below the comments to carry its own.
        if empty {
            self.emit_inline_comment(val.comments());
        }
        self.end_introducer_line(val);
        let (line_indent, blanks) = self.line_start(val, indent, child);
        for comment in val.comments().head_below_key() {
            self.emit_head_comment(comment, line_indent);
        }
        if empty {
            self.emit_properties_below_introducer(val, indent, child);
            return;
        }
        self.write_indent(line_indent);
        self.buf.extend_from_slice(blanks.as_bytes());
        if val.properties_below_introducer() {
            self.emit_anchor_tag(val, indent + 1);
        }
        self.continuation_floor = indent + 1;
        self.emit_inline_content(val, child);
        self.emit_behind_value(val.comments());
        self.end_line();
    }

    /// Whether the key [`emit_inline_key`](Self::emit_inline_key) wrote from
    /// `key_start` on, its `:` last, is too long to read back as an implicit
    /// key, so it needs the explicit `? key` form.
    fn key_too_long(&self, key_start: usize) -> bool {
        // Without memory left the `:` may be missing.
        let before_colon = self.buf.len().saturating_sub(1);
        let key = self.buf.get(key_start..before_colon).unwrap_or_default();
        crate::emit_util::exceeds_implicit_key_limit(key)
    }

    /// Write a mapping key that shares its line with the `:` after it, with
    /// its properties and that `:` (`!t &a key:`): an implicit key in a block
    /// or flow mapping, or a flow key after its `? `. A key that was empty in
    /// its source is written empty again (`: value`, `!t : value`).
    ///
    /// An alias key needs a space before the `:`: anchor and alias names may
    /// contain `:` (the scanner is spec-strict here, per the YAML test suite's
    /// W5VH), so a glued `*id001:` would scan as the alias "id001:" and the
    /// document could not reload.
    ///
    /// `before_colon` are the blanks the source has in front of the `:`
    /// (`a : 1`, `{a : 1}`).
    fn emit_inline_key(&mut self, key: &YamlNode, before_colon: &str, indent: usize) {
        let opens_line = self.emit_inline_key_alone(key, indent);

        if before_colon.is_empty() && matches!(key.kind, YamlNodeKind::Alias(_)) {
            self.buf.push(b' ');
        } else if !reads_only_before_colon(key, opens_line) {
            self.emit_flow_blanks(before_colon);
        }
        self.buf.push(b':');
    }

    /// Write a mapping key on its line, without the `:` behind it. Returns
    /// whether its text, behind its anchor and tag, starts a line at column 0.
    fn emit_inline_key_alone(&mut self, key: &YamlNode, indent: usize) -> bool {
        self.emit_anchor_tag(key, self.continuation_floor);
        let opens_line = self.at_line_start();
        if !is_loaded_empty_key(key) {
            let outer = self.key_before_colon.replace(key as *const YamlNode);
            self.emit_key(key, indent);
            self.key_before_colon = outer;
        }

        opens_line
    }

    /// Emit one mapping pair in explicit `?`/`:` block form, for a complex key
    /// that has no valid inline rendering (see [`key_needs_explicit`]).
    ///
    /// An entry the source wrote without its `:` (`? key`) still has none, and
    /// a comment its value holds goes behind the key then.
    fn emit_explicit_key_pair(
        &mut self,
        key: &YamlNode,
        val: &YamlNode,
        place: PairPlace,
        indent: usize,
    ) {
        // A block mapping key goes straight back into `emit_block_mapping`,
        // past the other descent gateways, and keys nest as deep as the input
        // does. See [`crate::stack`].
        crate::stack::guard(|| self.emit_explicit_key_pair_inner(key, val, place, indent))
    }

    fn emit_explicit_key_pair_inner(
        &mut self,
        key: &YamlNode,
        val: &YamlNode,
        place: PairPlace,
        indent: usize,
    ) {
        let without_colon = goes_without_value_indicator(key, val, place);
        let comments_behind_key = without_colon.then(|| val.comments());

        // The cursor already sits at the key column (the caller wrote the
        // indentation or a `- ` dash). Emit `? <key>` then `: <value>`, with both
        // indicators at `indent` and the key/value blocks one configured step
        // deeper (so `OPT_INDENT_4` applies to a represented block-collection key).
        self.buf.push(b'?');
        if let Some(column) = self.column_behind_indicator(key, indent) {
            self.emit_collection_behind_indicator(key, indent, column);
        } else {
            self.emit_key_behind_question_mark(key, comments_behind_key, indent);
        }
        if without_colon {
            // A comment below goes with the next entry, whatever column it is
            // in: a collection that is a key has none below its last entry.
            self.reads_on = self.reads_on.and_then(ReadsOn::text_at_end);
            self.emit_foot_left_behind(val, indent);
            return;
        }

        // The comments written between the key and the `:` are the value's head
        // (`? a`, `# note`, `: 1`). They go back above the `:`, where they were.
        for comment in head_above_colon(val) {
            self.emit_head_comment(comment, indent);
        }
        self.write_indent(indent);
        self.buf.push(b':');
        if let Some(child) = self.column_behind_indicator(val, indent) {
            self.emit_collection_behind_indicator(val, indent, child);
            self.emit_foot(val.comments(), child);
            self.note_block_collection(val, indent, child);
        } else {
            self.emit_value_after_colon(val, indent);
        }
    }

    /// Write the explicit key `key` behind its `?` at `indent`, the cursor
    /// just past that `?`: a block collection on the lines below, anything
    /// else on its line. `comments` are those of a value left out with its `:`,
    /// of which the inline one ends the line of the key.
    fn emit_key_behind_question_mark(
        &mut self,
        key: &YamlNode,
        comments: Option<CommentsView<'_>>,
        indent: usize,
    ) {
        let inline_comment = comments.filter(|comments| comments.inline.is_some());
        let child = indent + self.step();
        match &key.kind {
            YamlNodeKind::Mapping(m) if key.style == NodeStyle::Block && !m.is_empty() => {
                self.emit_anchor_tag_compact(key, Some(indent + 1));
                self.buf.push(b'\n');
                let map_indent = indent + self.loaded_step(key).unwrap_or(self.step());
                self.emit_block_mapping(m, map_indent);
            }
            YamlNodeKind::Sequence(s) if key.style == NodeStyle::Block && !s.is_empty() => {
                // A loaded key keeps its dashes where they were, also at the
                // `?`'s own column, as a mapping value's sequence does: YAML
                // allows both (test-suite case 6PBE). A key built in code, or
                // one emitted with indented sequences asked for, goes one step
                // in.
                let seq_indent = if let Some(offset) = self.loaded_indentation(key) {
                    indent + offset
                } else if !key.synthetic
                    && !self.dump.indent_sequences
                    && (key.span.column as usize) <= indent
                {
                    indent
                } else {
                    child
                };
                self.emit_anchor_tag_compact(key, Some(indent + 1));
                self.buf.push(b'\n');
                self.emit_block_sequence(s, seq_indent);
            }
            // A key empty in its source stays empty: a bare `?`, or its
            // properties alone (`? !t`), with no space left at the line end.
            // So does a tagged null built in code, which has no other form.
            _ if is_loaded_empty_key(key) || is_property_only_null(key) => {
                self.emit_anchor_tag_compact(key, Some(indent + 1));
                if let Some(comments) = inline_comment {
                    self.emit_inline_comment(comments);
                } else {
                    // The blanks behind its properties end the line of the `?`.
                    let blanks = key.blanks_behind_introducer();
                    self.buf.extend_from_slice(blanks.as_bytes());
                }
                self.buf.push(b'\n');
            }
            // A block scalar (literal/folded) key, plus any other inline content
            // (a flow collection, a scalar the author wrote as `? key`). A block
            // scalar opens on the `? ` line and indents its body under the key.
            _ => {
                self.buf.push(b' ');
                self.emit_anchor_tag(key, indent + 1);
                self.continuation_floor = indent + 1;
                self.emit_key(key, indent + self.step());
                if let Some(comments) = inline_comment {
                    self.emit_inline_comment(comments);
                } else {
                    self.emit_blanks_behind_value(key.comments());
                }
                self.end_line();
            }
        }
    }

    /// The column of the block collection `node`, an explicit key at `indent`
    /// or its value, when it opens on the line of its `?` or `:`
    /// (`: name: value`), as it was loaded. `None` for one that goes below it:
    /// one an edit added, and one with something that has no place on that
    /// line, such as an anchor, a tag or comment lines above its first entry.
    fn column_behind_indicator(&self, node: &YamlNode, indent: usize) -> Option<usize> {
        // What stands for a `!secret` or `!include` is written as that
        // directive, never as the collection it was read as.
        if node.source().is_some() || !node.compact || !node.is_filled_block_collection() {
            return None;
        }
        // Two columns in at least: the indicator and a space stand in front.
        let step = self.loaded_indentation(node).filter(|&step| step >= 2)?;

        let comments = node.comments();
        let holds_the_line_open = node.anchor().is_some()
            || node.tag().is_some()
            || comments.inline.is_some()
            || !comments.head.is_empty()
            || node.blank_below_introducer() > 0;
        let first_entry_has_comments = match &node.kind {
            YamlNodeKind::Mapping(pairs) => pairs.first().is_some_and(|(key, _)| {
                !key.comments().head.is_empty() || comment_behind_key(key).is_some()
            }),
            YamlNodeKind::Sequence(items) => items
                .first()
                .is_some_and(|item| !self.head_above_dash(item).is_empty()),
            _ => false,
        };
        if holds_the_line_open || first_entry_has_comments {
            return None;
        }

        Some(indent + step)
    }

    /// Write the block collection `node` with its first entry on the line of
    /// the `?` or `:` in front of it, the cursor just past that indicator, and
    /// its entries at `column`. See
    /// [`column_behind_indicator`](Self::column_behind_indicator).
    fn emit_collection_behind_indicator(&mut self, node: &YamlNode, indent: usize, column: usize) {
        self.write_indent(column - indent - 1);
        match &node.kind {
            YamlNodeKind::Mapping(pairs) => self.emit_block_mapping_after_dash(pairs, column),
            YamlNodeKind::Sequence(items) => self.emit_block_sequence_after_dash(items, column),
            _ => {}
        }
    }

    /// Emit everything after a mapping key's colon.
    fn emit_value_after_colon(&mut self, val: &YamlNode, indent: usize) {
        // Grow the native stack on demand so emitting a deeply nested document
        // cannot overflow a small thread stack; this is one of the per-level
        // descent gateways. See [`crate::stack`].
        crate::stack::guard(|| self.emit_value_after_colon_inner(val, indent));
        self.emit_foot_left_behind(val, indent);
    }

    /// Emit the comments below `node`, an entry at `indent`, when it is not
    /// the block collection that would write them below its own last entry.
    /// They are the ones of a block collection it replaced, and stay below the
    /// entry, at its column: read again, they are comments above what follows.
    fn emit_foot_left_behind(&mut self, node: &YamlNode, indent: usize) {
        if node.source().is_none() && !node.is_filled_block_collection() {
            self.emit_foot(node.comments(), indent);
        }
    }

    fn emit_value_after_colon_inner(&mut self, val: &YamlNode, indent: usize) {
        let child = indent + self.step();
        if let Some(source) = val.source() {
            self.emit_directive_value(val, source, child, DirectiveHead::MarkedBelow);
            return;
        }
        match &val.kind {
            YamlNodeKind::Mapping(m) if val.style == NodeStyle::Block && !m.is_empty() => {
                // A loaded mapping is indented as it was, and one an edit added
                // as the document's own are.
                let step = self.loaded_step(val).or(self.laid_out(val).step);
                let child = indent + step.unwrap_or(self.step());
                self.emit_properties_on_introducer(val, indent);
                self.emit_inline_comment(val.comments());
                self.end_introducer_line(val);
                self.emit_head(val.comments(), child);
                let properties_indent = self.loaded_properties_column(val, child);
                let column = properties_indent.unwrap_or(child);
                self.emit_properties_below_introducer(val, indent, column);
                self.emit_block_mapping(m, child);
                // A trailing comment block at the end of the mapping, indented
                // with its keys.
                self.emit_foot(val.comments(), child);
                self.note_block_collection(val, indent, child);
            }
            YamlNodeKind::Sequence(s) if val.style == NodeStyle::Block && !s.is_empty() => {
                self.emit_properties_on_introducer(val, indent);
                self.emit_inline_comment(val.comments());
                self.end_introducer_line(val);
                // Preserve the source's block-sequence indentation. YAML allows a
                // sequence under a key to sit at the key's own column (the
                // "compact" style, ubiquitous in Home Assistant configs) or
                // indented any distance further. The composer records that
                // distance, so re-emit it as written instead of always
                // indenting (which would reflow every list).
                // On the dump path (`represent`), synthetic sequences have no
                // source column, so indent a step under the key (the PyYAML style)
                // instead of the flush default, unless indentless is requested
                // (`OPT_INDENTLESS_SEQUENCES`), which aligns the dashes with the
                // key's own column, matching the fast encoder. A tagged sequence
                // always indents under its tag even in indentless mode (as the
                // fast path does): the tag sits on the line above, so flush dashes
                // would not bind to it and the tag would be lost on reload.
                let seq_indent = if self.dump.indent_sequences {
                    if self.dump.indentless && val.tag().is_none() {
                        indent
                    } else {
                        child
                    }
                } else if let Some(offset) = self.laid_out(val).sequence_offset {
                    // One an edit added sits as the document's own lists do.
                    if offset == 0 && val.tag().is_some() {
                        child
                    } else {
                        indent + offset
                    }
                } else if let Some(offset) = self.loaded_indentation(val) {
                    indent + offset
                } else if val.serial() != 0 || (val.span.column as usize) <= indent {
                    // So does one an edit added to a document without lists.
                    // Its own column, if it has one, is that of a bracket.
                    indent
                } else {
                    child
                };
                self.emit_head(val.comments(), seq_indent);
                // Properties stand above the dashes, and bind to the list from
                // further in than its key when those are in the key's column.
                let properties_indent = match self.loaded_properties_column(val, seq_indent) {
                    Some(column) => column,
                    None if seq_indent > indent => seq_indent,
                    None => child,
                };
                self.emit_properties_below_introducer(val, indent, properties_indent);
                self.emit_block_sequence(s, seq_indent);
                // A trailing comment block at the end of the sequence, aligned
                // with its dashes.
                self.emit_foot(val.comments(), seq_indent);
                self.note_block_collection(val, indent, seq_indent);
            }
            // A `key:` with no value (see [`is_empty_entry`](Self::is_empty_entry)).
            // A synthetic null styled `null`/`~` falls through to the inline arm
            // below. Any tag and/or anchor is kept as bare properties
            // (`key: !x`, `key: !x &id001`, `key: &id001`), never collapsed to
            // `key:` (which drops them) nor expanded to `key: !x null` (which
            // reloads as the string "null" rather than an empty value); this
            // matches the fast path and keeps a shared tagged empty value
            // lossless under aliasing.
            _ if self.is_empty_entry(val) => {
                let properties_indent = self.loaded_step(val).map_or(child, |step| indent + step);
                self.emit_empty_entry(val, indent, child, properties_indent);
            }
            // A value the author wrote below its key, with a comment left on the
            // key line (`key: # note`). Keep both where they were: pushing the
            // comment past the value would move it onto a line it was never on.
            _ if val.inline_before_value => {
                self.continuation_floor = indent + 1;
                let child = indent + self.loaded_step(val).unwrap_or(self.step());
                self.emit_value_below_introducer(val, indent, child);
            }
            _ => {
                self.emit_value_pad(val);
                self.emit_anchor_tag(val, indent + 1);
                self.continuation_floor = indent + 1;
                // A block-scalar value's body sits one step past the key, matching
                // the fast encoder (`emit_literal_block(s, indent + step())`).
                self.emit_inline_content(val, indent + self.step());
                self.emit_behind_value(val.comments());
                // Block scalars already end with their own newline(s).
                self.end_line();
            }
        }
    }

    /// Emit the directive a value was resolved from, after its `key:` or `-`.
    /// Its own comments keep their layout: one on the introducer line
    /// (`key: # note`) stays there, with the directive and any comments written
    /// between the two on the lines below at `indent`, as for any other value
    /// (see [`emit_value_below_introducer`](Self::emit_value_below_introducer)).
    /// One the author wrote below a bare introducer stays below it.
    ///
    /// Comment lines below a bare introducer hold the directive below them as
    /// well (`key:`, `# note`, `!include file`). `head` says which of its head
    /// comments stand there.
    fn emit_directive_value(
        &mut self,
        node: &YamlNode,
        source: &IncludeSource,
        indent: usize,
        head: DirectiveHead,
    ) {
        let comments = written_comments(node);
        let lines_below: Vec<&HeadComment> = match head {
            DirectiveHead::AllBelowKey => comments.head_below_key().collect(),
            DirectiveHead::MarkedBelow => comments.head_below_introducer().collect(),
        };

        if comments.opens_below_introducer()
            || !lines_below.is_empty()
            || node.starts_below_introducer()
        {
            // Below a bare key or dash the inline comment is the directive's own.
            let comment_on_introducer = comments.inline_before_value;
            if comment_on_introducer {
                self.emit_inline_comment(comments);
            }
            self.end_introducer_line(node);
            for comment in lines_below {
                self.emit_head_comment(comment, indent);
            }
            self.write_indent(indent);
            self.emit_directive(node, source);
            if comment_on_introducer {
                self.emit_blanks_behind_value(comments);
            } else {
                self.emit_behind_value(comments);
            }
        } else {
            self.buf.push(b' ');
            self.emit_directive(node, source);
            self.emit_behind_value(comments);
        }
        self.buf.push(b'\n');
    }

    /// Emit a value that sits on the line(s) below its introducer, in the entry
    /// at `entry_column`, after the
    /// comment the author left on the `key:`/`-` line itself, if any. The cursor
    /// sits just past that introducer; the comment closes the line, any standalone
    /// comments between the two follow, then the value at `indent`.
    fn emit_value_below_introducer(&mut self, val: &YamlNode, entry_column: usize, indent: usize) {
        // An anchor or tag stays where the author wrote it: on the introducer
        // line, ahead of the comment (`key: &a # note`), or below it, in front
        // of the value. It binds to the value either way, but moving it to the
        // other line is a reflow this path exists to avoid.
        self.emit_properties_on_introducer(val, entry_column);
        // Below a bare dash the inline comment is the value's own, behind it.
        let comment_on_introducer = val.inline_before_value;
        if comment_on_introducer {
            self.emit_inline_comment(val.comments());
        }
        self.end_introducer_line(val);
        // Only the comments written below the introducer: a sequence item's own
        // caller has already emitted the ones above its `-`, and a mapping value
        // has none there (they belong to the key, which was walked first).
        let (line_indent, blanks) = self.line_start(val, entry_column, indent);
        for comment in val.comments().head_below_introducer() {
            self.emit_head_comment(comment, line_indent);
        }
        self.write_indent(line_indent);
        self.buf.extend_from_slice(blanks.as_bytes());
        if val.properties_below_introducer() {
            self.emit_anchor_tag(val, entry_column + 1);
        }
        self.emit_inline_content(val, indent);
        if comment_on_introducer {
            self.emit_blanks_behind_value(val.comments());
        } else {
            self.emit_behind_value(val.comments());
        }
        self.end_line();
    }

    /// Finish an empty entry (`key: !t # note`, `- &a`) at `entry_column` on its
    /// introducer's line. The cursor sits just past the `:` or `-`. Head comments the author
    /// wrote below that line follow it at `indent`, where the value would have
    /// started, and an anchor and tag on a line of their own at
    /// `properties_indent`.
    fn emit_empty_entry(
        &mut self,
        node: &YamlNode,
        entry_column: usize,
        indent: usize,
        properties_indent: usize,
    ) {
        self.emit_properties_on_introducer(node, entry_column);
        self.emit_inline_comment(node.comments());
        self.close_introducer_line(node);
        let introducer_line_end = self.buf.len();
        self.emit_blank_lines_below_introducer(node);
        let below_blank_lines = self.buf.len();

        // The comments are counted from the spaces that line starts with.
        let indent = match self.line_start(node, entry_column, properties_indent) {
            (_, "") => indent,
            (line_indent, _) => line_indent,
        };
        // Those below a bare dash went above it, see `emit_head_above_dash`.
        if node.inline_before_value {
            for comment in node.comments().head_below_introducer() {
                self.emit_head_comment(comment, indent);
            }
        }
        // An empty value has no header left to write these behind.
        for comment in node.comments().head_behind_header() {
            self.emit_comment_line(comment.written(), indent);
        }
        self.emit_properties_below_introducer(node, entry_column, properties_indent);

        // With nothing written below them, the blank lines would be the next
        // entry's.
        if self.buf.len() == below_blank_lines {
            self.buf.truncate(introducer_line_end);
        }
    }

    /// Ensure the buffer ends with exactly one newline (block scalars emit
    /// their own trailing newlines; plain scalars do not). A block scalar
    /// replayed from a source that ends its lines in a lone `\r` ends in one:
    /// a `\n` after it would be a line break of its own, an extra line under
    /// keep chomping.
    fn end_line(&mut self) {
        if !matches!(self.buf.last(), Some(b'\n' | b'\r')) {
            self.buf.push(b'\n');
        }
    }

    /// Whether nothing but the line break closing its last line was written
    /// since a keep-chomped block scalar (see
    /// [`keep_chomped_end`](Self::keep_chomped_end)).
    fn follows_keep_chomped_scalar(&self) -> bool {
        self.only_line_break_since(self.keep_chomped_end)
    }

    /// Whether nothing but the line break closing its last line was written
    /// since a block scalar that ended at `end`.
    fn only_line_break_since(&self, end: Option<usize>) -> bool {
        // Without memory left the text can end before `end`.
        end.is_some_and(|end| {
            let written_since = self.buf.get(end..).unwrap_or_default();
            written_since.len() <= 1 && written_since.iter().all(|&byte| byte == b'\n')
        })
    }

    /// Whether the next byte written starts a line at column 0. A byte order
    /// mark at the head of the stream is not content, so the line after it
    /// still starts there. Looks at the last byte only, as this runs for every
    /// plain scalar written.
    fn at_line_start(&self) -> bool {
        match self.buf.last() {
            None | Some(b'\n' | b'\r') => true,
            Some(_) => *self.buf == *BOM,
        }
    }

    // -- Block sequence --

    fn emit_block_sequence(&mut self, items: &[YamlNode], indent: usize) {
        for item in items {
            self.emit_blank_lines_above(written_comments(item));
            self.emit_head_above_dash(item, indent);
            self.write_indent(indent);
            self.emit_sequence_item_body(item, indent);
        }
    }

    /// Emit the standalone comments that precede a sequence item's `-`. An item
    /// whose dash line ends in a comment (`- # note`) holds its head comments
    /// *below* that dash instead, where the author wrote them, so they are left
    /// to [`emit_head_below_dash`](Self::emit_head_below_dash).
    ///
    /// The first item of a compact nested sequence (`- - 1`) has its dash on
    /// this item's line, so the comments above that dash go above this one
    /// too. Read again, they are this item's.
    fn emit_head_above_dash(&mut self, item: &YamlNode, indent: usize) {
        let mut on_this_line = Some(item);
        while let Some(node) = on_this_line {
            let comments = written_comments(node);
            if self.keeps_head_below_dash(node) {
                for comment in comments_above_open_dash(comments) {
                    self.emit_head_comment(comment, indent);
                }
            } else {
                self.emit_head(comments, indent);
            }
            on_this_line = compact_first_item(node);
        }
    }

    /// The comments [`emit_head_above_dash`](Self::emit_head_above_dash)
    /// writes for `item`.
    fn head_above_dash<'n>(&self, item: &'n YamlNode) -> Vec<&'n HeadComment> {
        let mut above = Vec::new();
        let mut on_this_line = Some(item);
        while let Some(node) = on_this_line {
            let comments = written_comments(node);
            if self.keeps_head_below_dash(node) {
                above.extend(comments_above_open_dash(comments));
            } else {
                above.extend(comments.head);
            }
            on_this_line = compact_first_item(node);
        }

        above
    }

    /// Whether the comments `item` had below its dash stay there. An empty
    /// item has nothing below its dash to hold comment lines there: read back,
    /// they would be the next entry's. Without a comment on the dash they go
    /// above it, with the rest.
    fn keeps_head_below_dash(&self, item: &YamlNode) -> bool {
        let comments = written_comments(item);
        let nothing_below_dash =
            !comments.inline_before_value && item.source().is_none() && self.is_empty_entry(item);

        comments.opens_below_introducer() && !nothing_below_dash
    }

    /// The counterpart: emit the head comments an item carries *below* its dash,
    /// on the lines between that dash and the item's own content.
    fn emit_head_below_dash(&mut self, item: &YamlNode, indent: usize) {
        if item.comments().opens_below_introducer() {
            for comment in item.comments().head_below_introducer() {
                self.emit_head_comment(comment, indent);
            }
        }
    }

    /// Emit a block sequence whose first item shares the line opened by a parent
    /// sequence dash (`- - 1`, the compact nested form). The cursor already sits
    /// just past the parent `- `, so the first item is not re-indented; later
    /// items open their own line at `indent`.
    fn emit_block_sequence_after_dash(&mut self, items: &[YamlNode], indent: usize) {
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                self.emit_blank_lines_above(written_comments(item));
                self.emit_head_above_dash(item, indent);
                self.write_indent(indent);
            }
            self.emit_sequence_item_body(item, indent);
        }
    }

    /// Emit one block-sequence item starting at the `-` (the caller has written
    /// any indentation). `indent` is the dash column.
    fn emit_sequence_item_body(&mut self, item: &YamlNode, indent: usize) {
        // A per-level descent gateway for block sequence items; grow the stack on
        // demand so deep nesting cannot overflow a small thread stack. See
        // [`crate::stack`].
        crate::stack::guard(|| self.emit_sequence_item_body_inner(item, indent));
        self.emit_foot_left_behind(item, indent);
    }

    fn emit_sequence_item_body_inner(&mut self, item: &YamlNode, indent: usize) {
        let child = indent + STEP;
        self.buf.push(b'-');
        if let Some(source) = item.source() {
            self.emit_directive_value(item, source, child, DirectiveHead::MarkedBelow);
            return;
        }
        // A bare `-` (an empty entry) re-emits as a bare `-`: a loaded null
        // (originally written `-`, not `- null`), or a synthetic null whose
        // style is empty. An explicit `- null`/`- ~` is a scalar, not a null
        // node, so it falls through and keeps its spelling. Any tag and/or anchor
        // is kept as bare properties (`- !x`, `- !x &id001`, `- &id001`), never
        // expanded to `- !x null` (which reloads as the string "null" rather than
        // an empty value); this matches the fast path and keeps a shared tagged
        // empty item lossless under aliasing.
        if self.is_empty_entry(item) {
            let properties_indent = self.loaded_step(item).map_or(child, |step| indent + step);
            self.emit_empty_entry(item, indent, child, properties_indent);
            return;
        }
        match &item.kind {
            YamlNodeKind::Mapping(m) if item.style == NodeStyle::Block && !m.is_empty() => {
                let has_properties = item.anchor().is_some() || item.tag().is_some();
                let default_step = if has_properties { self.step() } else { STEP };
                let child = indent + self.loaded_step(item).unwrap_or(default_step);
                if has_properties {
                    // An anchored/tagged block mapping carries its marker on the
                    // dash line, then breaks to the indented keys. Emitting it
                    // inline (`- &a key: value`) would bind the marker to the
                    // first key rather than the mapping. The body indents by the
                    // configured step (like the fast path, which routes a tagged
                    // item through `emit_value_after_colon`), not the fixed +2 of
                    // the compact inline form below.
                    self.emit_properties_on_introducer(item, indent);
                    self.emit_inline_comment(item.comments());
                    self.end_introducer_line(item);
                    self.emit_head_below_dash(item, child);
                    let properties_indent = self.loaded_properties_column(item, child);
                    let column = properties_indent.unwrap_or(child);
                    self.emit_properties_below_introducer(item, indent, column);
                    self.emit_block_mapping(m, child);
                } else if item.comments().inline.is_some()
                    || item.comments().opens_below_introducer()
                    || item.blank_below_introducer() > 0
                    || self.loaded_below_its_dash(item)
                {
                    // A comment closing the dash line (`- # note`) keeps the
                    // first key off it, so the mapping opens on the next line at
                    // the item indent instead of sharing the dash. The placement
                    // flag holds this open after the comment itself is cleared,
                    // so the head comments below the dash keep their home. Blank
                    // lines below a bare dash hold it open as well, and a
                    // mapping that was loaded below one stays there.
                    self.emit_inline_comment(item.comments());
                    self.end_introducer_line(item);
                    self.emit_head_below_dash(item, child);
                    self.emit_block_mapping(m, child);
                } else if !m[0].0.comments().head.is_empty()
                    || comment_behind_key(&m[0].0).is_some()
                {
                    // The comment lines of the first key go above it, which
                    // they only can below the dash. A key copied in from
                    // elsewhere has them: a block scalar brings the comments
                    // below its introducer, and the one behind its header
                    // when that line holds the introducer's. Any other key
                    // brings the comment it had behind it.
                    self.buf.push(b'\n');
                    self.emit_block_mapping(m, child);
                } else {
                    self.write_indent(child - indent - 1);
                    self.emit_block_mapping_after_dash(m, child);
                }
                // A trailing comment block at the end of this item's mapping.
                self.emit_foot(item.comments(), child);
                self.note_block_collection(item, indent, child);
            }
            YamlNodeKind::Sequence(s) if item.style == NodeStyle::Block && !s.is_empty() => {
                let child = indent + self.loaded_step(item).unwrap_or(STEP);
                if item.anchor().is_some() || item.tag().is_some() {
                    // An anchored/tagged nested block sequence carries its marker
                    // on the dash line, then breaks to the indented items (the
                    // compact `- -` form cannot hold a leading `&anchor`/tag).
                    // New items sit two columns past the dash (the fast path's
                    // fixed offset), unlike a mapping item above.
                    self.emit_properties_on_introducer(item, indent);
                    self.emit_inline_comment(item.comments());
                    self.end_introducer_line(item);
                    self.emit_head_below_dash(item, child);
                    let properties_indent = self.loaded_properties_column(item, child);
                    let column = properties_indent.unwrap_or(child);
                    self.emit_properties_below_introducer(item, indent, column);
                    self.emit_block_sequence(s, child);
                } else if compact_first_item(item).is_some() {
                    // A compact nested sequence (`- - 1`) keeps its first item on
                    // this dash line; otherwise it breaks to the next, indented.
                    self.write_indent(child - indent - 1);
                    self.emit_block_sequence_after_dash(s, child);
                } else {
                    // As for a mapping item, a comment closing the dash line
                    // stays there and the nested items open below it.
                    self.emit_inline_comment(item.comments());
                    self.end_introducer_line(item);
                    self.emit_head_below_dash(item, child);
                    self.emit_block_sequence(s, child);
                }
                // A trailing comment block at the end of this item's sequence.
                self.emit_foot(item.comments(), child);
                self.note_block_collection(item, indent, child);
            }
            // An item written below its `-`, perhaps with a comment left on the
            // dash line or comment lines in between; all keep their place (see
            // the mapping-value arm).
            _ if item.comments().opens_below_introducer()
                || (item.starts_below_introducer() && !breaks_introducer_line(item)) =>
            {
                self.continuation_floor = indent + 1;
                let child = indent + self.loaded_step(item).unwrap_or(STEP);
                self.emit_value_below_introducer(item, indent, child);
            }
            _ => {
                self.emit_value_pad(item);
                self.emit_anchor_tag(item, indent + 1);
                self.continuation_floor = indent + 1;
                self.emit_inline_content(item, child);
                self.emit_behind_value(item.comments());
                self.end_line();
            }
        }
    }

    // -- Inline content (scalars, aliases, flow collections) --

    /// Emit a node's value content with no surrounding indentation, head
    /// comment, or trailing newline. `indent` positions block scalar bodies.
    fn emit_inline_content(&mut self, node: &YamlNode, indent: usize) {
        // The per-level descent gateway for flow collections; grow the stack on
        // demand so deep nesting cannot overflow a small thread stack. See
        // [`crate::stack`].
        crate::stack::guard(|| self.emit_inline_content_inner(node, indent))
    }

    fn emit_inline_content_inner(&mut self, node: &YamlNode, indent: usize) {
        match &node.kind {
            // A null written as its properties alone leaves nothing here: the
            // space after its tag or anchor already separates it from the `,`,
            // `:` or `]` that follows (`[!t , a]`, `!t : a`).
            YamlNodeKind::Null => {
                if let Some(token) = self.null_token(node) {
                    self.buf.extend_from_slice(token);
                }
            }
            YamlNodeKind::Scalar(value, style) => {
                // An unedited block scalar replays its verbatim source, which
                // keeps the author's layout: where a folded block's lines broke
                // cannot be rebuilt from its value. So does a plain or quoted
                // scalar the author spread over several lines. Either only as
                // long as those lines still hold it where it is written.
                let before_colon = self.key_before_colon == Some(node as *const YamlNode);
                if let Some(raw) = node.comments().raw {
                    if replays_its_source(node, raw)
                        && self.raw_replay_fits(raw, value, *style, before_colon)
                    {
                        // Only a block scalar's source ends in its own line
                        // break; a flow scalar's always stops at its last
                        // character, and the line break after it is the
                        // emitter's to write.
                        let block = matches!(style, ScalarStyle::Literal | ScalarStyle::Folded);
                        if block {
                            self.replay_block_scalar(node, raw);
                        } else {
                            self.replay_text_lines(node, raw);
                        }
                        if block && block_header_keeps(raw) {
                            self.keep_chomped_end = Some(self.buf.len());
                        } else if block {
                            self.replayed_scalar_end = Some(self.buf.len());
                        }
                        if block {
                            self.block_scalar_end = Some(self.buf.len());
                            // A comment left of the text ends it, so only one
                            // at its column or further in would be read into it.
                            let floor = self.continuation_floor;
                            let text_column = loaded_text_column(node).unwrap_or(floor);
                            self.note_block_scalar(text_column.max(floor));
                        }
                        if block && !raw.ends_with(['\n', '\r']) {
                            // Tracking this one replaces the previous one, so
                            // settle first whether that one was followed.
                            self.earlier_keep_followed |= self.tracked_keep_followed();
                            self.unterminated_raw_end = Some(self.buf.len());
                            self.unterminated_raw_keeps = block_header_keeps(raw);
                        }
                        return;
                    }
                }
                let keeps_raw_breaks = keeps_raw_yaml_11_breaks(node);
                match style {
                    ScalarStyle::Literal | ScalarStyle::Folded if self.flow_depth == 0 => {
                        self.emit_block_scalar(node, value, *style, indent, keeps_raw_breaks);
                    }
                    _ => {
                        self.emit_scalar(value, *style, before_colon, keeps_raw_breaks);
                        // A block scalar that got another style keeps the
                        // comment its header had behind it.
                        if self.flow_depth == 0 && !before_colon {
                            self.emit_comments_behind_header(node);
                        }
                    }
                }
            }
            YamlNodeKind::Alias(name) => {
                self.buf.push(b'*');
                self.buf.extend_from_slice(name.as_bytes());
            }
            YamlNodeKind::Sequence(items) => {
                self.emit_flow_sequence(node, items, indent);
            }
            YamlNodeKind::Mapping(pairs) => {
                self.emit_flow_mapping(node, pairs, indent);
            }
        }
    }

    /// Write the plain or quoted scalar `node` as its source `raw`, with the
    /// lines after its first where they continue it. In a flow collection and
    /// behind a `?` they move along with what they are in (see
    /// [`YamlNode::text_floor`]).
    fn replay_text_lines(&mut self, node: &YamlNode, raw: &str) {
        let moves_along = self.flow_depth > 0 || self.emitting_key;
        let loaded_floor = node.text_floor().filter(|_| moves_along);

        push_continuation_lines_at(&mut self.buf, raw, self.continuation_floor, loaded_floor);

        let ends_in_marker_line = [b"\n---", b"\r---", b"\n...", b"\r..."]
            .iter()
            .any(|line| self.buf.ends_with(*line));
        if ends_in_marker_line && self.flow_depth > 0 {
            self.marker_line_end = Some(self.buf.len());
        } else if ends_in_marker_line {
            // Nothing but the end of its line can follow.
            self.buf.insert(self.buf.len() - 3, b" ");
        }
    }

    /// Move a last line of a text that is a bare `---` or `...` in column 0
    /// (`[a`, `---]`) in by one column when what was written behind it makes
    /// it a document marker: a blank or a line break. The source had neither,
    /// but an edit, or a comment in the collection, can bring one. Called
    /// wherever that is sure to be written: in front of the next key, value or
    /// item, and behind the closing bracket.
    fn settle_marker_line(&mut self) {
        let Some(end) = self.marker_line_end.take() else {
            return;
        };

        let next = self.buf.get(end);
        if next.is_some_and(|next| matches!(next, b' ' | b'\t' | b'\n' | b'\r')) {
            self.buf.insert(end - 3, b" ");
        }
    }

    /// Write the block scalar `node` as its source `raw`, with the comments
    /// that go behind its header.
    ///
    /// The source holds the comment its header had. A scalar that took the
    /// comment of its introducer has none there (`key: # note` above `|`), and
    /// that one is written on the introducer's line. Where it has no such
    /// line, as a key (`? |`), the comment goes behind the header instead.
    ///
    /// With a comment from both, the header's is the one in the source. As a
    /// key it is a line above the scalar already, so the header is written
    /// without it, which leaves the place to the introducer's.
    fn replay_block_scalar(&mut self, node: &YamlNode, raw: &str) {
        let header_end = raw.find(['\n', '\r']).unwrap_or(raw.len());
        let (header, body) = raw.split_at(header_end);

        let comments = node.comments();
        let written_above = self.header_comments_settled == Some(comments.identity());
        match header.find('#') {
            Some(comment_start) if written_above => {
                let indicators = header[..comment_start].trim_end_matches([' ', '\t']);
                self.buf.extend_from_slice(indicators.as_bytes());
                self.emit_inline_comment(comments);
            }
            Some(_) => {
                self.buf.extend_from_slice(header.as_bytes());
                self.inline_comment_written = Some(comments.identity());
            }
            None => {
                self.buf.extend_from_slice(header.as_bytes());
                self.emit_inline_comment(comments);
            }
        }
        self.buf.extend_from_slice(body.as_bytes());
    }

    /// Whether a scalar's verbatim source can be replayed at the current output
    /// position. A multi-line plain or quoted scalar fits anywhere, with its
    /// continuation lines moved in where they have to be (see
    /// [`push_continuation_lines_at`]), but not in a key that has to stay on
    /// one line: an implicit key, other than a text in a flow mapping (see
    /// [`emit_flow_key`](Self::emit_flow_key)). The checks the plain arms of
    /// [`emit_scalar`](Self::emit_scalar) make before writing a value verbatim
    /// apply to its source just the same: a leading BOM, flow-unsafe text
    /// inside a flow collection, and text that does not read back as plain
    /// where it is written ([`plain_reads_back`], with the same column-0 rule).
    /// `before_colon` says it is a key with its `:` right behind it. Two of its
    /// arms have no counterpart: a line break in the value is what the
    /// replayed source lines hold, and the dump width only shapes synthetic
    /// nodes, which have no source to replay. A quoted scalar's quotes protect
    /// its content, so it always fits.
    ///
    /// A block scalar keeps its body lines at their source columns too, and
    /// what they mean depends on the indentation of the node holding it: the
    /// content must sit deeper than that node, and an indentation indicator in
    /// the header (`|2`) counts from it. Without an indicator, the source
    /// reads the same as long as its first line with content still starts at
    /// or past the floor. Otherwise the source is read back as if it sat
    /// here, one column left of the floor, and replayed only when that gives
    /// the same value. A keep-chomped one that ended the input without a line
    /// break is rebuilt instead when something follows it (see [`run_emitter`]).
    ///
    /// A plain scalar's last line ending in a lone `?`, `-`, or `:` is not
    /// replayed either. In the source a flow indicator followed it (`?}`), but
    /// the emitter may write a line break there instead, and a lone indicator
    /// at the end of a line opens a key, an entry, or a value. Tabs separate
    /// it from the line start just as spaces do. This is about the source's
    /// line layout, not the value: `x\n  ?` folds to "x ?", which reads back
    /// fine on one line, so [`plain_reads_back`] does not cover it.
    fn raw_replay_fits(
        &self,
        raw: &str,
        value: &str,
        style: ScalarStyle,
        before_colon: bool,
    ) -> bool {
        match style {
            ScalarStyle::Literal | ScalarStyle::Folded if self.flow_depth > 0 => false,
            ScalarStyle::Literal | ScalarStyle::Folded
                if !self.replay_unterminated_keep
                    && !raw.ends_with(['\n', '\r'])
                    && block_header_keeps(raw) =>
            {
                false
            }
            ScalarStyle::Literal | ScalarStyle::Folded => match detected_block_indent(raw) {
                Some(column) => column >= self.continuation_floor,
                None => self.answered(
                    crate::scanner::reread_block_scalar(raw, self.parent_indent())
                        .map(|reread| reread.is_some_and(|reread| reread == value)),
                ),
            },
            // A source on one line, kept for the escapes it writes
            // (`"\u00C4": 1`), fits in any key.
            _ if self.emitting_key
                && self.on_one_line
                && (raw.contains(['\n', '\r'])
                    || crate::emit_util::contains_yaml_11_line_break(raw)) =>
            {
                false
            }
            ScalarStyle::Plain if value.starts_with('\u{feff}') => false,
            ScalarStyle::Plain if self.flow_depth > 0 && plain_unsafe_in_flow(value) => false,
            ScalarStyle::Plain if !plain_reads_back(value, before_colon, self.at_line_start()) => {
                false
            }
            ScalarStyle::Plain
                if raw.rsplit(['\n', '\r']).next().is_some_and(|last| {
                    matches!(last.trim_start_matches([' ', '\t']), "?" | "-" | ":")
                }) =>
            {
                false
            }
            _ => true,
        }
    }

    fn emit_key(&mut self, key: &YamlNode, indent: usize) {
        let was_key = self.emitting_key;
        self.emitting_key = true;
        self.emit_inline_content(key, indent);
        self.emitting_key = was_key;
    }

    /// Write a scalar from its value in its own style. `before_colon` says the
    /// scalar is a key written right before its `:` (see
    /// [`plain_reads_back`]).
    ///
    /// A YAML 1.1 line break (NEL, LS, PS) in the value is written escaped in
    /// double quotes, as a new scalar always is, unless `keeps_raw_breaks` says
    /// the source wrote it raw in this very style (see
    /// [`keeps_raw_yaml_11_breaks`]). A scalar whose style the emitter changes
    /// here is written anew, and so escapes them too.
    fn emit_scalar(
        &mut self,
        value: &str,
        style: ScalarStyle,
        before_colon: bool,
        keeps_raw_breaks: bool,
    ) {
        match style {
            // A plain scalar whose first character is U+FEFF cannot be emitted
            // verbatim: if it lands at the start of the stream, the scanner
            // strips the leading byte order mark and the remainder reparses as
            // something else (e.g. `\u{feff}*` would expose a bare `*` alias and
            // fail to parse). Escalate to a double-quoted scalar, which encodes
            // the mark as content regardless of position. The BOM is the only
            // plain-content character with this hazard, since the scanner never
            // produces a plain scalar starting with a bare indicator. Found by
            // the `roundtrip` fuzz target.
            ScalarStyle::Plain if value.starts_with('\u{feff}') => {
                self.push_quoted(value);
            }
            // Inside a flow collection a bare `,`/`[`/`]`/`{`/`}`/`: ` would end
            // the entry or collection early, so a plain scalar carrying one must
            // be quoted. This only bites an edited-in value: a loaded plain scalar
            // never contains a bare flow indicator (the scanner would not produce
            // it). See [`plain_unsafe_in_flow`].
            ScalarStyle::Plain if self.flow_depth > 0 && plain_unsafe_in_flow(value) => {
                self.push_quoted(value);
            }
            // A line break in a plain value comes from a blank line in its
            // source (one blank line folds to one `\n`). Writing it verbatim
            // would put the rest of the value at column 0, where it reads as a
            // new key, a document marker, or invalid YAML. Its source lines were
            // not replayed (the value was edited, or they no longer fit where it
            // is written), so rebuild it on one line, with the break escaped.
            ScalarStyle::Plain if value.contains(['\n', '\r']) => {
                self.push_quoted(value);
            }
            // A plain scalar the scanner read only thanks to what followed it in
            // the source (`-` and `?` before a `:` that the parser took as the
            // next entry's, a value folded from lines ending in a lone `:`) is
            // quoted once that neighbour is gone. So is one the source indented
            // that would open a directive or a document marker at column 0,
            // where the emitter writes a root scalar or a root mapping's key.
            // See [`plain_reads_back`].
            ScalarStyle::Plain if !plain_reads_back(value, before_colon, self.at_line_start()) => {
                self.push_quoted(value);
            }
            ScalarStyle::Plain
                if self.dump.width > 0
                    && !self.emitting_key
                    && crate::emit_util::current_column(&self.buf) + value.len()
                        > self.dump.width
                    && crate::encode::has_breakable_space(value) =>
            {
                self.push_quoted(value);
            }
            // PyYAML would read a YAML 1.1 line break as the end of the line,
            // so only an escape inside double quotes holds one safely. The
            // producers already quote such a value; this keeps the emitter from
            // ever writing one raw that the source did not.
            ScalarStyle::Plain
                if !keeps_raw_breaks && crate::emit_util::contains_yaml_11_line_break(value) =>
            {
                self.push_quoted(value);
            }
            ScalarStyle::Plain => self.buf.extend_from_slice(value.as_bytes()),
            // Single quotes cannot escape a line break either, so a value with
            // one takes double quotes for the same reason as a plain one above.
            ScalarStyle::SingleQuoted => {
                let single = !value.contains(['\n', '\r'])
                    && (keeps_raw_breaks || !crate::emit_util::contains_yaml_11_line_break(value));
                // Moved to double quotes, the scalar is written anew, and a
                // YAML 1.1 line break in it is escaped.
                self.push_styled_quotes(value, single, keeps_raw_breaks && single);
            }
            ScalarStyle::DoubleQuoted => self.push_styled_quotes(value, false, keeps_raw_breaks),
            // Block context writes these through `emit_block_scalar`, so they
            // only get here inside a flow collection, where a block scalar is
            // invalid. The producers downgrade them before that (the represent
            // lowering, the assignment style rules); if a future producer
            // misses it, emit valid YAML rather than an unparsable `[|`.
            ScalarStyle::Literal | ScalarStyle::Folded => {
                crate::emit_util::push_double_quoted(&mut self.buf, value);
            }
        }
    }

    /// Quote a scalar the emitter must quote on its own (a flow-unsafe or
    /// BOM-leading plain): double quotes by default, single when the dump
    /// prefers them and the value allows it, mirroring the fast encoder's
    /// `emit_quoted_string`.
    fn push_quoted(&mut self, value: &str) {
        self.push_styled_quotes(
            value,
            self.dump.single_quotes && crate::emit_util::single_quotable(value, false),
            false,
        );
    }

    /// Write `value` in single quotes when `single`, else in double quotes,
    /// where a YAML 1.1 line break stays raw only when `keeps_raw_breaks` (see
    /// [`keeps_raw_yaml_11_breaks`]).
    fn push_styled_quotes(&mut self, value: &str, single: bool, keeps_raw_breaks: bool) {
        if self.dump.width > 0 && !self.emitting_key {
            let indent = crate::emit_util::current_column(&self.buf).max(1);
            crate::emit_util::push_folded_quoted(
                &mut self.buf,
                value,
                single,
                !keeps_raw_breaks,
                indent,
                self.dump.width,
            );
        } else if single {
            crate::emit_util::push_single_quoted(&mut self.buf, value);
        } else {
            crate::emit_util::push_escaped_double_quoted(&mut self.buf, value, !keeps_raw_breaks);
        }
    }

    /// Write the `,` in front of the entry at `index` of the flow collection
    /// `node`, with the blanks on both sides of it. `for_added` keeps the gap
    /// new entries get, once one needed it.
    ///
    /// An entry an edit added has no blanks of its own. As written into the
    /// source, it goes right in front of the loaded entry after it, whose gap
    /// it takes, and that entry gets the one for new entries. Behind the last
    /// loaded entry every new one gets that gap.
    ///
    /// Kept out of line, as the frame of its caller is on the stack once per
    /// level of nesting.
    #[inline(never)]
    fn emit_flow_separator<'a>(
        &mut self,
        node: &'a YamlNode,
        entries: Entries<'a>,
        index: usize,
        for_added: &mut Option<FlowGap<'a>>,
        indent: usize,
    ) {
        let next_loaded = if entries.start_of(index - 1).is_added() {
            None
        } else {
            (index..entries.len())
                .map(|index| entries.start_of(index))
                .find(|entry| !entry.is_added())
        };
        let gap = match next_loaded {
            Some(next) => FlowGap::between(node, entries.end_of(index - 1), next),
            None => *for_added.get_or_insert_with(|| flow_gap_for_added(node)),
        };

        self.emit_flow_blanks(self.fitting(gap.before_comma, ""));
        self.buf.push(b',');
        if self.dump.width > 0
            && !self.emitting_key
            && crate::emit_util::current_column(&self.buf) >= self.dump.width
        {
            self.buf.push(b'\n');
            self.write_indent(indent.max(1));
        } else {
            let bracket_follows = entries.starts_with_bracket(index);
            self.emit_blanks_in_front(self.fitting(gap.behind_comma, FLOW_SPACE), bracket_follows);
        }
    }

    /// `blanks` of a flow collection, or `joined` where they hold a line break
    /// and what is written has to stay on one line.
    fn fitting<'a>(&self, blanks: &'a str, joined: &'a str) -> &'a str {
        if self.on_one_line && blanks.contains('\n') {
            joined
        } else {
            blanks
        }
    }

    /// Write `blanks`, which stand in front of a `,`, a `:` or a closing
    /// bracket of a flow collection. A value or key written as nothing, or as
    /// its anchor or tag alone, already has a blank behind it, which a line
    /// break takes the place of.
    fn emit_flow_blanks(&mut self, blanks: &str) {
        let has_blank = self.buf.ends_with(b" ") || self.buf.ends_with(b"\t");
        if has_blank && !blanks.contains('\n') {
            return;
        }

        while self.buf.ends_with(b" ") || self.buf.ends_with(b"\t") {
            self.buf.pop();
        }
        self.push_flow_blanks(blanks);
    }

    /// Write `blanks`, which stand in front of a key, value or item of a flow
    /// collection. A line that opens with a tab can hold a bracket, but not a
    /// scalar, an anchor, a tag or a `?`, which an edit can put there. So
    /// unless a `bracket_follows`, such a line gets a space in front of the
    /// tab.
    fn emit_blanks_in_front(&mut self, blanks: &str, bracket_follows: bool) {
        let last_line = blanks.rfind('\n').map(|end| &blanks[end + 1..]);
        let opens_with_tab =
            self.continuation_floor == 0 && last_line.is_some_and(|line| line.starts_with('\t'));
        if !opens_with_tab || bracket_follows {
            self.push_flow_blanks(blanks);
            return;
        }

        let (lines, tabs) = blanks.split_at(blanks.len() - last_line.map_or(0, str::len));
        self.push_flow_blanks(lines);
        self.buf.push(b' ');
        self.buf.extend_from_slice(tabs.as_bytes());
    }

    /// Write `blanks` of a flow collection. The indentation behind a line
    /// break in them counts from the lowest column a line can start in here.
    fn push_flow_blanks(&mut self, blanks: &str) {
        let Some(last_break) = blanks.rfind('\n') else {
            self.buf.extend_from_slice(blanks.as_bytes());
            return;
        };

        let (lines, indentation) = blanks.split_at(last_break + 1);
        self.buf.extend_from_slice(lines.as_bytes());
        self.write_indent(self.continuation_floor);
        self.buf.extend_from_slice(indentation.as_bytes());
    }

    /// Write the blanks the flow collection `node` has behind its opening
    /// bracket, for one that `holds_entries` or not.
    ///
    /// Kept out of line, as [`emit_flow_separator`](Self::emit_flow_separator).
    #[inline(never)]
    fn emit_flow_start(&mut self, node: &YamlNode, entries: Entries<'_>) {
        let holds_entries = entries.len() > 0;
        let (behind_opener, _) = node.blanks_inside_brackets(holds_entries);
        let behind_opener = self.fitting(behind_opener, "");
        if holds_entries {
            self.emit_blanks_in_front(behind_opener, entries.starts_with_bracket(0));
        } else {
            self.push_flow_blanks(behind_opener);
        }
    }

    /// Write what the flow collection `node` has behind its last entry: its
    /// trailing comma, and the blanks in front of its closing bracket. One
    /// that does not `holds_entries` has nothing there.
    ///
    /// Kept out of line, as [`emit_flow_separator`](Self::emit_flow_separator).
    #[inline(never)]
    fn emit_flow_end(&mut self, node: &YamlNode, holds_entries: bool) {
        if !holds_entries {
            return;
        }

        if node.has_trailing_comma() {
            self.emit_flow_blanks(self.fitting(node.blanks_before_trailing_comma(), ""));
            self.buf.push(b',');
        }
        let (_, before_closer) = node.blanks_inside_brackets(true);
        self.emit_flow_blanks(self.fitting(before_closer, ""));
    }

    /// Write a block scalar from its value, in its own style, with the body
    /// lines at the absolute column `body_indent`. The caller computes that
    /// column for its context (a mapping value: `key + step`; a sequence item:
    /// `dash + 2`; the document root: `step`), matching the fast encoder. The
    /// writer itself is shared with the fast encoder
    /// ([`crate::emit_util::push_block_scalar`]), so the header and folding
    /// rules cannot drift between the two.
    ///
    /// Both block styles hold the same strings, so a folded scalar stays
    /// folded and a literal one literal. A value neither can hold (a carriage
    /// return, a control character, or a YAML 1.1 line break the source did not
    /// write raw, see `keeps_raw_breaks` on [`emit_scalar`](Self::emit_scalar))
    /// is double-quoted instead, as it would be inside a flow collection.
    ///
    /// A trailing comment belongs on the header line (`key: | # note`). After
    /// the body it would sit on a line of its own, and for an empty body that
    /// line would be read back as the scalar's content.
    fn emit_block_scalar(
        &mut self,
        node: &YamlNode,
        value: &str,
        style: ScalarStyle,
        body_indent: usize,
        keeps_raw_breaks: bool,
    ) {
        if !fits_block_scalar(value, keeps_raw_breaks) {
            // No longer a block scalar, so written anew: a YAML 1.1 line
            // break is escaped, whatever the source did.
            self.push_styled_quotes(value, false, false);
            return;
        }

        let marker = if style == ScalarStyle::Literal {
            b'|'
        } else {
            b'>'
        };
        // At the document root there is no parent node; an indentation
        // indicator there counts from column 0.
        let parent_indent = self.parent_indent().max(0) as usize;
        // An indentation indicator is one digit. A header further in than
        // that, on a line of its own below its key or dash, has its text
        // closer to the key.
        let body_indent = if crate::emit_util::needs_indentation_indicator(value) {
            body_indent.min(parent_indent + 9)
        } else {
            body_indent
        };

        let header_start = self.buf.len();
        crate::emit_util::push_block_scalar_header(
            &mut self.buf,
            value,
            marker,
            body_indent - parent_indent,
        );
        let keeps = self.buf[header_start..].contains(&b'+');
        self.emit_inline_comment(node.comments());
        self.emit_comments_behind_header(node);
        crate::emit_util::push_block_scalar_body(&mut self.buf, value, marker, body_indent);

        self.block_scalar_end = Some(self.buf.len());
        self.note_block_scalar(self.continuation_floor);
        if keeps {
            self.keep_chomped_end = Some(self.buf.len());
        }
    }

    /// The indentation of the block mapping or sequence that holds the node
    /// being written, the one its continuation floor sits a column past: -1 at
    /// the document root.
    fn parent_indent(&self) -> i32 {
        self.continuation_floor as i32 - 1
    }

    /// Write the flow sequence `node`, which holds `items`, with the blanks its
    /// source had inside its brackets and around its commas and colons.
    fn emit_flow_sequence(&mut self, node: &YamlNode, items: &[YamlNode], indent: usize) {
        let foot = node.comments().foot;
        let item_has_comments = |item: &YamlNode| {
            node_has_comments(item)
                || bare_pair(item)
                    .is_some_and(|(key, value)| node_has_comments(key) || node_has_comments(value))
        };
        if holds_closing_comment(foot) || items.iter().any(item_has_comments) {
            self.emit_commented_flow_sequence(items, foot, indent);
            return;
        }
        self.buf.push(b'[');
        self.emit_flow_start(node, Entries::Items(items));
        self.flow_depth += 1;
        let mut for_added = None;
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                self.emit_flow_separator(node, Entries::Items(items), i, &mut for_added, indent);
            }
            match bare_pair(item) {
                Some((key, value)) => self.emit_flow_pair(key, value, Braces::LeftOut, indent),
                None => self.emit_flow_node(item, indent),
            }
        }
        self.flow_depth -= 1;
        self.emit_flow_end(node, !items.is_empty());
        self.buf.push(b']');
        self.settle_marker_line();
    }

    /// Write the flow mapping `node`, which holds `pairs`, as
    /// [`emit_flow_sequence`](Self::emit_flow_sequence) writes a sequence.
    fn emit_flow_mapping(
        &mut self,
        node: &YamlNode,
        pairs: &[(YamlNode, YamlNode)],
        indent: usize,
    ) {
        let foot = node.comments().foot;
        let entry_has_comments = |(key, value): &(YamlNode, YamlNode)| {
            node_has_comments(key) || node_has_comments(value)
        };
        if holds_closing_comment(foot) || pairs.iter().any(entry_has_comments) {
            self.emit_commented_flow_mapping(pairs, foot, indent);
            return;
        }
        self.buf.push(b'{');
        self.emit_flow_start(node, Entries::Pairs(pairs));
        self.flow_depth += 1;
        let mut for_added = None;
        for (i, (key, val)) in pairs.iter().enumerate() {
            if i > 0 {
                self.emit_flow_separator(node, Entries::Pairs(pairs), i, &mut for_added, indent);
            }
            self.emit_flow_pair(key, val, Braces::Written, indent);
        }
        self.flow_depth -= 1;
        self.emit_flow_end(node, !pairs.is_empty());
        self.buf.push(b'}');
        self.settle_marker_line();
    }

    /// Write `key: value` in a flow collection, with the blanks its source had
    /// around the `:`.
    fn emit_flow_pair(&mut self, key: &YamlNode, value: &YamlNode, braces: Braces, indent: usize) {
        if goes_without_colon(key, value, braces) {
            self.emit_flow_key(key, None, braces, indent);
            return;
        }

        // A pair without braces is only one with its `:` on the line of its
        // key, unless that has a `?`.
        let before_colon = key.blanks_before_indicator();
        let needs_one_line = braces == Braces::LeftOut && !key.explicit_key;
        let before_colon = if needs_one_line && before_colon.contains('\n') {
            ""
        } else {
            self.fitting(before_colon, "")
        };
        self.emit_flow_key(key, Some(before_colon), braces, indent);

        let behind_colon = match value.blanks_behind_indicator() {
            Some("") if !can_touch_colon(key, value) => FLOW_SPACE,
            Some(blanks) => self.fitting(blanks, FLOW_SPACE),
            None => FLOW_SPACE,
        };
        self.emit_blanks_in_front(behind_colon, opens_with_bracket(value));
        self.emit_flow_value(value, indent);
    }

    /// Write a flow sequence item or flow mapping value with its properties.
    /// One an include directive resolved to is written as that directive, as
    /// in a block position: its content lives in the file the directive reads.
    fn emit_flow_node(&mut self, node: &YamlNode, indent: usize) {
        self.settle_marker_line();
        if let Some(source) = node.source() {
            self.emit_directive(node, source);
            return;
        }

        self.emit_anchor_tag(node, self.continuation_floor);
        self.emit_inline_content(node, indent);
    }

    /// Write a flow mapping value. One the author left out stays out
    /// (`{a: , b: 1}`), as it does in a block mapping. A flow sequence item
    /// has no such form (`[, 1]` is invalid), so it goes through
    /// `emit_flow_node` and keeps its null token.
    fn emit_flow_value(&mut self, value: &YamlNode, indent: usize) {
        if value.source().is_none() && is_loaded_empty(value) {
            return;
        }

        self.emit_flow_node(value, indent);
    }

    /// Write a flow mapping key and its `:`. A key the author wrote with `?`
    /// keeps it (`{? a: b}`); that also holds an empty key in place (`{? : b}`).
    ///
    /// A key too long to be implicit gets the `?` as well, which lifts the
    /// length limit (`{? long-key: value}`). So does a flow collection key
    /// that holds comments: those spread it over lines, and other parsers
    /// take an implicit key on one line only.
    ///
    /// A text the source has over several lines keeps them in a flow mapping
    /// all the same. Only the pair without braces (`[a: 1]`) has to start with
    /// its key on one line.
    ///
    /// `before_colon` are the blanks to write in front of the `:`, `None` for
    /// a key that goes without one (`{a, b}`).
    fn emit_flow_key(
        &mut self,
        key: &YamlNode,
        before_colon: Option<&str>,
        braces: Braces,
        indent: usize,
    ) {
        self.settle_marker_line();
        let explicit = key.explicit_key || flow_holds_comments(key);
        if explicit {
            self.buf.push(b'?');

            // With nothing written for the key, the blanks in front of its `:`
            // are all that parts that from the `?` (`{?  : a}`).
            let writes_nothing =
                is_loaded_empty_key(key) && key.anchor().is_none() && key.tag().is_none();
            let parted_by_blanks = before_colon.is_some_and(|blanks| !blanks.is_empty());
            if !writes_nothing || !parted_by_blanks {
                self.buf.push(b' ');
            }
        }

        // Other parsers take a key without a `?` on one line only, so nothing
        // but the lines the text itself has in the source goes over more.
        let keeps_lines =
            explicit || (braces == Braces::Written && self.keeps_key_lines(key, before_colon));
        let outer = self.on_one_line;
        self.on_one_line |= !keeps_lines;
        let key_start = self.buf.len();
        match before_colon {
            Some(before_colon) => self.emit_inline_key(key, before_colon, indent),
            None => {
                self.emit_inline_key_alone(key, indent);

                // An anchor or a tag alone is the whole entry here (`{!t}`),
                // with nothing behind it to part it from. The blanks its
                // source has there are the collection's, written with it.
                let has_properties = key.anchor().is_some() || key.tag().is_some();
                if is_loaded_empty_key(key) && has_properties {
                    while self.buf.ends_with(b" ") || self.buf.ends_with(b"\t") {
                        self.buf.pop();
                    }
                }
            }
        }
        self.on_one_line = outer;

        // Only a key with a `:` behind it has a length limit.
        if !explicit && before_colon.is_some() && self.key_too_long(key_start) {
            self.buf.insert(key_start, b"? ");
        }
    }

    /// Whether the flow mapping key `key` is a text that is written as its
    /// source, which is over several lines. `before_colon` is `None` for a key
    /// that goes without a `:`.
    fn keeps_key_lines(&self, key: &YamlNode, before_colon: Option<&str>) -> bool {
        let YamlNodeKind::Scalar(value, style) = &key.kind else {
            return false;
        };
        let Some(raw) = key.comments().raw else {
            return false;
        };
        if !raw.contains(['\n', '\r']) || !replays_its_source(key, raw) {
            return false;
        }

        // The scanner does not take a plain key over lines as one when it has
        // an anchor or a tag (`{&a b`, `c: 1}`).
        let has_properties = key.anchor().is_some() || key.tag().is_some();
        if has_properties && before_colon.is_some() && *style == ScalarStyle::Plain {
            return false;
        }

        // Behind an anchor or a tag on a line of its own it can start a line.
        let can_open_line = self.continuation_floor == 0
            && key
                .properties_text()
                .is_some_and(|properties| properties.contains('\n'));
        let reads_back = *style != ScalarStyle::Plain
            || plain_reads_back(value, true, can_open_line || self.at_line_start());

        reads_back && self.raw_replay_fits(raw, value, *style, true)
    }

    /// A flow sequence that holds comments, one item per line so each comment
    /// has a line to sit on (`[` / `  # above` / `  item, # note` / `  # below`
    /// / `]`). `foot` is the sequence's own, of which only the comments above
    /// its closing bracket are written here. They keep the `,` after the last
    /// item, so an item added below them finds its separator in place.
    fn emit_commented_flow_sequence(
        &mut self,
        items: &[YamlNode],
        foot: &[FootComment],
        indent: usize,
    ) {
        self.buf.extend_from_slice(b"[\n");
        self.flow_depth += 1;
        let child_indent = indent + self.step();
        for (index, item) in items.iter().enumerate() {
            let ends_bare = index + 1 == items.len() && !holds_closing_comment(foot);
            self.emit_head(written_comments(item), child_indent);
            if let Some((key, value)) = bare_pair(item) {
                self.emit_commented_flow_entry(
                    key,
                    value,
                    Braces::LeftOut,
                    ends_bare,
                    child_indent,
                );
                continue;
            }

            self.write_indent(child_indent);
            self.emit_flow_node(item, child_indent);
            if !ends_bare {
                self.buf.push(b',');
            }
            self.emit_inline_comment(written_comments(item));
            self.buf.push(b'\n');
        }
        self.emit_closing_comments(foot, child_indent);
        self.flow_depth -= 1;
        self.write_indent(indent);
        self.buf.push(b']');
        self.settle_marker_line();
    }

    /// A flow mapping that holds comments, one entry per line, with those in
    /// `foot` as for a sequence. A key never carries an inline comment, so only
    /// head comments above the entry and the value's inline comment render.
    fn emit_commented_flow_mapping(
        &mut self,
        pairs: &[(YamlNode, YamlNode)],
        foot: &[FootComment],
        indent: usize,
    ) {
        self.buf.extend_from_slice(b"{\n");
        self.flow_depth += 1;
        let child_indent = indent + self.step();
        for (index, (key, value)) in pairs.iter().enumerate() {
            let ends_bare = index + 1 == pairs.len() && !holds_closing_comment(foot);
            self.emit_commented_flow_entry(key, value, Braces::Written, ends_bare, child_indent);
        }
        self.emit_closing_comments(foot, child_indent);
        self.flow_depth -= 1;
        self.write_indent(indent);
        self.buf.push(b'}');
        self.settle_marker_line();
    }

    /// Emit the comments of `key` as lines above its entry, at `indent`.
    ///
    /// A comment behind the key would hide its `:`, so it goes above the
    /// entry, as one read there does. A key copied in from elsewhere has one:
    /// a value's own, or the one its introducer had (`- # note`), which was
    /// written between the comment lines above that introducer and those
    /// below it. `behind_key` is that comment, where the key cannot hold it
    /// itself: a block scalar in a block mapping does, behind its header.
    fn emit_comments_above_key(
        &mut self,
        key: &YamlNode,
        behind_key: Option<CommentText<'_>>,
        indent: usize,
    ) {
        let comments = key.comments();
        let Some(inline) = behind_key else {
            self.emit_head(comments, indent);
            return;
        };

        let (above, below): (Vec<_>, Vec<_>) = comments
            .head
            .iter()
            .partition(|comment| !(key.inline_before_value && comment.below_introducer));

        for comment in above {
            self.emit_head_comment(comment, indent);
        }
        self.emit_comment_line(inline, indent);
        for comment in below {
            self.emit_head_comment(comment, indent);
        }

        // Written as lines here, so not behind the header again, as in
        // `emit_head`.
        if comments.head.iter().any(|comment| comment.behind_header) {
            self.header_comments_settled = Some(comments.identity());
        }
    }

    /// One `key: value` entry of a flow collection that holds comments, on a
    /// line of its own at `indent`: the comments above it, the entry, and the
    /// comment behind its value. `ends_bare` says nothing follows it before
    /// the closing bracket, so it takes no `,`.
    fn emit_commented_flow_entry(
        &mut self,
        key: &YamlNode,
        value: &YamlNode,
        braces: Braces,
        ends_bare: bool,
        indent: usize,
    ) {
        // In a flow collection a block scalar is written quoted, on one line.
        self.emit_comments_above_key(key, key.comments().inline_written(), indent);
        self.emit_head(written_comments(value), indent);
        self.write_indent(indent);
        if goes_without_colon(key, value, braces) {
            self.emit_flow_key(key, None, braces, indent);
        } else {
            self.emit_flow_key(key, Some(""), braces, indent);

            // A last value left out writes nothing, so its comment's padding
            // follows the `:` directly (`a: # note`); otherwise a space
            // separates the `:` from the value or the `,` (`a: , # note`).
            if !(ends_bare && value.source().is_none() && is_loaded_empty(value)) {
                self.buf.push(b' ');
            }
            self.emit_flow_value(value, indent);
        }
        if !ends_bare {
            self.buf.push(b',');
        }
        self.emit_inline_comment(written_comments(value));
        self.buf.push(b'\n');
    }

    /// Emit the comments of `foot` that stand above a flow collection's closing
    /// bracket, each on its own line at the entries' `indent`.
    fn emit_closing_comments(&mut self, foot: &[FootComment], indent: usize) {
        for comment in foot.iter().filter(|comment| comment.is_in_brackets()) {
            self.emit_comment_line(comment.written(), indent);
        }
    }

    // -- Comments --

    fn emit_head(&mut self, comments: CommentsView<'_>, indent: usize) {
        self.emit_head_lines(comments, indent, |_| true);
    }

    /// Emit the comment lines above a node that `is_written_here` picks.
    fn emit_head_lines(
        &mut self,
        comments: CommentsView<'_>,
        indent: usize,
        is_written_here: impl Fn(&HeadComment) -> bool,
    ) {
        for comment in comments
            .head
            .iter()
            .filter(|comment| is_written_here(comment))
        {
            self.emit_head_comment(comment, indent);

            // Written as a line here, so not behind the header again.
            if comment.behind_header {
                self.header_comments_settled = Some(comments.identity());
            }
        }
    }

    /// Emit the comments below a node, each with the blank lines above it. The
    /// ones above a closing bracket are written with the flow collection they
    /// are in.
    fn emit_foot(&mut self, comments: CommentsView<'_>, indent: usize) {
        self.emit_foot_lines(comments, indent, |_| true);
    }

    /// Like [`emit_foot`](Self::emit_foot), for the comments that
    /// `is_written_here` holds for.
    fn emit_foot_lines(
        &mut self,
        comments: CommentsView<'_>,
        indent: usize,
        is_written_here: impl Fn(&FootComment) -> bool,
    ) {
        // Read again, each of these goes to the deepest collection it is
        // indented into. So the one the last entry holds stays the one to keep
        // out of, below every line, until one of them is left of its entries:
        // that line ends it, and the ones below stay with this node however
        // far they are indented.
        let mut last_entry = self
            .reads_on
            .filter(|above| above.is_collection && above.end == self.buf.len());

        let written_here = comments
            .foot
            .iter()
            .filter(|comment| !comment.is_in_brackets() && is_written_here(comment));
        for comment in written_here {
            self.emit_blank_before(comment.blank_before, &comment.whitespace_before);
            self.emit_comment_line_offset(comment.written(), indent, comment.column_offset);

            let column = indent.saturating_add_signed(isize::from(comment.column_offset));
            if last_entry.is_some_and(|collection| column < collection.column) {
                last_entry = None;
            }
            if let Some(collection) = last_entry {
                self.reads_on = Some(ReadsOn {
                    end: self.buf.len(),
                    text_column: None,
                    ..collection
                });
            }
        }
    }

    /// Emit one comment line above a node, with the blank lines below it. A
    /// flow collection does not keep those. After a comment line they are
    /// never read as the end of a block scalar (compare
    /// [`emit_blank_before`](Self::emit_blank_before)).
    fn emit_head_comment(&mut self, comment: &HeadComment, indent: usize) {
        self.emit_comment_line_offset(comment.written(), indent, comment.column_offset);
        if self.flow_depth == 0 {
            self.emit_blank_lines(comment.blank_after, &comment.whitespace_after);
        }
    }

    /// Write a comment on a line of its own.
    fn emit_comment_line(&mut self, comment: CommentText<'_>, indent: usize) {
        self.write_indent(indent);
        push_comment(&mut self.buf, comment);
        self.buf.push(b'\n');
    }

    /// Write a comment on a line of its own, `offset` columns from `indent`,
    /// the column of the entry it belongs to. A flow collection does not keep
    /// the columns its lines were in.
    ///
    /// Where the line would be read as part of what is above it, it goes to
    /// `indent` instead. So do the deeper lines right below it, which keeps a
    /// block of comments in one piece, as an edit in the source does.
    fn emit_comment_line_offset(&mut self, comment: CommentText<'_>, indent: usize, offset: i16) {
        let offset = if self.flow_depth == 0 { offset } else { 0 };
        let column = indent.saturating_add_signed(isize::from(offset));

        // At `indent` or left of it a line is never part of what is above.
        let kept_out = column > indent
            && (self.kept_out_end == Some(self.buf.len()) || self.is_read_on_into(column));
        if !kept_out {
            self.emit_comment_line(comment, column);
            return;
        }
        self.emit_comment_line(comment, indent);
        self.kept_out_end = Some(self.buf.len());
    }

    /// Note that a block scalar was just written, with its text in `column` or
    /// further in.
    fn note_block_scalar(&mut self, column: usize) {
        self.reads_on = Some(ReadsOn {
            end: self.buf.len(),
            column,
            is_collection: false,
            text_column: Some(column),
        });
    }

    /// Note that the block collection `node` was just written, with its entries
    /// at `column`, in an entry at `indent`. It takes the place of the block
    /// scalar it may end in, as the text of that is further in.
    ///
    /// A comment below a list in the column of its key is one above the next
    /// entry, whatever column it is in, so such a list reads on into nothing.
    /// Below a collection where none was, every deeper comment line moves out,
    /// as an edit in the source does with them.
    fn note_block_collection(&mut self, node: &YamlNode, indent: usize, column: usize) {
        let column = if is_new_collection(node) {
            indent + 1
        } else if column > indent {
            column
        } else {
            return;
        };

        let end = self.buf.len();
        let text_column = self
            .reads_on
            .filter(|last| last.end == end)
            .and_then(|last| last.text_column);
        self.reads_on = Some(ReadsOn {
            end,
            column,
            is_collection: true,
            text_column,
        });
    }

    /// Whether a comment line at `column`, written next, would be read as part
    /// of the block scalar or collection above it.
    ///
    /// Only blank lines may stand between the two. Whatever the answer, it is
    /// given once: with this comment written, something else does. So the blank
    /// lines are looked through once too, not for every comment line below.
    fn is_read_on_into(&mut self, column: usize) -> bool {
        self.reads_on.take().is_some_and(|above| {
            let written_since = self.buf.get(above.end..).unwrap_or_default();
            above.column <= column && written_since.trim_ascii().is_empty()
        })
    }

    /// Write the comment `node` had behind its block scalar header while its
    /// introducer holds its inline comment (`key: # note` above `| # this`).
    fn emit_comments_behind_header(&mut self, node: &YamlNode) {
        let this = node.comments().identity();
        if self.header_comments_settled == Some(this) {
            return;
        }

        for comment in node.comments().head_behind_header() {
            self.push_inline_comment(comment.written(), "", comment.header_spaces);
            self.header_comments_settled = Some(this);
        }
    }

    fn emit_inline_comment(&mut self, comments: CommentsView<'_>) {
        let Some(comment) = comments.inline_written() else {
            return;
        };
        // Already written for this node, on its `key:` line or its header line.
        let this = comments.identity();
        if self.inline_comment_written == Some(this) {
            return;
        }

        let blanks = comments.blanks_before_inline;
        let is_as_loaded = blanks.len() == comments.inline_spaces as usize;
        let blanks = if is_as_loaded { blanks } else { "" };
        self.push_inline_comment(comment, blanks, comments.inline_spaces);
        self.inline_comment_written = Some(this);
    }

    /// Finish the line of a value: with its inline comment, or without one,
    /// the blanks behind the value.
    fn emit_behind_value(&mut self, comments: CommentsView<'_>) {
        if comments.inline.is_some() {
            self.emit_inline_comment(comments);
        } else {
            self.emit_blanks_behind_value(comments);
        }
    }

    /// Write the blanks behind a value at the end of its line. A scalar that
    /// became a block scalar has ended its last line already, and blanks below
    /// it could be read as its text.
    fn emit_blanks_behind_value(&mut self, comments: CommentsView<'_>) {
        if !self.at_line_start() {
            self.buf
                .extend_from_slice(comments.blanks_behind_value.as_bytes());
        }
    }

    /// Write ` # comment`, restoring the original padding before the `#`
    /// (alignment) or a single space for a synthetic comment (`count` 0). See
    /// [`push_padding`](Self::push_padding).
    fn push_inline_comment(&mut self, comment: CommentText<'_>, blanks: &str, count: u32) {
        self.push_padding(blanks, count as usize);
        push_comment(&mut self.buf, comment);
    }

    // -- Anchors & tags --

    /// Emit a node's tag and anchor in front of its value on their line, with
    /// the blanks its source has up to that value, or a space. Lines its source
    /// has between them start at column `floor` or further in.
    fn emit_anchor_tag(&mut self, node: &YamlNode, floor: usize) {
        if self.emit_properties_as_written(node, Some(floor)) {
            if !self.buf.ends_with(b" ") && !self.buf.ends_with(b"\t") && !self.at_line_start() {
                self.buf.push(b' ');
            }
            return;
        }

        if let Some(tag) = node.tag() {
            self.buf.extend_from_slice(tag.as_bytes());
            self.buf.push(b' ');
        }
        if let Some(anchor) = node.anchor() {
            self.buf.push(b'&');
            self.buf.extend_from_slice(anchor.as_bytes());
            self.buf.push(b' ');
        }
    }

    /// Write the tag and anchor of `node` laid out as its source has them (see
    /// [`YamlNode::properties_text`]): in that order, with those blanks between
    /// and behind them. Returns whether it did.
    ///
    /// The names are the ones the node has now, so a renamed anchor or another
    /// tag stays in its place. One that was removed goes with the blanks behind
    /// it. One that was added has no place there: the caller writes both the
    /// usual way then, as it does for a node without such a text.
    ///
    /// Lines in that text start at column `floor` or further in. Without one,
    /// or where a key has to stay on one line, there is a space for each line
    /// break.
    fn emit_properties_as_written(&mut self, node: &YamlNode, floor: Option<usize>) -> bool {
        let is_blank = |character: char| matches!(character, ' ' | '\t' | '\n');
        let Some(written) = node.properties_text() else {
            return false;
        };

        let (tag, anchor) = (node.tag(), node.anchor());
        let tokens = written.split(is_blank);
        let names_anchor = tokens.clone().any(|token| token.starts_with('&'));
        let names_tag = tokens.clone().any(|token| token.starts_with('!'));
        let has_added = (anchor.is_some() && !names_anchor) || (tag.is_some() && !names_tag);
        if has_added || (anchor.is_none() && tag.is_none()) {
            return false;
        }

        // One that was removed behind a `key:`, a `-` or a `---` leaves the
        // other on the line below it. On a line of its own it takes that along.
        // Comment lines below the other would be read as lines above it there,
        // so with those it moves up.
        let no_comment_below = node.value_follows_properties() || node.comments().head.is_empty();
        let leaves_line = |rest: &str| {
            !rest.is_empty() && !node.properties_below_introducer() && no_comment_below
        };

        let floor = floor.filter(|_| !self.on_one_line);
        let mut rest = written;
        while !rest.is_empty() {
            let token_end = rest.find(is_blank).unwrap_or(rest.len());
            let (token, behind) = rest.split_at(token_end);
            let after = behind.trim_start_matches(is_blank);
            let blanks = &behind[..behind.len() - after.len()];
            rest = after;

            let is_written = match (token.starts_with('&'), anchor, tag) {
                (true, Some(anchor), _) => {
                    self.buf.push(b'&');
                    self.buf.extend_from_slice(anchor.as_bytes());
                    true
                }
                (false, _, Some(tag)) => {
                    self.buf.extend_from_slice(tag.as_bytes());
                    true
                }
                _ => false,
            };
            let bracket_follows = rest.is_empty() && node.is_flow_collection();
            match floor {
                _ if !blanks.contains('\n') => {
                    if is_written {
                        self.buf.extend_from_slice(blanks.as_bytes());
                    }
                }
                Some(floor) if is_written || leaves_line(rest) => {
                    self.emit_line_break_behind_property(blanks, floor, bracket_follows);
                }
                None if is_written => self.buf.push(b' '),
                _ => {}
            }
        }
        true
    }

    /// Write `blanks`, which hold a line break, between an anchor or a tag and
    /// what goes on below it, at column `floor` or further in.
    fn emit_line_break_behind_property(
        &mut self,
        blanks: &str,
        floor: usize,
        bracket_follows: bool,
    ) {
        // Left of a property that was removed are the blanks in front of it.
        while self.buf.ends_with(b" ") || self.buf.ends_with(b"\t") {
            self.buf.pop();
        }

        let outer = std::mem::replace(&mut self.continuation_floor, floor);
        self.emit_blanks_in_front(blanks, bracket_follows);
        self.continuation_floor = outer;
    }

    /// Emit a node's tag/anchor inline before a block body that follows on the
    /// next line, e.g. the `&a` in `base: &a`. Adds the blanks its source has
    /// in front of them, or a space, and no trailing space so a newline can
    /// follow cleanly. See [`emit_properties`](Self::emit_properties) for
    /// `floor`.
    fn emit_anchor_tag_compact(&mut self, node: &YamlNode, floor: Option<usize>) {
        if node.anchor().is_some() || node.tag().is_some() {
            self.emit_value_pad(node);
            self.emit_properties(node, floor);
        }
    }

    /// Write the padding between the `:` or `-` in front of `node` and what
    /// follows on that line, its value or its anchor and tag, as it was loaded
    /// (`example:      true`, `-    item`). One space for a synthetic node.
    ///
    /// Only for something on that line that is no entry of a block collection: a
    /// tab in front of one would be read as its indentation.
    fn emit_value_pad(&mut self, node: &YamlNode) {
        self.push_padding(node.blanks_before_value(), usize::from(node.value_pad));
    }

    /// Write padding of `count` blanks: `blanks`, the ones its source has, or
    /// without those that many spaces, and at least one.
    fn push_padding(&mut self, blanks: &str, count: usize) {
        if blanks.is_empty() {
            self.buf.push_spaces(count.max(1));
        } else {
            self.buf.extend_from_slice(blanks.as_bytes());
        }
    }

    /// Where the line starts that `node` is on, below the `key:` or `-` of its
    /// entry at `entry_column`, when what it holds goes at `column`: how many
    /// spaces it is indented, and the blanks behind those. There are only any
    /// when one is a tab, for a node that is where it was loaded.
    ///
    /// A tab is no indentation, so it takes as many spaces as that entry has to
    /// put one behind them. With fewer, it is spaces up to `column`.
    fn line_start<'a>(
        &self,
        node: &'a YamlNode,
        entry_column: usize,
        column: usize,
    ) -> (usize, &'a str) {
        let blanks = node.blanks_at_line_start();
        let indent = column.saturating_sub(blanks.len());
        if self.loaded_indentation(node).is_some() && indent >= entry_column {
            (indent, blanks)
        } else {
            (column, "")
        }
    }

    /// Emit the anchor and tag of a block collection or an empty entry at
    /// `entry_column` behind its `key:` or `-`, unless the author wrote them on
    /// a line of their own below it. See
    /// [`YamlNode::properties_below_introducer`].
    fn emit_properties_on_introducer(&mut self, node: &YamlNode, entry_column: usize) {
        if !node.properties_below_introducer() {
            let floor = breaks_introducer_line(node).then_some(entry_column + 1);
            self.emit_anchor_tag_compact(node, floor);
        }
    }

    /// The counterpart: emit them on their own line at `column`, below the
    /// introducer of the entry at `entry_column` and the comment lines that
    /// follow it.
    fn emit_properties_below_introducer(
        &mut self,
        node: &YamlNode,
        entry_column: usize,
        column: usize,
    ) {
        if node.properties_below_introducer() {
            let (indent, blanks) = self.line_start(node, entry_column, column);
            self.emit_anchor_tag_line(node, indent, blanks, entry_column + 1);
        }
    }

    /// The column for the anchor and tag that the block collection `node`,
    /// written at `column`, has on a line of their own: as far from it as they
    /// were loaded (see [`YamlNode::properties_offset`]). `None` for a
    /// collection that is not where it was loaded, which has them at its
    /// entries.
    fn loaded_properties_column(&self, node: &YamlNode, column: usize) -> Option<usize> {
        self.loaded_indentation(node)?;
        let offset = node.properties_offset()?;

        column.checked_add_signed(isize::from(offset))
    }

    /// Emit an anchor/tag for a block collection on its own preceding line,
    /// behind `indent` spaces and `blanks`. When its source has them on two
    /// lines, the second starts at column `floor` or further in.
    fn emit_anchor_tag_line(&mut self, node: &YamlNode, indent: usize, blanks: &str, floor: usize) {
        if node.anchor().is_none() && node.tag().is_none() {
            return;
        }
        self.write_indent(indent);
        self.buf.extend_from_slice(blanks.as_bytes());
        self.emit_properties(node, Some(floor));
        self.buf
            .extend_from_slice(node.blanks_behind_properties().as_bytes());
        self.buf.push(b'\n');
    }

    /// Emit a node's tag and anchor (`!t &a`) with no space before or after,
    /// in the order and as far apart as its source has them. That can be on two
    /// lines, the second at column `floor` or further in. Without a `floor`,
    /// both are written on one.
    fn emit_properties(&mut self, node: &YamlNode, floor: Option<usize>) {
        if self.emit_properties_as_written(node, floor) {
            let written = self.buf.trim_ascii_end().len();
            self.buf.truncate(written);
            return;
        }

        if let Some(tag) = node.tag() {
            self.buf.extend_from_slice(tag.as_bytes());
            if node.anchor().is_some() {
                self.buf.push(b' ');
            }
        }
        if let Some(anchor) = node.anchor() {
            self.buf.push(b'&');
            self.buf.extend_from_slice(anchor.as_bytes());
        }
    }

    /// Emit the include directive `node` was resolved from, such as
    /// `!include foo.yaml`. The target keeps the style it was written in, so a
    /// quoted one stays quoted: `!include "x #1.yaml"` reads as `x` without
    /// its quotes.
    ///
    /// The node's anchor is the directive's (see
    /// [`IncludedStream::root_anchor`]), so it goes ahead of the directive,
    /// where it is usually written: `&a !include foo.yaml`.
    fn emit_directive(&mut self, node: &YamlNode, source: &IncludeSource) {
        if let Some(anchor) = node.anchor() {
            self.buf.push(b'&');
            self.buf.extend_from_slice(anchor.as_bytes());
            self.buf.push(b' ');
        }
        self.buf.extend_from_slice(source.tag.as_bytes());
        self.buf.push(b' ');
        // The target is always the argument as a source wrote it, in the
        // style it was written in. Plain and in single quotes there are no
        // escapes, so a YAML 1.1 line break in it was written raw and stays
        // raw. In double quotes the source may have escaped it, which the
        // directive does not record, so there it is escaped.
        let wrote_breaks_raw = matches!(
            source.target_style,
            ScalarStyle::Plain | ScalarStyle::SingleQuoted
        );
        self.emit_scalar(&source.target, source.target_style, false, wrote_breaks_raw);
    }

    fn write_indent(&mut self, indent: usize) {
        self.buf.push_spaces(indent);
    }
}

/// One file an include boundary writes back. A node behind a chain of
/// includes (`a: !include mid.yaml`, where `mid.yaml` is `!include
/// leaf.yaml`) has one file per link: each file before the last holds only
/// the next directive, and the last holds the node's content. A directory
/// include writes back each file it read.
enum IncludedFile<'a> {
    /// A file whose root is the directive `inner`, with its own stream parts
    /// in `stream`.
    Directive {
        stream: Option<&'a IncludedStream>,
        inner: &'a IncludeSource,
    },
    /// A file that holds `content`, with its own stream parts in `stream`.
    Content {
        content: FileContent<'a>,
        stream: Option<&'a IncludedStream>,
    },
    /// A file a directory include read.
    Member(MemberFile<'a>),
}

impl IncludedFile<'_> {
    /// Whether this file's own text changed. An edit never changes a
    /// directive file: an edit to the content belongs to the file that holds
    /// it, and replacing the node drops the whole chain from the tree. Only a
    /// rewrite of the file itself does, like the YAML 1.1 upgrade of one of its
    /// later documents.
    fn modified(&self) -> bool {
        match self {
            Self::Directive { stream, .. } => rewritten(*stream),
            Self::Content { content, stream } => content.modified() || rewritten(*stream),
            Self::Member(file) => file.modified(),
        }
    }

    /// The file written back: its own text with the edits written in place,
    /// where `source`, the text it was read from, can hold them, and rendered
    /// from the tree otherwise.
    fn emit(&self, source: Option<&str>) -> Result<WrittenFile, OutOfMemory> {
        // A file is written back in the line break it ends its lines with,
        // also where it is rebuilt.
        let WrittenFile {
            bytes, from_tree, ..
        } = self.emit_in_line_feeds(source)?;
        Ok(WrittenFile {
            edited: true,
            bytes: in_line_break_of(bytes, source)?,
            from_tree: in_line_break_of(from_tree, source)?,
        })
    }

    /// The file written, with `\n` for the lines the emitter writes. See
    /// [`emit`](Self::emit).
    fn emit_in_line_feeds(&self, source: Option<&str>) -> Result<WrittenFile, OutOfMemory> {
        match self {
            Self::Directive { stream, inner } => {
                let mut root = directive_root(inner, root_anchor(*stream));
                root.set_document_text(stream.and_then(|stream| stream.document_text.clone()));
                WrittenFile::from_tree(emit_file(
                    file_roots(root, *stream),
                    *stream,
                    source,
                    Rebuild::Changed,
                )?)
            }
            Self::Content { content, stream } => {
                // The node carries the anchor of the directive that includes
                // this file, which that file writes. This file's root has its
                // own, or none.
                let mut root = content.to_root();
                root.set_anchor(root_anchor(*stream));

                // The node is the file's first document as read, so while it
                // is left alone it can be written as the file's text. Merged
                // entries are not that document, only what it held.
                let whole_document = matches!(content, FileContent::Node(_));
                if whole_document {
                    root.set_document_text(stream.and_then(|stream| stream.document_text.clone()));
                }
                let roots = file_roots(root, *stream);

                // Its nodes count their offsets from the start of the file,
                // so the edits go into its text as they do in the root file.
                // A file rewritten as a whole has no text left to keep.
                let in_source = match source {
                    Some(source) if whole_document && !rewritten(*stream) => {
                        replace_in_source(&roots, source, 0, NullStyle::Null)?
                            .map(|bytes| without_added_line_break(bytes, source, &roots))
                    }
                    _ => None,
                };

                // A file rewritten as a whole, as the upgrade does to stamp
                // it, still keeps the text of each document where it can.
                // The two places that read one file compare the rendering
                // that does not, which only the tree decides.
                let from_tree = emit_file(roots.clone(), *stream, source, Rebuild::Changed)?;
                let bytes = match in_source {
                    Some(bytes) => bytes,
                    None => emit_file(roots, *stream, source, Rebuild::ChangedInPlace)?,
                };
                Ok(WrittenFile {
                    bytes,
                    from_tree,
                    edited: true,
                })
            }
            Self::Member(file) => WrittenFile::from_tree(file.emit(source)?),
        }
    }
}

/// A file to write back, as one place in the tree that reads it gives it.
pub struct WrittenFile {
    /// What to write: the file's own text with the edits in it, where that
    /// holds them.
    pub bytes: Vec<u8>,
    /// The file rendered from the tree. Two places that read one file hold
    /// the same content when these agree, however each writes it.
    pub from_tree: Vec<u8>,
    /// Whether the place was edited. An edit that was set back since leaves
    /// the text of the load, and still is one.
    pub edited: bool,
}

/// A changed file, by its `file_id`, or that there was no memory to render it.
pub type RenderedFile = (u32, Result<WrittenFile, OutOfMemory>);

impl WrittenFile {
    /// A file written as it renders from the tree.
    pub fn from_tree(bytes: Vec<u8>) -> Result<Self, OutOfMemory> {
        Ok(Self {
            from_tree: fallible::copy_bytes(&bytes)?,
            bytes,
            edited: true,
        })
    }

    /// The file as a place that was not edited gives it.
    fn left_as_loaded(mut self) -> Self {
        self.edited = false;
        self
    }

    /// Whether its text was kept, with the edits written into it.
    pub fn keeps_its_text(&self) -> bool {
        self.bytes != self.from_tree
    }
}

/// The anchor on a file's root, as its stream record keeps it. See
/// [`IncludedStream::root_anchor`].
fn root_anchor(stream: Option<&IncludedStream>) -> Option<String> {
    stream.and_then(|stream| stream.root_anchor.clone())
}

/// Whether a file's stream record asks for the file to be written back
/// whatever its content. See [`IncludedStream::rewrite`].
fn rewritten(stream: Option<&IncludedStream>) -> bool {
    stream.is_some_and(|stream| stream.rewrite)
}

/// `bytes`, the file `source` rebuilt from `roots`, ending the way the source
/// does: without a line break, or with the blank lines it has at its end. See
/// [`with_ending`].
///
/// Whose the blank lines at the end are is for the tree the file was loaded
/// as to say (see [`ending_of`]), and that one is not at hand here: `roots`
/// can hold an edit. So a source that ends in anything but one line break is
/// read once more. That is rare, and only a file that changed gets here.
///
/// A file with no root has nothing its end belongs to, and one that does not
/// read back has no tree to ask. Both only lose a line break added to them.
pub fn with_ending_of(
    bytes: Vec<u8>,
    source: Option<&str>,
    roots: &[YamlNode],
) -> Result<Vec<u8>, OutOfMemory> {
    let Some(source) = source else {
        return Ok(bytes);
    };

    let ends_in_one_line_break =
        split_ending(source).is_some_and(|(_, ending)| matches!(ending, "\n" | "\r\n" | "\r"));
    if ends_in_one_line_break {
        return Ok(bytes);
    }

    // Whether the file was loaded with the lenient reader is not known here.
    // That one reads every text the strict one does, and the same way.
    let lenient = ParseOptions {
        lenient_flow_indent: true,
    };
    let loaded = match compose_with(source, lenient) {
        Ok(loaded) => loaded,
        Err(error) if error.kind == ScanErrorKind::OutOfMemory => return Err(OutOfMemory),
        Err(_) => Vec::new(),
    };
    if loaded.is_empty() {
        return Ok(without_added_line_break(bytes, source, roots));
    }

    match ending_of(source, &loaded) {
        Some(ending) => with_ending(bytes, roots, ending),
        None => Ok(bytes),
    }
}

/// `bytes`, the file `source` edited in place as `roots`, ending in a line
/// break only where the source does.
///
/// An edit in place leaves the end of the file as it is, blank lines and all.
/// Only a line break it wrote below a new last line goes.
pub fn without_added_line_break(bytes: Vec<u8>, source: &str, roots: &[YamlNode]) -> Vec<u8> {
    let text = source.strip_prefix('\u{feff}').unwrap_or(source);
    let ends_without_line_break = !text.is_empty() && !text.ends_with(['\n', '\r']);

    if ends_without_line_break {
        without_last_line_breaks(bytes, roots)
    } else {
        bytes
    }
}

/// `bytes`, the stream `roots` written, without the line breaks at its end.
/// They stay where the last of them is part of a value: see
/// [`block_scalar_at_end`].
fn without_last_line_breaks(mut bytes: Vec<u8>, roots: &[YamlNode]) -> Vec<u8> {
    let line_breaks = bytes
        .iter()
        .rev()
        .take_while(|&&byte| matches!(byte, b'\n' | b'\r'))
        .count();
    let content_end = bytes.len() - line_breaks;

    let ends_in_value = matches!(
        block_scalar_at_end(roots, &bytes[..content_end]),
        Some(BlockScalarEnd::LineBreak)
    );
    if !ends_in_value {
        bytes.truncate(content_end);
    }
    bytes
}

/// The text of a file written from `roots`, after the text of a file that
/// held no root, if it was one (see [`IncludedStream::rootless_text`]). It
/// ends like `source`, the text the file was read from.
fn emit_file(
    roots: Vec<YamlNode>,
    stream: Option<&IncludedStream>,
    source: Option<&str>,
    rebuild: Rebuild,
) -> Result<Vec<u8>, OutOfMemory> {
    let rootless_text = stream.and_then(|stream| stream.rootless_text.as_deref());
    after_rootless_text(rootless_text, roots, |roots| {
        let bytes = run_emitter(
            NullStyle::Null,
            DumpConfig::laid_out_like(&roots),
            |emitter| {
                write_stream(emitter, &roots, rebuild);
            },
        )?;
        with_ending_of(bytes, source, &roots)
    })
}

/// The text of a file written as `roots` by `emit`, after `rootless_text`
/// on a line of its own when the file held no root.
///
/// Such a file reads as an empty mapping. While its content still is one, the
/// file is written as just its own text: a `{}` after it would read the same
/// through the include, but turn a file that read as nothing into one that
/// reads as a mapping.
fn after_rootless_text(
    rootless_text: Option<&str>,
    roots: Vec<YamlNode>,
    emit: impl FnOnce(Vec<YamlNode>) -> Result<Vec<u8>, OutOfMemory>,
) -> Result<Vec<u8>, OutOfMemory> {
    let Some(rootless_text) = rootless_text else {
        return emit(roots);
    };

    if matches!(roots.as_slice(), [root] if is_bare_empty_mapping(root)) {
        return fallible::copy_bytes(rootless_text.as_bytes());
    }

    let mut bytes = Output::default();
    bytes.push_str(rootless_text);
    if !bytes.is_empty() && !bytes.ends_with(b"\n") && !bytes.ends_with(b"\r") {
        bytes.push(b'\n');
    }
    bytes.extend_from_slice(&emit(roots)?);
    bytes.into_bytes()
}

/// Whether `node` is an empty mapping with nothing else to write: no tag, no
/// anchor and no comments.
fn is_bare_empty_mapping(node: &YamlNode) -> bool {
    let comments = node.comments();
    matches!(&node.kind, YamlNodeKind::Mapping(pairs) if pairs.is_empty())
        && node.tag().is_none()
        && node.anchor().is_none()
        && comments.head.is_empty()
        && comments.inline.is_none()
        && comments.foot.is_empty()
}

/// What a file that holds content holds.
#[derive(Clone, Copy)]
enum FileContent<'a> {
    /// A node of the tree, as an `!include` resolved it.
    Node(&'a YamlNode),
    /// The entries a merge directory took from the file's root; `shell` is
    /// that root without them.
    Merged {
        shell: &'a YamlNode,
        entries: Entries<'a>,
    },
}

impl<'a> FileContent<'a> {
    fn modified(self) -> bool {
        match self {
            Self::Node(node) => local_modified(node),
            Self::Merged { shell, entries } => shell.modified || entries.modified(),
        }
    }

    /// The file's root. The directive that includes the file is left off:
    /// it belongs to the file that includes this one.
    fn to_root(self) -> YamlNode {
        let mut root = match self {
            Self::Node(node) => node.clone(),
            Self::Merged { shell, entries, .. } => entries.in_root(shell),
        };
        root.set_source(None);
        root
    }

    /// The entries of the content, for the directory include it is the
    /// content of.
    fn entries(self) -> Option<Entries<'a>> {
        match self {
            Self::Node(node) => Entries::of(node),
            Self::Merged { entries, .. } => Some(entries),
        }
    }
}

/// A run of entries of a mapping or a sequence: its pairs or its items.
#[derive(Clone, Copy)]
enum Entries<'a> {
    Pairs(&'a [(YamlNode, YamlNode)]),
    Items(&'a [YamlNode]),
}

impl<'a> Entries<'a> {
    /// The entries of `node`, when it is a mapping or a sequence.
    fn of(node: &'a YamlNode) -> Option<Self> {
        match &node.kind {
            YamlNodeKind::Mapping(pairs) => Some(Self::Pairs(pairs)),
            YamlNodeKind::Sequence(items) => Some(Self::Items(items)),
            _ => None,
        }
    }

    fn len(self) -> usize {
        match self {
            Self::Pairs(pairs) => pairs.len(),
            Self::Items(items) => items.len(),
        }
    }

    /// The node the entry at `index` starts with: a pair's key, or the item.
    fn start_of(self, index: usize) -> &'a YamlNode {
        match self {
            Self::Pairs(pairs) => &pairs[index].0,
            Self::Items(items) => &items[index],
        }
    }

    /// Whether the entry at `index` is written with a bracket first. A key is
    /// not counted as such: it can get a `?` in front of it.
    fn starts_with_bracket(self, index: usize) -> bool {
        match self {
            Self::Pairs(_) => false,
            Self::Items(items) => opens_with_bracket(&items[index]),
        }
    }

    /// The node the entry at `index` ends with: a pair's value, or the item.
    fn end_of(self, index: usize) -> &'a YamlNode {
        match self {
            Self::Pairs(pairs) => &pairs[index].1,
            Self::Items(items) => &items[index],
        }
    }

    /// The first `count` entries, and the ones after them.
    fn split_at(self, count: usize) -> (Self, Self) {
        match self {
            Self::Pairs(pairs) => {
                let (own, rest) = pairs.split_at(count);
                (Self::Pairs(own), Self::Pairs(rest))
            }
            Self::Items(items) => {
                let (own, rest) = items.split_at(count);
                (Self::Items(own), Self::Items(rest))
            }
        }
    }

    /// The node a single entry stands for: a pair's value, or the item.
    fn single(self) -> &'a YamlNode {
        match self {
            Self::Pairs(pairs) => &pairs[0].1,
            Self::Items(items) => &items[0],
        }
    }

    /// Whether an entry changed in the file it sits in. A value that is an
    /// include boundary owns its own file, so a change inside it does not
    /// count.
    fn modified(self) -> bool {
        match self {
            Self::Pairs(pairs) => pairs
                .iter()
                .any(|(key, value)| local_modified(key) || place_modified(value)),
            Self::Items(items) => items.iter().any(place_modified),
        }
    }

    /// `shell`, holding these entries.
    fn in_root(self, shell: &YamlNode) -> YamlNode {
        let mut root = shell.clone();
        root.kind = match self {
            Self::Pairs(pairs) => YamlNodeKind::Mapping(pairs.to_vec()),
            Self::Items(items) => YamlNodeKind::Sequence(items.to_vec()),
        };
        root
    }
}

/// A file a directory include read, with the entries of the directory's
/// content that came from it.
#[derive(Clone, Copy)]
struct MemberFile<'a> {
    /// Which directive read the directory.
    form: DirectoryForm,
    member: &'a DirectoryMember,
    entries: Entries<'a>,
}

impl<'a> MemberFile<'a> {
    /// The file's documents, each with the entries that came from it.
    fn documents(self) -> impl Iterator<Item = (&'a MemberDocument, Entries<'a>)> {
        let mut rest = self.entries;
        self.member.documents.iter().map(move |document| {
            let (own, after) = rest.split_at(document.layout.entry_count());
            rest = after;
            (document, own)
        })
    }

    /// Whether the file's own text changed. A document that is a directive
    /// does not change: its content belongs to the file it includes.
    fn modified(self) -> bool {
        self.documents().any(|(document, entries)| {
            document.stream.rewrite
                || match &document.layout {
                    DocumentLayout::Whole => place_modified(entries.single()),
                    DocumentLayout::Merged { shell, .. } => {
                        shell.source().is_none()
                            && FileContent::Merged { shell, entries }.modified()
                    }
                    DocumentLayout::Removed => true,
                }
        })
    }

    /// The file rendered from the tree, every document with its own stream
    /// parts around it. It ends like `source`, the text it was read from.
    fn emit(self, source: Option<&str>) -> Result<Vec<u8>, OutOfMemory> {
        let mut roots: Vec<YamlNode> = Vec::new();
        // The empty documents around a removed document were not removed with
        // it: they go before the next document, or after the last one.
        let mut carried: Vec<EmptyDocument> = Vec::new();

        // The documents' texts were split from the file as it was read. With
        // one of its documents gone, the file is rebuilt from the tree.
        let removed_any = self
            .member
            .documents
            .iter()
            .any(|document| matches!(document.layout, DocumentLayout::Removed));

        for (document, entries) in self.documents() {
            let Some(mut root) = self.document_root(document, entries) else {
                if let Some(empty) = document.stream.empty_documents.as_deref() {
                    carried.extend(empty.before.iter().cloned());
                    carried.extend(empty.after.iter().cloned());
                }
                continue;
            };
            if !removed_any {
                root.set_document_text(document.stream.document_text.clone());
            }

            let mut document_roots = file_roots(root, Some(&document.stream));
            if !carried.is_empty() {
                let empty = document_roots[0].empty_documents_or_default();
                empty.before.splice(0..0, carried.drain(..));
            }
            roots.extend(document_roots);
        }

        if let Some(last) = roots.last_mut() {
            let empty = last.empty_documents_or_default();
            empty.after.append(&mut carried);
        }

        // Only an empty `_named` file has root-less text: its one document is
        // the empty mapping it stands for.
        let rootless_text = self
            .member
            .documents
            .first()
            .and_then(|document| document.stream.rootless_text.as_deref());

        after_rootless_text(rootless_text, roots, |roots| {
            // With no document left, the stream is only its empty documents.
            if roots.is_empty() {
                return emit_rootless_stream(&carried, "", false);
            }
            let bytes = emit_changed_documents_with(&roots, NullStyle::Null)?;
            with_ending_of(bytes, source, &roots)
        })
    }

    /// The root `document` is written as, holding `entries`, or `None` for a
    /// document whose entry was removed.
    fn document_root(self, document: &MemberDocument, entries: Entries<'_>) -> Option<YamlNode> {
        let root = match &document.layout {
            DocumentLayout::Whole => {
                let entry = entries.single();
                match entry.source() {
                    Some(directive) => directive_root(directive, entry.anchor().map(str::to_owned)),
                    // A `_merge_list` flattens a document that is a sequence
                    // into its items. An entry replaced by a sequence is still
                    // one entry, so it is written as the one item of a
                    // sequence, or it would come back as several, or none.
                    None if self.form == DirectoryForm::MergeList
                        && matches!(entry.kind, YamlNodeKind::Sequence(_)) =>
                    {
                        let mut item = entry.clone();

                        // The comments above and below the document belong to
                        // the file's root, which is now the wrapper. On the
                        // item they would be lost, as an empty one is written
                        // inline, where a foot comment has no place. Those
                        // inside its brackets stay with it.
                        let mut wrapper = YamlNode::new(YamlNodeKind::Null, Span::default());
                        wrapper.blank_before = item.blank_before;
                        wrapper.set_head_comments(item.take_head_comments());
                        let (inside, below) = item
                            .take_foot_comments()
                            .into_iter()
                            .partition(|comment| comment.is_in_brackets());
                        item.set_foot_comments(inside);
                        wrapper.set_foot_comments(below);
                        wrapper.modified = true;
                        wrapper.kind = YamlNodeKind::Sequence(vec![item]);
                        wrapper
                    }
                    None => entry.clone(),
                }
            }
            DocumentLayout::Merged { shell, .. } => match shell.source() {
                Some(directive) => directive_root(directive, shell.anchor().map(str::to_owned)),
                None => entries.in_root(shell),
            },
            DocumentLayout::Removed => return None,
        };
        Some(root)
    }
}

/// A document root that is only the directive `source`, under `anchor`, as a
/// file whose root is a directive holds it. The resolved node's comments and
/// tag are not taken along: they are the content's, which another file holds.
/// The directive's own comments and anchor are this file's, so they are.
fn directive_root(source: &IncludeSource, anchor: Option<String>) -> YamlNode {
    let mut root = YamlNode::new(YamlNodeKind::Null, Span::default());
    root.set_anchor(anchor);
    root.set_source(Some(Box::new(IncludeSource {
        copy_id: 0,
        tag: source.tag.clone(),
        target: source.target.clone(),
        target_style: source.target_style,
        target_file_id: source.target_file_id,
        included: None,
        comments: source.comments.clone(),
    })));
    root
}

/// The roots a file is written as: `root`, with the file's own stream parts
/// around it, then the file's later documents, which were never read.
fn file_roots(mut root: YamlNode, stream: Option<&IncludedStream>) -> Vec<YamlNode> {
    apply_stream(&mut root, stream);

    let mut roots = vec![root];
    if let Some(stream) = stream {
        roots.extend(stream.later_documents.iter().cloned());
    }
    roots
}

/// Give `root` a file's own stream parts, so it emits as that file's root.
fn apply_stream(root: &mut YamlNode, stream: Option<&IncludedStream>) {
    let Some(stream) = stream else {
        root.set_empty_documents(None);
        root.set_directives(Box::default());
        root.explicit_start = false;
        root.set_document_spacing(None);
        return;
    };

    root.set_empty_documents(stream.empty_documents.clone());
    root.set_directives(stream.directives.clone());
    root.explicit_start = stream.explicit_start;
    root.set_document_spacing(stream.document_spacing.clone());
}

/// An edit to a directory include's content that none of the files it read
/// can store, so write-back refuses it rather than dropping it.
#[derive(Debug)]
pub struct UnstorableEdit {
    /// Which directive read the directory.
    pub form: DirectoryForm,
    /// The directory.
    pub path: PathBuf,
    /// What happened to the content.
    pub change: DirectoryChange,
}

/// Walk a resolved include tree and produce `(target_file_id, file_bytes)` for
/// every file an include boundary writes back. Nested includes within each
/// file are restored to their directive form.
///
/// A file whose own content is unmodified re-emits **verbatim** from its
/// cached original source (`file_sources`, indexed by `file_id`), so an
/// untouched included file is reproduced byte-for-byte, exactly as the root
/// document does. A file a plain `!include` reads whose content changed is
/// written as its own text with the edits in it, and rebuilt from the AST only
/// where they do not fit. A file of an `!include_dir_*` directory rebuilds the
/// documents that changed and keeps the others as their source text. This
/// keeps writing back a split configuration from reflowing what the edit never
/// touched.
///
/// Fails on an edit to a directory include's content that none of its files
/// can store.
pub fn collect_include_changes(
    nodes: &[YamlNode],
    file_sources: &FileSources,
) -> Result<Vec<RenderedFile>, UnstorableEdit> {
    let mut out = Vec::new();
    for node in nodes {
        walk_boundaries(node, &mut |boundary| {
            let Boundary::File(file, file_id) = boundary else {
                return;
            };
            let cached = text_of(file_sources, file_id);
            let written = match cached {
                Some(src) if !file.modified() => fallible::copy_bytes(src.as_bytes())
                    .and_then(WrittenFile::from_tree)
                    .map(WrittenFile::left_as_loaded),
                _ => file.emit(cached),
            };
            out.push((file_id, written));
        })?;
    }
    Ok(out)
}

/// Like [`collect_include_changes`], but every file is rendered from the
/// tree, also one that is unmodified or could keep its text. Each still ends
/// its lines and its text the way its cached source does, as a file rebuilt
/// for an edit that does not fit its text would.
pub fn collect_include_renderings(
    nodes: &[YamlNode],
    file_sources: &FileSources,
) -> Result<Vec<RenderedFile>, UnstorableEdit> {
    let mut out = Vec::new();
    for node in nodes {
        walk_boundaries(node, &mut |boundary| {
            let Boundary::File(file, file_id) = boundary else {
                return;
            };
            let source = text_of(file_sources, file_id);
            let rendered = file
                .emit(source)
                .and_then(|written| WrittenFile::from_tree(written.from_tree))
                .map(|written| match file.modified() {
                    true => written,
                    false => written.left_as_loaded(),
                });
            out.push((file_id, rendered));
        })?;
    }
    Ok(out)
}

/// Like [`collect_include_changes`], but only emits include files whose own
/// content was modified (ignoring changes that belong to deeper includes).
/// Used by `YAMLRocksDocument.save` to write back just the changed files.
///
/// A file that is not modified is given as it was loaded when `has_a_say`
/// wants it: one whose edit an earlier save wrote, and that was set back
/// since.
pub fn collect_changed_include_changes(
    nodes: &[YamlNode],
    file_sources: &FileSources,
    has_a_say: impl Fn(u32) -> bool,
) -> Result<Vec<RenderedFile>, UnstorableEdit> {
    let mut out = Vec::new();
    for node in nodes {
        walk_boundaries(node, &mut |boundary| {
            let Boundary::File(file, file_id) = boundary else {
                return;
            };
            let source = text_of(file_sources, file_id);
            if file.modified() {
                out.push((file_id, file.emit(source)));
            } else if let Some(source) = source.filter(|_| has_a_say(file_id)) {
                let loaded = fallible::copy_bytes(source.as_bytes())
                    .and_then(WrittenFile::from_tree)
                    .map(WrittenFile::left_as_loaded);
                out.push((file_id, loaded));
            }
        })?;
    }
    Ok(out)
}

/// The `file_id` of every included file in `nodes` whose own content was
/// modified.
///
/// Fails as [`collect_include_changes`] does.
pub fn edited_include_files(nodes: &[YamlNode]) -> Result<Vec<u32>, UnstorableEdit> {
    let mut edited = Vec::new();
    for node in nodes {
        walk_boundaries(node, &mut |boundary| {
            if let Boundary::File(file, file_id) = boundary {
                if file.modified() {
                    edited.push(file_id);
                }
            }
        })?;
    }
    Ok(edited)
}

/// Every use of a secret in `nodes`, in document order. See [`SecretUse`].
///
/// Fails as [`collect_include_changes`] does.
pub fn collect_secret_uses(nodes: &[YamlNode]) -> Result<Vec<SecretUse<'_>>, UnstorableEdit> {
    let mut uses = Vec::new();
    for node in nodes {
        walk_boundaries(node, &mut |boundary| {
            if let Boundary::Secret(secret) = boundary {
                uses.push(secret);
            }
        })?;
    }
    Ok(uses)
}

/// What another file holds of the tree.
enum Boundary<'a> {
    /// An included file and its `file_id`, written from the tree as a whole.
    File(IncludedFile<'a>, u32),
    /// A secret, one entry of a `secrets.yaml`.
    Secret(SecretUse<'a>),
}

/// One `!secret` in the tree, with the content it resolved to.
pub struct SecretUse<'a> {
    pub origin: &'a SecretOrigin,
    content: FileContent<'a>,
}

impl SecretUse<'_> {
    /// The file and the offset of the `!secret` the content stands at, which
    /// tells this use from every other one of its secret. A detached copy
    /// has the position it was copied from, and a
    /// [`copy_id`](IncludeSource::copy_id) of its own.
    pub fn place(&self) -> (u32, usize, u64) {
        let node = match self.content {
            FileContent::Node(node) => node,
            FileContent::Merged { shell, .. } => shell,
        };
        let copy_id = node.source().map_or(0, |source| source.copy_id);
        (node.span.file_id, node.span.offset, copy_id)
    }

    /// Whether an edit changed the content.
    pub fn modified(&self) -> bool {
        self.content.modified()
    }

    /// The content as a node of the `secrets.yaml`, in the place of `loaded`,
    /// the value the file has there. What the content took over from the
    /// place of its `!secret` is that of `loaded` again.
    pub fn in_place_of(&self, loaded: &YamlNode) -> YamlNode {
        let mut value = self.content.to_root();
        value.take_position_of(loaded);
        value.set_serial(0);
        value.set_anchor(loaded.anchor().map(str::to_owned));
        value.set_starts_below_introducer(loaded.starts_below_introducer());
        value.set_properties_below_introducer(loaded.properties_below_introducer());
        value.set_blank_below_introducer(loaded.blank_run_below_introducer());
        value.take_flow_place_of(loaded);
        apply_stream(&mut value, None);
        value.set_document_text(None);
        // It is the directive that an edit added, not the entry.
        if value.is_added() {
            value.set_source_place(None);
        }

        // The text it lost entries of was measured from the `!secret`.
        if let Some(SourcePlace::WithoutEntries { text, .. }) = value.source_place_mut() {
            if let Some(loaded) = loaded.loaded_text() {
                *text = loaded;
            }
        }

        // Its entries got a serial to tell two uses of it apart, which the
        // emitter reads as entries an edit made. Those have no position.
        let wleft_as_loaded = |node: &YamlNode| node.span.offset != 0;
        match &mut value.kind {
            YamlNodeKind::Mapping(pairs) => {
                for (key, _) in pairs.iter_mut().filter(|(key, _)| wleft_as_loaded(key)) {
                    key.set_serial(0);
                }
            }
            YamlNodeKind::Sequence(items) => {
                for item in items.iter_mut().filter(|item| wleft_as_loaded(item)) {
                    item.set_serial(0);
                }
            }
            _ => {}
        }
        value
    }
}

/// Walk the AST in document order and invoke `visit` for everything a boundary
/// (a node a directive resolved to) keeps in another file. Shared by the
/// write-back collectors above, which differ only in what they do at each.
fn walk_boundaries<'a>(
    node: &'a YamlNode,
    visit: &mut impl FnMut(Boundary<'a>),
) -> Result<(), UnstorableEdit> {
    // Grow the native stack on demand: this recurses once per nesting level over
    // attacker-controlled AST depth. See [`crate::stack`].
    crate::stack::guard(|| walk_boundaries_inner(node, visit))
}

fn walk_boundaries_inner<'a>(
    node: &'a YamlNode,
    visit: &mut impl FnMut(Boundary<'a>),
) -> Result<(), UnstorableEdit> {
    if let Some(source) = node.source() {
        visit_include_chain(FileContent::Node(node), source, visit)?;
    }
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => {
            for (key, val) in pairs {
                walk_boundaries(key, visit)?;
                walk_boundaries(val, visit)?;
            }
        }
        YamlNodeKind::Sequence(items) => {
            for item in items {
                walk_boundaries(item, visit)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Visit each file along the include chain that starts at `source`, from the
/// file the parent includes down to the one that holds `content`. A chain
/// that ends at a directory include goes on to every file the directory read.
/// One that ends at a `!secret` ends in an entry of a `secrets.yaml`, and one
/// that ends at an `!env_var` in no file. Nothing changes the content of
/// that: it is a string, which only an assignment replaces, directive and all.
fn visit_include_chain<'a>(
    content: FileContent<'a>,
    mut source: &'a IncludeSource,
    visit: &mut impl FnMut(Boundary<'a>),
) -> Result<(), UnstorableEdit> {
    loop {
        let Some(file_id) = source.target_file() else {
            if let Some(directory) = source.directory() {
                visit_directory(content.entries(), directory, visit)?;
            }
            if let Some(origin) = source.secret() {
                visit(Boundary::Secret(SecretUse { origin, content }));
            }
            return Ok(());
        };

        let stream = source.file_stream();
        let Some(inner) = source.root_directive() else {
            let file = IncludedFile::Content { content, stream };
            visit(Boundary::File(file, file_id));
            return Ok(());
        };

        let file = IncludedFile::Directive { stream, inner };
        visit(Boundary::File(file, file_id));
        source = inner;
    }
}

/// Visit each file a directory include read, with the run of `entries` (the
/// directory's content) that came from it.
///
/// Fails when an edit left the content with entries none of the files can
/// store. The edits that do are recorded on the directory as they happen; an
/// edit that went around that record (turning the content into an alias, say)
/// shows as entries that no longer line up with the files.
fn visit_directory<'a>(
    entries: Option<Entries<'a>>,
    directory: &'a IncludedDirectory,
    visit: &mut impl FnMut(Boundary<'a>),
) -> Result<(), UnstorableEdit> {
    let unstorable = |change| UnstorableEdit {
        form: directory.form,
        path: directory.path.clone(),
        change,
    };
    if let Some(change) = directory.change() {
        return Err(unstorable(change));
    }
    let Some(mut rest) = entries.filter(|entries| lines_up(*entries, directory)) else {
        return Err(unstorable(DirectoryChange::Replaced));
    };

    for member in &directory.members {
        let (own, after) = rest.split_at(member.entry_count());
        rest = after;

        let file = MemberFile {
            form: directory.form,
            member,
            entries: own,
        };
        visit(Boundary::File(IncludedFile::Member(file), member.file_id));

        // A document whose root is a directive holds none of the entries
        // itself: they are the content of the file at the end of its chain.
        for (document, entries) in file.documents() {
            let DocumentLayout::Merged { shell, .. } = &document.layout else {
                continue;
            };
            if let Some(directive) = shell.source() {
                let content = FileContent::Merged { shell, entries };
                visit_include_chain(content, directive, visit)?;
            }
        }
    }
    Ok(())
}

/// Whether `entries` are what the files `directory` read account for: pairs
/// for the named forms, items for the list forms, as many as the files hold.
fn lines_up(entries: Entries<'_>, directory: &IncludedDirectory) -> bool {
    let kind_matches = matches!(
        (entries, directory.form),
        (
            Entries::Pairs(_),
            DirectoryForm::Named | DirectoryForm::MergeNamed
        ) | (
            Entries::Items(_),
            DirectoryForm::List | DirectoryForm::MergeList
        )
    );
    kind_matches && entries.len() == directory.entry_count()
}

/// Whether a node's *own* file content was modified, that is, a modification that
/// is not delegated to a nested include boundary (which owns its own file).
pub fn local_modified(node: &YamlNode) -> bool {
    // Grow the native stack on demand: the entries recurse back here once per
    // nesting level over attacker-controlled depth. See [`crate::stack`].
    node.modified
        || Entries::of(node).is_some_and(|entries| crate::stack::guard(|| entries.modified()))
}

/// Whether `node` changed in the file it sits in. For a node an include
/// directive resolved to, that is only its directive, like an anchor set on
/// it: its content is in the file the directive reads, which owns any change
/// to it.
pub fn place_modified(node: &YamlNode) -> bool {
    match node.source() {
        Some(_) => directive_modified(node),
        None => local_modified(node),
    }
}

/// Whether the include directive `node` was resolved from changed, like an
/// anchor set on it. `false` for a node no directive resolved to.
fn directive_modified(node: &YamlNode) -> bool {
    node.source()
        .and_then(|source| source.comments.as_deref())
        .is_some_and(|comments| comments.modified)
}

/// Which head comments of a directive stand between its introducer and the
/// directive itself, see [`RoundTripEmitter::emit_directive_value`].
#[derive(Clone, Copy)]
enum DirectiveHead {
    /// All of them: the value of an implicit key has no other place for one,
    /// the lines above the key are the key's.
    AllBelowKey,
    /// The ones marked as below the introducer. The others stand above a dash
    /// or above the `:` of an explicit key, where the caller wrote them.
    MarkedBelow,
}

/// Whether the directive `val` goes below its implicit key with comment lines
/// between the two (`key:`, `# note`, `!include file`), as
/// [`RoundTripEmitter::goes_below_key`] tells for any other value. One below a
/// comment on the key's line has its lines marked, and needs no help.
fn directive_goes_below_key(val: &YamlNode) -> bool {
    let comments = written_comments(val);

    !comments.inline_before_value && comments.head_below_key().next().is_some()
}

/// Whether `node` is a null written as its properties alone (`key: !t`,
/// `[!t , a]`, `!!str : v`): a loaded null the author wrote with a tag or an
/// anchor, or a synthetic null with a tag. It keeps that form in every
/// position. Adding a token would change the value: `!t null` is the string
/// "null" under the tag `!t`, and `!!str null` is the string "null" where
/// `!!str` alone is the empty string. Any other synthetic null is left to the
/// document's null style, as the fast encoder does.
fn is_property_only_null(node: &YamlNode) -> bool {
    matches!(node.kind, YamlNodeKind::Null)
        && (node.tag().is_some() || (!node.synthetic && node.anchor().is_some()))
}

/// Whether `node` is a loaded null without properties: an entry the author
/// left empty (`key:`, `-`, `{a: , b: 1}`), with at most a comment.
pub(super) fn is_loaded_empty(node: &YamlNode) -> bool {
    matches!(node.kind, YamlNodeKind::Null)
        && !node.synthetic
        && node.tag().is_none()
        && node.anchor().is_none()
}

/// Whether a node represents an empty scalar (renders as nothing after `key:`).
fn is_empty_scalar(node: &YamlNode) -> bool {
    match &node.kind {
        YamlNodeKind::Null => true,
        YamlNodeKind::Scalar(value, ScalarStyle::Plain) => value.is_empty(),
        _ => false,
    }
}

/// Whether the scalar `node` still has the value and the style of a source
/// that wrote a YAML 1.1 line break (NEL, LS, PS) in it raw, which its
/// verbatim source shows (the composer keeps it for such a scalar). Rebuilt in
/// its own style, it keeps that character raw, so a document re-emits what
/// was loaded; every other scalar has it escaped.
///
/// A new value is a new node, without a source. A comment set on the node
/// leaves both alone, so the scalar stays as it was written. A style set on
/// it does not: the scalar is then written anew, and the source no longer
/// starts the way that style does.
///
/// This is decided for the whole scalar, so it has to hold for every such
/// character in it. A double-quoted source can write one raw and escape the
/// next (`\L`, `\u2028`); rebuilt raw, the escaped one would become a line
/// break to PyYAML. The value then holds more of them than the source wrote
/// raw, and the scalar is escaped as a whole.
fn keeps_raw_yaml_11_breaks(node: &YamlNode) -> bool {
    let YamlNodeKind::Scalar(value, style) = &node.kind else {
        return false;
    };

    node.comments().raw.is_some_and(|raw| {
        // The source of a block scalar starts at its indicator, and a comment
        // on that header line is not part of the value: count the body only.
        let body = match style {
            ScalarStyle::Literal | ScalarStyle::Folded => {
                raw.split_once(['\n', '\r']).map_or("", |(_, body)| body)
            }
            _ => raw,
        };
        let written_raw = yaml_11_line_breaks_in(body);
        written_raw > 0
            && written_raw == yaml_11_line_breaks_in(value)
            && written_style(raw) == *style
    })
}

/// How many YAML 1.1 line breaks (NEL, LS, PS) `text` holds.
fn yaml_11_line_breaks_in(text: &str) -> usize {
    text.chars()
        .filter(|&c| crate::emit_util::is_yaml_11_line_break(c))
        .count()
}

/// The source `raw` of a block scalar without the comment behind its header,
/// when it has one there and that is not `comment`. `None` otherwise.
pub(super) fn without_other_header_comment(raw: &str, comment: Option<&str>) -> Option<String> {
    if !raw.starts_with(['|', '>']) {
        return None;
    }

    let header_end = raw.find(['\n', '\r']).unwrap_or(raw.len());
    let (header, body) = raw.split_at(header_end);
    let (indicators, written) = header.split_once('#')?;
    if comment.map(str::trim) == Some(written.trim()) {
        return None;
    }
    Some(format!(
        "{}{body}",
        indicators.trim_end_matches([' ', '\t'])
    ))
}

/// The style the verbatim source `raw` of a scalar is written in, which its
/// first character tells.
fn written_style(raw: &str) -> ScalarStyle {
    match raw.as_bytes().first() {
        Some(b'"') => ScalarStyle::DoubleQuoted,
        Some(b'\'') => ScalarStyle::SingleQuoted,
        Some(b'|') => ScalarStyle::Literal,
        Some(b'>') => ScalarStyle::Folded,
        _ => ScalarStyle::Plain,
    }
}

/// Whether a plain scalar's content would be misread inside a flow collection.
/// The flow indicators `,` `[` `]` `{` `}` end an entry or the collection, and a
/// `: ` (colon then space) or a trailing `:` starts a mapping value, so a plain
/// scalar containing any of them must be quoted when emitted in flow context.
pub(crate) fn plain_unsafe_in_flow(value: &str) -> bool {
    value
        .bytes()
        .any(|b| matches!(b, b',' | b'[' | b']' | b'{' | b'}'))
        || value.contains(": ")
        || value.ends_with(':')
}

/// Whether a plain scalar's text, written as is, reads back as that same plain
/// scalar in any position the emitter writes it. It does not when it is a lone
/// `-`, `?` or `:`, or starts with one followed by a space (an entry, a key, a
/// value), or holds `: ` (a value indicator) or ` #` (a comment). A trailing `:`
/// makes a value read as a mapping key. Right before a key's own `:`
/// (`before_colon`), a lone indicator and a trailing `:` are plain text: the
/// `:` that follows keeps them from standing alone (`-: v`, `a:: v`).
///
/// At the start of a line (`line_start`, column 0 with nothing before it: a
/// root scalar, a key of a root block mapping) two more starts mean something
/// else. A `%` opens a directive, and `---` or `...` followed by white space
/// or the end of the line is a document marker. A key's `:` right after a bare
/// marker keeps it plain (`---: v`).
///
/// The scanner never reads such a plain scalar on its own; one reaches the
/// emitter when the source put it next to a character that kept it plain, or
/// indented it where the emitter writes it at column 0.
pub(crate) fn plain_reads_back(value: &str, before_colon: bool, line_start: bool) -> bool {
    let holds_indicator = value.contains(": ")
        || value.contains(" #")
        || value.contains("\t#")
        || ["- ", "? ", ": "]
            .iter()
            .any(|indicator| value.starts_with(indicator));
    if holds_indicator {
        return false;
    }

    if line_start && starts_like_directive_or_marker(value, before_colon) {
        return false;
    }

    let stands_alone = matches!(value, "-" | "?" | ":") || value.ends_with(':');
    before_colon || !stands_alone
}

/// Whether text written at column 0 starts a directive (`%`) or a document
/// marker (`---` or `...` followed by white space, a line break, or the end of
/// the line). `before_colon` says a key's `:` follows the text directly, which
/// ends the line's first token for a bare `---` or `...`.
fn starts_like_directive_or_marker(text: &str, before_colon: bool) -> bool {
    if text.starts_with('%') {
        return true;
    }

    let Some(rest) = text
        .strip_prefix("---")
        .or_else(|| text.strip_prefix("..."))
    else {
        return false;
    };

    match rest.chars().next() {
        None => !before_colon,
        Some(next) => matches!(next, ' ' | '\t' | '\n' | '\r'),
    }
}

/// The first item of `item` when that is a nested sequence written in the
/// compact form (`- - 1`), with its first dash on the line of `item`'s own.
/// This is what `emit_sequence_item_body_inner` decides by.
///
/// A comment set behind the dash (`- # note`) takes that line, so the items
/// go below it, and they stay there for comment lines set below the dash
/// since. A load gives a compact sequence neither.
pub(crate) fn compact_first_item(item: &YamlNode) -> Option<&YamlNode> {
    let YamlNodeKind::Sequence(items) = &item.kind else {
        return None;
    };
    let on_the_dash_line = item.style == NodeStyle::Block
        && item.compact
        && item.source().is_none()
        && item.anchor().is_none()
        && item.tag().is_none()
        && item.comments().inline.is_none()
        && !item.comments().opens_below_introducer();
    if on_the_dash_line {
        items.first()
    } else {
        None
    }
}

/// Whether a block mapping key is written in the explicit `?`/`:` form rather
/// than as an implicit `key:`. This is the one place that decides it; `is_first`
/// says whether the key opens its mapping.
///
/// - The author wrote the `?`: it stays. Every key can open a `? ` line, an
///   empty one included (a bare `?`).
/// - The key cannot be written on one line, which an implicit key must be: a
///   non-empty block collection, a block scalar (literal/folded), or a flow
///   collection whose comments spread it over several lines. Found by the
///   `roundtrip` fuzz target.
/// - A synthetic (dump-path) key with a tag or anchor that does not open its
///   mapping: the fast emitter writes it as `? !tag key`, and the `represent`
///   output must match it byte for byte. A loaded key keeps its inline
///   property (`!tag key:`), which its source already reads back as.
///
/// Everything else (plain or quoted scalars, aliases, empty keys, single-line
/// flow collections) stays implicit.
fn key_needs_explicit(key: &YamlNode, is_first: bool) -> bool {
    if key.explicit_key {
        return true;
    }

    let spans_lines = match &key.kind {
        YamlNodeKind::Mapping(m) if key.style == NodeStyle::Block => !m.is_empty(),
        YamlNodeKind::Sequence(s) if key.style == NodeStyle::Block => !s.is_empty(),
        YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_) => flow_holds_comments(key),
        YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded) => true,
        _ => false,
    };
    if spans_lines {
        return true;
    }

    !is_first && key.synthetic && (key.tag().is_some() || key.anchor().is_some())
}

/// Write `comment` from its `#` through the blanks its line ends in.
pub(super) fn push_comment(output: &mut Output, comment: CommentText<'_>) {
    output.extend_from_slice(comment.sign().as_bytes());
    output.extend_from_slice(comment.text.as_bytes());
    output.extend_from_slice(comment.line_end_blanks.as_bytes());
}

/// The comment `key`, of a block mapping, holds as its inline one, which has
/// no place behind a key: its `:` follows. Only a block scalar has one there,
/// behind its header (`? | # note`), and writes it itself.
fn comment_behind_key(key: &YamlNode) -> Option<CommentText<'_>> {
    let is_block_scalar = matches!(
        key.kind,
        YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded)
    );
    if is_block_scalar {
        return None;
    }

    key.comments().inline_written()
}

/// Whether the block collection `node` stands where the source has none: an
/// edit added it, or put it in the place of another kind of value.
fn is_new_collection(node: &YamlNode) -> bool {
    match node.source_place() {
        Some(SourcePlace::Replacing(text)) => !text.is_block_collection,
        _ => node.serial() != 0,
    }
}

/// Whether `foot`, of a flow collection, holds a comment above its closing
/// bracket.
fn holds_closing_comment(foot: &[FootComment]) -> bool {
    foot.iter().any(|comment| comment.is_in_brackets())
}

/// The key and value of `item` when a flow sequence writes it as a pair
/// without braces (`[a: 1]`): a mapping the source wrote that way, which still
/// holds that one pair. Braces are what would hold an anchor, a tag, or a
/// comment of the mapping itself, so with one of those it gets them. So does
/// a pair with an empty key (`[: v]`, `[? ]`): next to other items that form
/// does not read back everywhere, here included (`[? : , a]`).
fn bare_pair(item: &YamlNode) -> Option<(&YamlNode, &YamlNode)> {
    let YamlNodeKind::Mapping(pairs) = &item.kind else {
        return None;
    };
    let [(key, value)] = pairs.as_slice() else {
        return None;
    };

    let comments = item.comments();
    let bare = item.compact
        && !matches!(key.kind, YamlNodeKind::Null)
        && item.style == NodeStyle::Flow
        && item.source().is_none()
        && item.anchor().is_none()
        && item.tag().is_none()
        && comments.inline.is_none()
        && comments.foot.is_empty();
    bare.then_some((key, value))
}

/// Whether a flow collection can have `value` right behind the `:` of `key`,
/// with no blank in between. The `:` ends any key in front of a bracket or a
/// value left out (`{a:[1]}`, `{a:, b: 1}`), and behind a quoted key or a flow
/// collection as key it does in front of anything (`{"a":1}`). Any other key
/// would run on into the value: `{a:1}` holds the one key `a:1`.
fn can_touch_colon(key: &YamlNode, value: &YamlNode) -> bool {
    if gained_properties(value) {
        return false;
    }

    let is_collection = |node: &YamlNode| {
        matches!(
            node.kind,
            YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_)
        )
    };
    let closes_itself = is_collection(key)
        || matches!(
            key.kind,
            YamlNodeKind::Scalar(_, ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted)
        );
    if closes_itself {
        return true;
    }

    let opens_with_bracket =
        is_collection(value) && value.anchor().is_none() && value.tag().is_none();
    value.source().is_none() && (opens_with_bracket || is_loaded_empty(value))
}

/// Whether a flow mapping entry stands between braces of its own, or is a
/// pair without them in a flow sequence (`[a: 1]`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Braces {
    Written,
    LeftOut,
}

/// Whether the flow mapping entry of `key` and `value` is written as its key
/// alone, as its source had it (`{a, b}`). The value has to be the one left
/// out there still, and the key one that reads as itself without a `:`.
///
/// A pair without braces (`[? a]`) is a pair by its `?` alone then, so its
/// key has to be one that still gets it: a key that was replaced is a new
/// node, which would read back as a plain item (`[a]`).
fn goes_without_colon(key: &YamlNode, value: &YamlNode, braces: Braces) -> bool {
    let value_left_out =
        value.colon_left_out() && value.source().is_none() && is_loaded_empty(value);
    if !value_left_out || (braces == Braces::LeftOut && !key.explicit_key) {
        return false;
    }

    // A `?` alone holds the place of a key that writes nothing.
    let writes_nothing = is_loaded_empty_key(key) && key.anchor().is_none() && key.tag().is_none();
    (key.explicit_key || !writes_nothing) && !reads_only_before_colon(key, false)
}

/// Where an entry of a block mapping stands, as far as it decides how the
/// entry is written.
#[derive(Clone, Copy)]
struct PairPlace {
    /// Whether it opens its mapping.
    is_first: bool,
    /// Whether the entry below it can start with its `:`, for a key left empty
    /// (`: value`). Below a `? key` without a `:` of its own, that one would
    /// be read as the `:` of that key.
    colon_below: bool,
}

/// The place of the entry at `index` of the block mapping that holds `pairs`.
fn place_in_mapping(pairs: &[(YamlNode, YamlNode)], index: usize) -> PairPlace {
    let colon_below = pairs.get(index + 1).is_some_and(|(key, _)| {
        !key.explicit_key
            && is_loaded_empty_key(key)
            && key.anchor().is_none()
            && key.tag().is_none()
    });

    PairPlace {
        is_first: index == 0,
        colon_below,
    }
}

/// Whether the block mapping entry of `key` and `value` is written as its key
/// alone, as its source had it (`? key`). The value has to be the one left out
/// there still, with nothing that only has a place on or above a `:`.
fn goes_without_value_indicator(key: &YamlNode, value: &YamlNode, place: PairPlace) -> bool {
    let value_left_out = key.explicit_key
        && value.colon_left_out()
        && value.source().is_none()
        && is_loaded_empty(value);
    if !value_left_out || place.colon_below || !value.comments().head.is_empty() {
        return false;
    }

    // Behind the text of a block scalar or a block collection there is no
    // place for a comment.
    let can_end_in_comment = !key.is_filled_block_collection()
        && !matches!(
            key.kind,
            YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded)
        );
    value.comments().inline.is_none() || (can_end_in_comment && !gained_comment(value))
}

/// Whether `value` was loaded without an inline comment, and an edit set one.
fn gained_comment(value: &YamlNode) -> bool {
    let Some(SourcePlace::Retouched { comments, .. }) = value.source_place() else {
        return false;
    };

    comments.inline.is_none() && value.comments().inline.is_some()
}

/// Whether `value` was loaded without an anchor and without a tag, and an edit
/// set one on it. Written into the source, that one gets a blank in front of it
/// behind any `:` (`{"a":1}` to `{"a": &x 1}`), so a rebuild writes it as well.
fn gained_properties(value: &YamlNode) -> bool {
    let Some(SourcePlace::Retouched { text, .. }) = value.source_place() else {
        return false;
    };

    let had_none = text.anchor.is_none() && text.tag.is_none();
    had_none && (value.anchor().is_some() || value.tag().is_some())
}

/// Whether the scalar `node` is written as the source `raw` kept for it. It
/// is as long as that source is its text. A source on one line, kept for the
/// escapes it writes, stays so too once the node got another comment, anchor
/// or tag, which leave the text as it was. One over several lines is written
/// anew then, as the comment would land behind its last line, and so is a
/// block scalar, whose source holds the comment behind its header.
fn replays_its_source(node: &YamlNode, raw: &str) -> bool {
    if node.replays_raw() {
        return true;
    }

    one_line_source_outlasts_retouching(node, raw)
        && matches!(node.source_place(), Some(SourcePlace::Retouched { .. }))
}

/// Whether `raw`, the source kept for the scalar `node`, still is its text
/// after an edit of its comments, anchor or tag: one line of a plain or quoted
/// scalar (see [`replays_its_source`]).
///
/// Not one with a YAML 1.1 line break in it (NEL, LS, PS): a scalar an edit
/// touched is written with those escaped (see [`keeps_raw_yaml_11_breaks`]).
pub(crate) fn one_line_source_outlasts_retouching(node: &YamlNode, raw: &str) -> bool {
    let is_block = matches!(
        node.kind,
        YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded)
    );
    !is_block && !raw.contains(['\n', '\r']) && !crate::emit_util::contains_yaml_11_line_break(raw)
}

/// Whether the plain key `key` only reads as itself with its `:` right behind
/// it: a lone `-`, or one that ends in a `:` (see [`plain_reads_back`]). With
/// `line_start`, the key is written at column 0, where a bare `---` or `...`
/// with a blank behind it is a document marker.
fn reads_only_before_colon(key: &YamlNode, line_start: bool) -> bool {
    match &key.kind {
        YamlNodeKind::Scalar(text, ScalarStyle::Plain) => {
            plain_reads_back(text, true, line_start) && !plain_reads_back(text, false, line_start)
        }
        _ => false,
    }
}

/// Whether `node`, a flow collection or a scalar, is written over several
/// lines because it holds comments, or a scalar that was read over several
/// lines and is written back as it was. A block scalar is not among those.
pub(super) fn is_kept_over_lines(node: &YamlNode) -> bool {
    flow_holds_comments(node) || holds_text_over_lines(node)
}

/// Whether `node` is, or holds at any depth, a scalar that is written back over
/// several lines as it was read. A block scalar is not among those.
fn holds_text_over_lines(node: &YamlNode) -> bool {
    // Grow the native stack on demand. See [`crate::stack`].
    crate::stack::guard(|| match &node.kind {
        YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded) => false,
        YamlNodeKind::Mapping(pairs) => pairs
            .iter()
            .any(|(key, value)| holds_text_over_lines(key) || holds_text_over_lines(value)),
        YamlNodeKind::Sequence(items) => items.iter().any(holds_text_over_lines),
        _ => node
            .comments()
            .raw
            .is_some_and(|raw| raw.contains(['\n', '\r'])),
    })
}

/// Whether a flow collection, at any depth, holds a comment inside its
/// brackets. The emitter gives each commented entry a line of its own, so such
/// a collection is written over several lines.
fn flow_holds_comments(node: &YamlNode) -> bool {
    // Grow the native stack on demand: this recurses once per nesting level of
    // a key, whose depth the input controls. See [`crate::stack`].
    crate::stack::guard(|| {
        if holds_closing_comment(node.comments().foot) {
            return true;
        }

        match &node.kind {
            YamlNodeKind::Mapping(pairs) => pairs.iter().any(|(key, value)| {
                node_has_comments(key)
                    || node_has_comments(value)
                    || flow_holds_comments(key)
                    || flow_holds_comments(value)
            }),
            YamlNodeKind::Sequence(items) => items
                .iter()
                .any(|item| node_has_comments(item) || flow_holds_comments(item)),
            _ => false,
        }
    })
}

/// Whether a mapping key was written empty in its source (`: value`, `? `, a
/// key that is only its properties, `!t : value`), so it is written empty
/// again. A synthetic null key follows the document's null style instead.
fn is_loaded_empty_key(key: &YamlNode) -> bool {
    matches!(key.kind, YamlNodeKind::Null) && !key.synthetic
}

/// Write the source of a plain or quoted scalar over several lines (`raw`), with
/// every line after its first at column `floor` or further in, which is where
/// they continue the scalar. Lines that already are stay as they are. Others
/// move by the same number of columns, all of them, so they keep their
/// distance to each other. The blanks a line starts with are no part of the
/// value.
///
/// With a `loaded_floor`, the floor the source had where it was loaded, the
/// lines keep their distance to the floor instead, so they move out as well.
/// Not where that puts a `---` or `...` in column 0, which is a document marker
/// there. Further in it is text.
///
/// Blank lines, with or without tabs on them, need no indentation and stay as
/// they are. A line that was at column 0 already is no such marker, as the
/// source could not have held one there.
fn push_continuation_lines_at(
    output: &mut Output,
    raw: &str,
    floor: usize,
    loaded_floor: Option<usize>,
) {
    let is_blank = |line: &str| line.trim_matches([' ', '\t', '\n', '\r']).is_empty();
    let indentation = |line: &str| line.bytes().take_while(|&byte| byte == b' ').count();
    let continuation_lines = || {
        raw.split(['\n', '\r'])
            .skip(1)
            .filter(|line| !is_blank(line))
    };
    let Some(lowest) = continuation_lines().map(indentation).min() else {
        output.push_str(raw);
        return;
    };

    let distance = loaded_floor.and_then(|loaded_floor| lowest.checked_sub(loaded_floor));
    let target = distance.map_or(lowest.max(floor), |distance| floor + distance);
    let opens_marker = |line: &str| {
        let text = line.trim_start_matches(' ');
        text.starts_with("---") || text.starts_with("...")
    };
    let stays = target == 0 && continuation_lines().any(opens_marker);
    if target == lowest || stays {
        output.push_str(raw);
        return;
    }

    let missing = target.saturating_sub(lowest);
    let surplus = lowest.saturating_sub(target);
    for (index, line) in raw.split_inclusive(['\n', '\r']).enumerate() {
        if index == 0 || is_blank(line) {
            output.push_str(line);
        } else {
            output.push_spaces(missing);
            output.push_str(&line[surplus..]);
        }
    }
}

/// The column the text of the block scalar `scalar` stands in, as it was
/// loaded. `None` for a text without a line that holds more than spaces, which
/// says nothing about it.
fn loaded_text_column(scalar: &YamlNode) -> Option<usize> {
    let raw = scalar.comments().raw?;
    if let Some(column) = detected_block_indent(raw) {
        return Some(column);
    }

    // An indentation indicator counts from the node around the text, which the
    // source of the text does not show. Its first line that holds more than
    // spaces does: it stands as far in as that line of the value, and the
    // column of the text on top of that.
    let YamlNodeKind::Scalar(value, _) = &scalar.kind else {
        return None;
    };
    let (_, body) = raw.split_once(['\n', '\r'])?;
    let written = leading_spaces_of_first_text_line(body)?;
    let kept = leading_spaces_of_first_text_line(value)?;

    written.checked_sub(kept)
}

/// The number of spaces that `text` has in front of its first line that holds
/// more than spaces. It reads no further than the start of that line, however
/// long the line is.
fn leading_spaces_of_first_text_line(text: &str) -> Option<usize> {
    let mut spaces = 0;

    for byte in text.bytes() {
        match byte {
            b' ' => spaces += 1,
            b'\n' | b'\r' => spaces = 0,
            _ => return Some(spaces),
        }
    }
    None
}

/// The column a reader detects a block scalar's indentation at, from its
/// source (`raw`, from the `|`/`>` header through its last line): the leading
/// spaces of its first line with content. Every other line then reads the same
/// wherever the scalar sits, as long as that column is still past its parent.
///
/// `None` when the header carries an indentation indicator, which fixes the
/// indentation relative to the parent instead, or when no line has content,
/// where the line that follows the scalar takes part in the detection.
///
/// This runs for every replayed block scalar, so it reads only the header and
/// the leading spaces of the lines up to the first with content.
fn detected_block_indent(raw: &str) -> Option<usize> {
    let bytes = raw.as_bytes();
    let header_end = bytes
        .iter()
        .position(|&byte| matches!(byte, b'\n' | b'\r'))?;

    // The indicators follow the `|`/`>` directly; a space, tab or `#` ends them.
    let has_indentation_indicator = bytes[..header_end]
        .iter()
        .skip(1)
        .take_while(|&&byte| !matches!(byte, b' ' | b'\t' | b'#'))
        .any(u8::is_ascii_digit);
    if has_indentation_indicator {
        return None;
    }

    let mut rest = &bytes[header_end..];
    loop {
        let line_start = rest
            .iter()
            .position(|&byte| !matches!(byte, b'\n' | b'\r'))?;
        rest = &rest[line_start..];

        let spaces = rest.iter().position(|&byte| byte != b' ')?;
        if !matches!(rest[spaces], b'\n' | b'\r') {
            return Some(spaces);
        }
        rest = &rest[spaces..];
    }
}

/// Whether a block scalar's source (`raw`, from its `|`/`>` header on) has a
/// keep chomping indicator (`|+`, `>2+`), so its trailing line breaks are part
/// of its value.
pub(super) fn block_header_keeps(raw: &str) -> bool {
    raw.bytes()
        .skip(1)
        .take_while(|&byte| !matches!(byte, b' ' | b'\t' | b'#' | b'\n' | b'\r'))
        .any(|byte| byte == b'+')
}

fn node_has_comments(node: &YamlNode) -> bool {
    let comments = written_comments(node);
    !comments.head.is_empty() || comments.inline.is_some() || !comments.foot.is_empty()
}

/// Whether the anchor and tag of `node` start behind its `key:` or `-` and go
/// on below that line, as its source has them (see
/// [`YamlNode::properties_text`]). Not with a comment that ends the line: then
/// they are all written in front of that.
fn breaks_introducer_line(node: &YamlNode) -> bool {
    let comments = node.comments();
    let ends_in_comment = node.is_filled_block_collection() && comments.inline.is_some();
    let has_properties = node.anchor().is_some() || node.tag().is_some();

    has_properties
        && node.properties_break_line()
        && !node.properties_below_introducer()
        && !comments.inline_before_value
        && !ends_in_comment
}

/// Whether `comment`, a line above the document root `node`, is written above
/// the `---` of that document. Without a `---` it goes with the others.
fn goes_above_marker(node: &YamlNode, comment: &HeadComment) -> bool {
    node.explicit_start && comment.above_marker
}

/// What the emitter writes behind the `---` of a document, on its line.
struct MarkerLine<'a> {
    /// What the source has there.
    behind: &'a BehindMarker,
    /// Whether the anchor and tag of the root end the line, or stand in front
    /// of the comment that does.
    properties: bool,
    /// The comment that ends the line.
    comment: Option<&'a HeadComment>,
    /// Whether the content of the root follows, behind its anchor and tag, or
    /// those alone for an empty root.
    content: bool,
}

/// What goes behind the `---` of the document root `node`, on its line: what
/// the source has there, as far as an edit left it a place on that line. `None`
/// for a line with only the `---`, which holds for every document.
///
/// A block collection never starts on that line, and content below a comment
/// line cannot either. The anchor and tag of an empty root are its content: a
/// comment line below them would be one below the document.
fn marker_line(node: &YamlNode) -> Option<MarkerLine<'_>> {
    // What is there is around an include directive, not around its value.
    if !node.explicit_start || node.source().is_some() {
        return None;
    }
    let behind = node.document_spacing()?.behind_marker.as_ref()?;

    let first_below = node
        .comments()
        .head
        .iter()
        .find(|comment| !goes_above_marker(node, comment));
    let has_properties = node.anchor().is_some() || node.tag().is_some();
    let properties_alone = has_properties && is_empty_scalar(node);
    let line = MarkerLine {
        behind,
        properties: false,
        comment: first_below.filter(|comment| comment.behind_marker),
        content: false,
    };

    let held_content = match behind.part {
        MarkerLinePart::Content => true,
        // Their lines are kept up to the content, which is written with them.
        MarkerLinePart::Properties => {
            properties_alone || (has_properties && node.value_follows_properties())
        }
        MarkerLinePart::Comment => false,
    };
    if held_content && first_below.is_none() && !node.is_filled_block_collection() {
        return Some(MarkerLine {
            content: true,
            ..line
        });
    }

    let properties = has_properties
        && !properties_alone
        && match behind.part {
            MarkerLinePart::Properties => true,
            // Of content that became a block collection they can stay.
            MarkerLinePart::Content => first_below.is_none(),
            MarkerLinePart::Comment => false,
        };
    (properties || line.comment.is_some()).then_some(MarkerLine { properties, ..line })
}

/// The comments a node carries in the file being written. A node an include
/// directive resolved to holds the comments of the file it was read from:
/// they are written back with that file, so here it has the directive's own,
/// the ones around it in this file.
pub(crate) fn written_comments(node: &YamlNode) -> CommentsView<'_> {
    match node.source() {
        Some(source) => source
            .comments
            .as_deref()
            .map_or(CommentsView::EMPTY, Comments::view),
        None => node.comments(),
    }
}

#[cfg(test)]
mod tests {
    use super::{emit_roundtrip_with, line_break_of, with_line_break, ComposedStream, NullStyle};
    use crate::roundtrip::ast::{BlankRun, NodeStyle, YamlNode, YamlNodeKind};
    use crate::scanner::{ScalarStyle, Span};

    #[test]
    fn line_break_of_finds_the_one_a_text_ends_its_lines_with() {
        assert_eq!(line_break_of("a: 1\nb: 2\n"), Some("\n"));
        assert_eq!(line_break_of("a: 1\r\nb: 2\r\n"), Some("\r\n"));
        assert_eq!(line_break_of("a: 1\rb: 2"), Some("\r"));
        assert_eq!(line_break_of("a: 1"), Some("\n"));
        assert_eq!(line_break_of(""), Some("\n"));
        assert_eq!(line_break_of("a: 1\r\nb: 2\n"), None);
        assert_eq!(line_break_of("a: 1\rb: 2\r\n"), None);
        assert_eq!(line_break_of("a: 1\n\r"), None);
    }

    #[test]
    fn with_line_break_writes_every_line_break_in_it() {
        assert_eq!(
            with_line_break(b"a\nb\r\nc\n".to_vec(), "\r\n").unwrap(),
            b"a\r\nb\r\nc\r\n"
        );
        assert_eq!(
            with_line_break(b"a\nb\rc\n".to_vec(), "\r").unwrap(),
            b"a\rb\rc\r"
        );
        assert_eq!(
            with_line_break(b"a\nb\n".to_vec(), "\n").unwrap(),
            b"a\nb\n"
        );
        // Text copied from another source is written in it too, one line
        // break for each of its own.
        assert_eq!(
            with_line_break(b"|+\r\n x\r\n\n".to_vec(), "\r").unwrap(),
            b"|+\r x\r\r"
        );
        assert_eq!(
            with_line_break(b"|+\r x\r\r\n".to_vec(), "\r\n").unwrap(),
            b"|+\r\n x\r\n\r\n"
        );
        assert_eq!(
            with_line_break(b"|+\r\n x\r\r".to_vec(), "\n").unwrap(),
            b"|+\n x\n\n"
        );
        assert_eq!(
            with_line_break(b"\n\n".to_vec(), "\r\n").unwrap(),
            b"\r\n\r\n"
        );
    }

    fn scalar(text: &str) -> YamlNode {
        YamlNode::new(
            YamlNodeKind::Scalar(text.to_owned(), ScalarStyle::Plain),
            Span::default(),
        )
    }

    fn synthetic_null() -> YamlNode {
        let mut n = YamlNode::new(YamlNodeKind::Null, Span::default());
        n.synthetic = true;
        n
    }

    /// Re-emit the round-trip AST of `input` and return the re-emitted bytes as
    /// text, asserting the result re-composes (is valid YAML).
    fn reemit(input: &str) -> String {
        reemit_stream(input, &compose_stream(input))
    }

    /// Like [`reemit`], with everything moved to where the emitter puts what has
    /// no column of its own: a block collection a step in, and the root in
    /// column 0.
    fn reemit_moved(input: &str) -> String {
        fn forget_indentation(node: &mut YamlNode) {
            // Too far to be recorded.
            node.set_indentation(u32::MAX);
            node.set_blanks_at_line_start("".into());
            match &mut node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    for (key, value) in pairs {
                        forget_indentation(key);
                        forget_indentation(value);
                    }
                }
                YamlNodeKind::Sequence(items) => items.iter_mut().for_each(forget_indentation),
                _ => {}
            }
        }

        let mut stream = compose_stream(input);
        stream.roots.iter_mut().for_each(forget_indentation);
        reemit_stream(input, &stream)
    }

    fn compose_stream(input: &str) -> ComposedStream {
        crate::roundtrip::composer::compose_stream_with(input, Default::default()).unwrap()
    }

    fn reemit_stream(input: &str, stream: &ComposedStream) -> String {
        let out = super::emit_stream_with(stream, NullStyle::Null).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            crate::roundtrip::composer::compose(&text).is_ok(),
            "re-emit of {input:?} does not re-parse:\n{text}"
        );
        text
    }

    /// Whether two YAML strings decode (fast path) to the same value tree, so a
    /// re-emit that changed only layout still preserves the data.
    fn same_value(a: &str, b: &str) -> bool {
        use crate::resolver::Schema;
        let da = crate::decode::decode_with(a, Schema::Yaml12, false, false);
        let db = crate::decode::decode_with(b, Schema::Yaml12, false, false);
        match (da, db) {
            (Ok(va), Ok(vb)) => va == vb,
            _ => false,
        }
    }

    /// The blanks in a flow collection are written as recorded, but not where a
    /// line is broken behind a comma.
    #[test]
    fn a_line_broken_at_its_width_goes_without_the_blanks_behind_the_comma() {
        let input = "[ 1 ,  2 ,  3 ]\n";
        let roots = crate::roundtrip::composer::compose(input).unwrap();
        let with_width = |width| {
            let dump = super::DumpConfig {
                width,
                ..Default::default()
            };
            let out = super::emit_roundtrip_dump(&roots[0], NullStyle::Null, dump).unwrap();
            String::from_utf8(out).unwrap()
        };

        assert_eq!(with_width(0), input);
        assert_eq!(with_width(8), "[ 1 ,  2 ,\n  3 ]\n");
    }

    /// Only a key that ends by itself, or a value that opens with a bracket or
    /// is left out, goes without a blank behind the `:`.
    #[test]
    fn a_value_that_would_run_on_into_its_key_gets_a_blank() {
        for (input, expected) in [
            ("{\"a\":1}", "{\"a\":new}\n"),
            ("{[a]:1}", "{[a]:new}\n"),
            ("{a:[1]}", "{a: new}\n"),
            ("{a:}", "{a: new}\n"),
        ] {
            let mut roots = crate::roundtrip::composer::compose(input).unwrap();
            let YamlNodeKind::Mapping(pairs) = &mut roots[0].kind else {
                panic!("a mapping: {input}");
            };
            pairs[0].1.kind = YamlNodeKind::Scalar("new".to_owned(), ScalarStyle::Plain);
            let out = super::emit_roundtrip_with(&roots[0], NullStyle::Null).unwrap();
            assert_eq!(String::from_utf8(out).unwrap(), expected, "{input}");
        }
    }

    /// Every empty document survives a re-emit from the tree, byte for byte,
    /// wherever it sits in the stream.
    #[test]
    fn empty_documents_survive_a_reemit() {
        for input in [
            "---\n---\na: 1\n",
            "a: 1\n---\n---\nb: 2\n",
            "a: 1\n---\n",
            "a: 1\n--- # note\n",
            "---\n# only a comment\n---\na: 1\n",
            "a: 1\n---\n# one\n---\n# two\n---\nb: 2\n",
            "a: 1\n---\n# trailing document\n",
            "---\n...\na: 1\n",
            "---\n...\n---\na: 1\n",
            "%YAML 1.2\n---\n---\na: 1\n",
            "a: 1\n...\n%YAML 1.2\n---\n# Empty\n...\n",
            "\u{FEFF}# head\n---\n---\na: 1\n",
        ] {
            assert_eq!(reemit(input), input);
        }
    }

    /// A stream of nothing but empty documents has no root to carry them; the
    /// composed stream keeps them, so its re-emit holds every one.
    #[test]
    fn a_stream_without_a_root_keeps_its_empty_documents() {
        for input in [
            "---",
            "---\n",
            "---\n---\n",
            "--- # note\n",
            "---\n# only a comment\n",
            "%YAML 1.2\n---\n",
            "%YAML 1.2\n\t\n---\n",
            "---\n...\n%YAML 1.2\n---\n...\n",
            "# head\n---\n",
            "\u{FEFF}---\n",
            "\u{FEFF}# head\n---\n---\n",
        ] {
            assert_eq!(reemit(input), input);
            assert!(same_value(input, &reemit(input)), "{input:?}");
        }
    }

    /// A stream without any document is only comment lines and blank lines,
    /// which no node carries; the composed stream keeps its text.
    #[test]
    fn a_stream_without_a_document_keeps_its_text() {
        for input in [
            "",
            "# c\n",
            "# c",
            "\n# c\n\n  # d\n \t\n",
            "#\n#c\n",
            "# c\r\n# d\r\n",
            "# c\r# d\r",
            "\n\n",
            "# c\n...\n",
            "\u{FEFF}",
            "\u{FEFF}# c\n",
        ] {
            let stream = compose_stream(input);

            assert!(stream.roots.is_empty() && stream.empty_documents.is_empty());
            assert_eq!(reemit_stream(input, &stream), input);
        }
    }

    #[test]
    fn a_stream_with_a_document_keeps_no_text_of_its_own() {
        for input in ["a: 1\n", "# c\na: 1\n", "---\n", "# c\n---\n# d\n"] {
            let stream = compose_stream(input);

            assert!(stream.text_without_documents.is_empty(), "{input:?}");
        }
    }

    /// The comment of an empty document after a block scalar stays in its own
    /// document. Folded into the preceding root, it would replay as a line of
    /// the scalar's content.
    #[test]
    fn empty_document_comment_does_not_join_a_block_scalar() {
        let input = "%YAML 1.2\n--- |\n%!PS-Adobe-2.0\n...\n%YAML 1.2\n---\n# Empty\n...\n";
        let out = reemit(input);
        assert!(same_value(&out, input), "data changed: {out:?}");
        assert!(
            out.ends_with("...\n%YAML 1.2\n---\n# Empty\n...\n"),
            "{out:?}"
        );
    }

    /// A document with directives after an empty one that is still open gets
    /// the `...` it needs; one after a closed empty document does not get a
    /// second.
    #[test]
    fn directives_after_an_empty_document_close_it_once() {
        let mut nodes =
            crate::roundtrip::composer::compose("---\n...\n%TAG !e! tag:x:\n---\n!e!t a\n")
                .unwrap();
        assert_eq!(
            super::emit_roundtrip_all_with(&nodes, NullStyle::Null).unwrap(),
            b"---\n...\n%TAG !e! tag:x:\n---\n!e!t a\n"
        );

        let empty = nodes[0].empty_documents_mut().unwrap();
        empty.before[0].text = "---\n".to_owned();
        empty.before[0].explicit_end = false;
        assert_eq!(
            super::emit_roundtrip_all_with(&nodes, NullStyle::Null).unwrap(),
            b"---\n...\n%TAG !e! tag:x:\n---\n!e!t a\n"
        );
    }

    /// A complex mapping key (a key that is itself a collection or a block
    /// scalar) must re-emit in the explicit `?`/`:` block form, not be flattened
    /// into an inline flow collection that is invalid YAML. Regression for a
    /// `roundtrip`-fuzz find (`?\r-\r>`, an explicit sequence-of-folded-scalar
    /// key) plus the data-preserving cases around it.
    #[test]
    fn complex_keys_use_explicit_form() {
        // The exact fuzz finding. A block scalar cannot stand inside a flow
        // collection, so `[>-\n\n]:` is output the composer rejects. The key
        // takes the explicit form instead, and must re-parse.
        reemit("?\r-\r>");

        // A block-sequence key and a literal-block-scalar key both have real
        // value-tree meaning; re-emit must preserve it, not just stay valid.
        let seq_key = "? - a\n  - b\n: v\n";
        assert!(same_value(seq_key, &reemit(seq_key)));
        let scalar_key = "? |\n  hi\n: v\n";
        assert!(same_value(scalar_key, &reemit(scalar_key)));

        // Keys that already have a valid inline form are left untouched: a plain
        // scalar key, and single-line flow collections.
        for unchanged in ["k: v\n", "[a, b]: v\n", "{a: 1}: v\n"] {
            assert!(same_value(unchanged, &reemit(unchanged)));
        }
    }

    /// A plain scalar whose content begins with U+FEFF must re-emit as a quoted
    /// scalar, not verbatim: emitted plain at the stream start, its leading byte
    /// order mark would be stripped on re-parse and the remainder (`*`) would
    /// reparse as a bare alias and fail. Regression for a `roundtrip`-fuzz find.
    #[test]
    fn leading_bom_plain_scalar_is_quoted_on_reemit() {
        let nodes = crate::roundtrip::composer::compose("\n\u{FEFF}*").unwrap();
        let out = super::emit_roundtrip_all_with(&nodes, NullStyle::Null).unwrap();
        let text = std::str::from_utf8(&out).unwrap();
        // The re-emitted document must parse again (the whole point of the fix).
        let reparsed = crate::roundtrip::composer::compose(text).unwrap();
        // ...and still mean the same scalar, `\u{feff}*`.
        assert!(matches!(
            &reparsed[0].kind,
            YamlNodeKind::Scalar(s, _) if s == "\u{feff}*"
        ));
    }

    /// An author-written explicit `?` key survives a re-emit (after an edit),
    /// while an implicit key never sprouts one. Regression for the explicit-key
    /// fidelity fix.
    #[test]
    fn explicit_scalar_key_is_preserved_on_reemit() {
        for src in [
            "? explicit\n: value\n",
            "? a\n: 1\n? b\n: 2\n",
            "map:\n  ? k\n  : v\n",
        ] {
            let out = reemit(src);
            assert!(
                out.contains("? "),
                "explicit `?` dropped for {src:?}:\n{out}"
            );
            assert!(same_value(src, &out));
        }
        let implicit = reemit("a: 1\nb: 2\n");
        assert!(
            !implicit.contains('?'),
            "implicit key gained a `?`:\n{implicit}"
        );
    }

    /// A loaded (non-synthetic) null re-emits empty regardless of the style, while
    /// a synthetic null follows it: the guarantee that an untouched value is never
    /// restyled.
    #[test]
    fn loaded_null_ignores_style_synthetic_follows_it() {
        let doc = |val: YamlNode, style| {
            let root = YamlNode::new(
                YamlNodeKind::Mapping(vec![(scalar("k"), val)]),
                Span::default(),
            );
            String::from_utf8(emit_roundtrip_with(&root, style).unwrap()).unwrap()
        };
        // Loaded empty null: always `k:` (preserved), even under the tilde style.
        let loaded = || YamlNode::new(YamlNodeKind::Null, Span::default());
        assert_eq!(doc(loaded(), NullStyle::Empty), "k:\n");
        assert_eq!(doc(loaded(), NullStyle::Tilde), "k:\n");
        assert_eq!(doc(loaded(), NullStyle::Null), "k:\n");
        // Synthetic null: follows the document style.
        assert_eq!(doc(synthetic_null(), NullStyle::Empty), "k:\n");
        assert_eq!(doc(synthetic_null(), NullStyle::Tilde), "k: ~\n");
        assert_eq!(doc(synthetic_null(), NullStyle::Null), "k: null\n");
    }

    /// An unmodified plain or quoted scalar spread over several lines replays
    /// its source lines, in every block and flow position it can take, and the
    /// line break after it (it never ends in one itself) is still written.
    #[test]
    fn multiline_flow_scalars_replay_their_source() {
        for src in [
            "b: text\n\n  ...\nc: 3\n",
            "b: text\n\n  more\n",
            "b: x\n  y\n",
            "r:\n  - x\n\n    y\n  - z\n",
            "- 'a\n\n  b'\n",
            "f: [x\n\n  y, z]\n",
            "f: {k: x\n\n  y}\n",
            "b: 'x\n\n  y'\n",
            "b: \"x\n\n  y\"\n",
            "b: \"x\\\n  y\"\n",
            "b: # note\n  x\n\n  y\n",
            "text\n\nmore\n",
            // A key behind a `?`, and one of a flow mapping.
            "? x\n\n  y\n: v\n",
            "{x\n\n  y: v}\n",
        ] {
            assert_eq!(reemit(src), src);
        }
    }

    /// Where a scalar's source lines would no longer sit past its key, they
    /// move in with it.
    #[test]
    fn multiline_flow_scalars_move_in_with_their_key() {
        // The emitter moves the nested mapping two columns in, past the source's
        // continuation lines at column 2.
        assert_eq!(reemit_moved("a:\n b: x\n\n  y\n"), "a:\n  b: x\n\n   y\n");
        assert_eq!(
            reemit_moved("a:\n b: 'x\n\n  y'\n"),
            "a:\n  b: 'x\n\n   y'\n"
        );
        assert_eq!(
            reemit_moved("a:\n b: \"x\\\n  y\"\n"),
            "a:\n  b: \"x\\\n   y\"\n"
        );
    }

    /// Where the scalar is a key that has to stay on one line, or its lines
    /// would read otherwise, the source is not replayed. A value holding a line break is then
    /// double-quoted, which keeps it on one line.
    #[test]
    fn multiline_flow_scalars_rebuild_where_their_source_does_not_fit() {
        // A pair without braces starts with its key on one line.
        assert_eq!(reemit("['x\n\n  y': v]\n"), "[\"x\\ny\": v]\n");

        // A last line holding a lone `?` was closed by a `,` in the source; the
        // commented layout below puts a line break after it instead, which
        // would turn it into an explicit key.
        let lone_indicator = "{a: x\n  ?, # c\n b: 1}\n";
        let out = reemit(lone_indicator);
        assert!(!out.contains("\n  ?\n"), "lone `?` replayed:\n{out}");
        assert!(same_value(lone_indicator, &out));

        // The same with a tab in front of the indicator, which is white space
        // before it just as a space is.
        let after_a_tab = "{k: 1, # c\n b: x\n \t?}\n";
        assert!(same_value(after_a_tab, &reemit(after_a_tab)));
    }

    /// An edited plain or single-quoted value holding a line break is never
    /// written with that break raw (which would land the rest of the value at
    /// column 0); it takes double quotes. Without a break the style is kept.
    #[test]
    fn edited_scalar_with_a_line_break_is_double_quoted() {
        use crate::scanner::ScalarStyle;

        let doc = |text: &str, style| {
            let mut value = YamlNode::new(
                YamlNodeKind::Scalar(text.to_owned(), style),
                Span::default(),
            );
            value.mark_modified();
            let root = YamlNode::new(
                YamlNodeKind::Mapping(vec![(scalar("k"), value)]),
                Span::default(),
            );
            String::from_utf8(emit_roundtrip_with(&root, NullStyle::Null).unwrap()).unwrap()
        };

        assert_eq!(doc("a\n...", ScalarStyle::Plain), "k: \"a\\n...\"\n");
        assert_eq!(doc("a\nb", ScalarStyle::SingleQuoted), "k: \"a\\nb\"\n");
        assert_eq!(doc("a\tb", ScalarStyle::SingleQuoted), "k: 'a\tb'\n");
        assert_eq!(doc("a b", ScalarStyle::Plain), "k: a b\n");
    }

    /// An unmodified block scalar replays its source wherever that source still
    /// reads back as its value: in every block position, with an indentation
    /// indicator whose parent did not move, and with a header comment.
    #[test]
    fn block_scalars_replay_their_source() {
        for src in [
            "a: |\n  x\n",
            "a: >\n  folded\n  text\n\n  more\n",
            "a:\n  b: |2\n     x\n    y\n",
            "- |1\n  x\n- >-\n  y\n",
            "- - |\n    x\n",
            "- k: |2\n     x\n",
            "? |\n  key\n: v\n",
            "a: | # note\n  x\n",
            "a: # note\n  |\n  x\n",
            "|\n  root\n",
            ">2\n   root\n",
            "a: |+\n  x\n\n",
        ] {
            assert_eq!(reemit(src), src);
        }

        // A key the emitter moves keeps its scalar's source as long as that
        // still reads back the same there.
        assert_eq!(reemit_moved("a:\n b: |\n   x\n"), "a:\n  b: |\n   x\n");
    }

    /// Where a block scalar's source would read back as something else, it is
    /// rewritten from its value instead: its body would no longer sit past its
    /// key, or its indentation indicator would count from a parent that moved.
    #[test]
    fn block_scalars_rebuild_where_their_source_does_not_fit() {
        // The emitter moves the nested mapping two columns in, onto the source's
        // body lines at column 2.
        assert_eq!(reemit_moved("a:\n b: |\n  x\n"), "a:\n  b: |\n    x\n");
        assert_eq!(
            reemit_moved("a:\n b: >\n  x\n  y\n"),
            "a:\n  b: >\n    x y\n"
        );

        // `|1` under a key at column 1 means column 2; under the key moved to
        // column 2 it would mean column 3.
        assert_eq!(reemit_moved("a:\n b: |1\n   x\n"), "a:\n  b: |2\n     x\n");
    }

    /// A modified block scalar is rewritten in its own style with a header and
    /// body that read back as its value: a folded one keeps its line breaks, a
    /// leading space keeps its indentation indicator, and a comment goes on the
    /// header line.
    #[test]
    fn modified_block_scalars_keep_their_value() {
        let modified = |src: &str, comment: Option<&str>| {
            let mut nodes = crate::roundtrip::composer::compose(src).unwrap();
            let YamlNodeKind::Mapping(pairs) = &mut nodes[0].kind else {
                panic!("not a mapping: {src:?}");
            };
            let value = &mut pairs.last_mut().unwrap().1;
            value.set_inline_comment(comment.map(str::to_owned));
            value.mark_modified();
            let text =
                String::from_utf8(super::emit_roundtrip_all_with(&nodes, NullStyle::Null).unwrap())
                    .unwrap();
            assert!(same_value(src, &text), "data changed: {src:?} -> {text:?}");
            text
        };

        assert_eq!(
            modified("a: 1\nb: >\n  ab\n\n  cd\n", Some("t")),
            "a: 1\nb: > # t\n  ab\n\n  cd\n"
        );
        assert_eq!(
            modified("a: 1\nb: |2\n   x\n  y\n", Some("t")),
            "a: 1\nb: |2 # t\n   x\n  y\n"
        );
        assert_eq!(
            modified("b: >\n  a\n    more\n  b\n\n\n  c\n", None),
            "b: >\n  a\n    more\n  b\n\n\n  c\n"
        );
        assert_eq!(modified("b: |+\n\n", None), "b: |+\n\n");
        assert_eq!(modified("b: >-\n\n  \n", None), "b: >-\n\n");
    }

    /// A block-styled value no block scalar can hold (a carriage return)
    /// falls back to double quotes, with its comment after it.
    #[test]
    fn block_scalar_with_a_carriage_return_is_double_quoted() {
        use crate::scanner::ScalarStyle;

        for style in [ScalarStyle::Literal, ScalarStyle::Folded] {
            let mut value = YamlNode::new(
                YamlNodeKind::Scalar("a\rb\n".to_owned(), style),
                Span::default(),
            );
            value.set_inline_comment(Some("note".to_owned()));
            value.mark_modified();
            let root = YamlNode::new(
                YamlNodeKind::Mapping(vec![(scalar("k"), value)]),
                Span::default(),
            );
            assert_eq!(
                String::from_utf8(emit_roundtrip_with(&root, NullStyle::Null).unwrap()).unwrap(),
                "k: \"a\\rb\\n\" # note\n"
            );
        }
    }

    /// A lone `\r` breaks a line. The empty lines a keep-chomped block scalar
    /// ends with are its own, so the key after it gets no blank line before
    /// it, which `|+` would add to the value.
    #[test]
    fn lone_carriage_return_lines_stay_with_their_block_scalar() {
        for input in [
            "a: |+\r\r\rb: 1\n",
            ": |+\r\r:",
            "a: |+\r\r\r\nb: 1\r\r\rc: 2\n",
        ] {
            let out = reemit(input);
            assert!(same_value(input, &out), "{input:?} -> {out:?}");
        }
    }

    /// An entry whose content starts below its `-` records the blank lines in
    /// between as its own. Right after a keep-chomped block scalar, writing
    /// them above the `-` would add them to that scalar's value.
    #[test]
    fn no_blank_line_is_written_after_a_keep_chomped_block_scalar() {
        for input in [
            "- |+\n x\n- !t\n\n  y\n",
            "- >+\n x\n- &a\n\n  y\n",
            "- |+\n x\n-\n\n  y\n",
            "- |+\n x\r- !t\r\r  y\r",
        ] {
            let out = reemit(input);
            assert!(same_value(input, &out), "{input:?} -> {out:?}");
        }

        // The same holds for one rebuilt from its value.
        let mut nodes = crate::roundtrip::composer::compose("- |+\n x\n\n- !t\n\n  y\n").unwrap();
        let YamlNodeKind::Sequence(items) = &mut nodes[0].kind else {
            panic!("expected a sequence");
        };
        items[0].mark_modified();
        let out =
            String::from_utf8(super::emit_roundtrip_all_with(&nodes, NullStyle::Null).unwrap());
        assert_eq!(out.unwrap(), "- |+\n  x\n\n- !t\n\n  y\n");
    }

    /// Set the blank lines above the second key of `input`, and write it from
    /// its tree.
    fn with_blank_lines_above_second_key(input: &str, count: u32, whitespace: &str) -> String {
        let mut nodes = crate::roundtrip::composer::compose(input).unwrap();
        let YamlNodeKind::Mapping(pairs) = &mut nodes[0].kind else {
            panic!("expected a mapping");
        };
        pairs[1].0.set_blank_before(BlankRun {
            count,
            whitespace: whitespace.into(),
        });

        let written = super::emit_roundtrip_all_with(&nodes, NullStyle::Null).unwrap();
        String::from_utf8(written).unwrap()
    }

    /// The number of blank lines decides: a text with fewer lines leaves the
    /// others empty, and one with more does not add any.
    #[test]
    fn blank_lines_are_written_with_the_blanks_there_are_for_them() {
        for (count, whitespace, expected) in [
            (0, "  ", "a: 1\nb: 2\n"),
            (1, "  \n ", "a: 1\n  \nb: 2\n"),
            (2, "\n\t", "a: 1\n\n\t\nb: 2\n"),
            (3, " ", "a: 1\n \n\n\nb: 2\n"),
        ] {
            let written = with_blank_lines_above_second_key("a: 1\nb: 2\n", count, whitespace);
            assert_eq!(written, expected);
        }
    }

    /// A line of only blanks right below a block scalar can be read as a line
    /// of its text, so it is written empty there.
    #[test]
    fn blank_lines_right_below_a_block_scalar_are_written_empty() {
        for input in [
            "a: |\n  x\nb: 2\n",
            "a: >-\n  x\nb: 2\n",
            "a: |\nb: 2\n",
            "a:\n  - |\n    x\nb: 2\n",
        ] {
            let written = with_blank_lines_above_second_key(input, 2, "      \n\t");
            assert_eq!(written, input.replace("b: 2", "\n\nb: 2"));
            assert!(same_value(input, &written), "{input:?} -> {written:?}");
        }
    }

    /// Write `input` with every comment line above or below an entry of its
    /// root mapping `offset` columns right of where it belongs.
    fn with_comments_shifted_by(input: &str, offset: i16) -> String {
        let mut roots = crate::roundtrip::composer::compose(input).unwrap();
        let root = &mut roots[0];
        for comment in root.foot_comments_mut() {
            comment.column_offset = offset;
        }
        let YamlNodeKind::Mapping(pairs) = &mut root.kind else {
            panic!("expected a mapping");
        };
        for (key, _) in pairs {
            for comment in key.head_comments_mut() {
                comment.column_offset = offset;
            }
        }

        let out = emit_roundtrip_with(&roots[0], NullStyle::Null).unwrap();
        String::from_utf8(out).unwrap()
    }

    /// A line right below a block scalar, or below a collection it is indented
    /// into, is read as part of that. A comment that would be stays in line
    /// with its entry, and so do the ones right below it.
    #[test]
    fn a_comment_never_moves_into_what_is_above_it() {
        for (input, expected) in [
            ("a: |\n  x\n# c\n# d\nb: 2\n", None),
            ("a: |+\n  x\n\n# c\nb: 2\n", None),
            ("a: >-\n# c\nb: 2\n", None),
            ("a:\n  - |\n    x\n# c\nb: 2\n", None),
            ("a:\n  k: 1\n\n# c\nb: 2\n", None),
            ("b: 2\na: |\n  x\n# c\n", None),
            // Below a blank line the comment above has ended the text.
            (
                "a: |\n  x\n# c\n\n# d\nb: 2\n",
                Some("a: |\n  x\n# c\n\n   # d\nb: 2\n"),
            ),
            // These end by themselves.
            ("a: 1\n# c\nb: 2\n", Some("a: 1\n   # c\nb: 2\n")),
            ("a:\n- 1\n# c\nb: 2\n", Some("a:\n- 1\n   # c\nb: 2\n")),
            ("a: {}\n# c\nb: 2\n", Some("a: {}\n   # c\nb: 2\n")),
        ] {
            let written = with_comments_shifted_by(input, 3);
            assert_eq!(written, expected.unwrap_or(input), "{input:?}");
            assert!(same_value(input, &written), "{input:?} -> {written:?}");
        }
    }

    /// Nothing reads a comment line left of its entry as its own, and no line
    /// starts left of column 0.
    #[test]
    fn a_comment_moves_left_up_to_the_first_column() {
        for input in [
            "a: 1\n# c\nb: 2\n",
            "a: |\n  x\n# c\nb: 2\n",
            "a: |\n  x\n# c\n",
        ] {
            assert_eq!(with_comments_shifted_by(input, -3), input);
        }
    }

    /// Write the documents of `input` with one blank line of a few spaces at
    /// the end of each: all of them from the tree, or all but the first as
    /// their source text.
    fn with_closing_blank_lines(input: &str) -> String {
        let mut nodes = crate::roundtrip::composer::compose(input).unwrap();
        for node in &mut nodes {
            node.document_spacing_or_default().closing = BlankRun {
                count: 1,
                whitespace: "    ".into(),
            };
        }

        let from_tree = super::emit_roundtrip_all_with(&nodes, NullStyle::Null).unwrap();

        // The first document stays its source text, and the second is rebuilt.
        nodes[1].set_document_text(None);
        let from_text = super::emit_changed_documents_with(&nodes, NullStyle::Null).unwrap();
        assert_eq!(from_tree, from_text);
        String::from_utf8(from_tree).unwrap()
    }

    /// The blank lines a document ends with go above the next one. The last
    /// document has none written.
    #[test]
    fn closing_blank_lines_are_written_between_two_documents() {
        assert_eq!(
            with_closing_blank_lines("a: 1\n---\nb: 2\n"),
            "a: 1\n    \n---\nb: 2\n"
        );
    }

    /// Below a block scalar they never become part of its value, also where
    /// the scalar was written as part of the document's source text.
    #[test]
    fn closing_blank_lines_never_join_a_block_scalar() {
        for (input, expected) in [
            ("a: |\n  x\n---\nb: 2\n", "a: |\n  x\n\n---\nb: 2\n"),
            ("a: >-\n  x\n---\nb: 2\n", "a: >-\n  x\n\n---\nb: 2\n"),
            ("- |+\n  x\n---\nb: 2\n", "- |+\n  x\n---\nb: 2\n"),
            ("|+\n  x\n---\nb: 2\n", "|+\n  x\n---\nb: 2\n"),
            // The source holds one blank line, and one is asked for.
            ("a: |\n  x\n\n---\nb: 2\n", "a: |\n  x\n\n---\nb: 2\n"),
        ] {
            assert_eq!(with_closing_blank_lines(input), expected);
        }
    }

    /// A root block scalar whose lines start at column 0 was ended by a `...`
    /// in its source. A comment after it keeps that marker, or it would be
    /// read as one more line of the scalar. An indented one needs none.
    #[test]
    fn comment_after_an_unindented_root_block_scalar_keeps_the_end_marker() {
        for input in [
            "--- >\nx\n...\n# c\n",
            "--- |\n...\n# c\n",
            "---\n>\nx\n...\n# c\n",
            // Between documents too, where it stands above the next `---`.
            "--- >\nx\n...\n# c\n--- y\n",
            "--- >\n  x\n# c\n--- y\n",
            "|\n  x\n# c\n",
        ] {
            assert_eq!(reemit(input), input);
        }
    }

    /// A blank line written with a lone `\r` is kept before the next key like
    /// one written with `\n`.
    #[test]
    fn blank_lines_with_lone_carriage_returns_are_counted_once() {
        let nodes = crate::roundtrip::composer::compose("a: 1\r\rb: 2\r").unwrap();
        let YamlNodeKind::Mapping(pairs) = &nodes[0].kind else {
            panic!("expected a mapping");
        };
        assert_eq!(pairs[1].0.blank_before, 1);
    }

    /// The detected indentation is the leading spaces of the first line with
    /// content; an indentation indicator or a scalar without content leaves it
    /// to a full read.
    #[test]
    fn detected_block_indent_reads_the_first_content_line() {
        use super::detected_block_indent;

        assert_eq!(detected_block_indent("|\n  x\n"), Some(2));
        assert_eq!(
            detected_block_indent(">- # note\n\n   \n    x\n  y\n"),
            Some(4)
        );
        assert_eq!(detected_block_indent("|+\r\n\r\n  \tx\r\n"), Some(2));
        assert_eq!(detected_block_indent("|\nx\n"), Some(0));
        assert_eq!(detected_block_indent("|2\n   x\n"), None);
        assert_eq!(detected_block_indent("|-1 # c\n  x\n"), None);
        assert_eq!(detected_block_indent("|+\n\n  \n"), None);
    }

    /// Every continuation line that holds content starts at or past the
    /// floor. When one does not, they all move in by what that one misses.
    /// Blank lines need no indentation.
    #[test]
    fn continuation_lines_move_in_to_the_floor() {
        use super::{push_continuation_lines_at, Output};

        let at = |raw, floor| {
            let mut output = Output::default();
            push_continuation_lines_at(&mut output, raw, floor, None);
            String::from_utf8(output.into_bytes().unwrap()).unwrap()
        };
        assert_eq!(at("x\n\n  y", 1), "x\n\n  y");
        assert_eq!(at("x\n\n  y", 2), "x\n\n  y");
        assert_eq!(at("x\n\n  y", 3), "x\n\n   y");
        assert_eq!(at("'x\n   \n y\n   z'", 3), "'x\n   \n   y\n     z'");
        assert_eq!(at("x\r\n\r\n  y", 4), "x\r\n\r\n    y");
        assert_eq!(at("x\n\ty", 2), "x\n  \ty");
        assert_eq!(at("x\n\t\n  y", 2), "x\n\t\n  y");
        assert_eq!(at("x\n \t\n y", 2), "x\n \t\n  y");
        assert_eq!(at("x\ny", 0), "x\ny");
        assert_eq!(at("x", 4), "x");
    }

    /// With the floor they were loaded at, continuation lines keep their
    /// distance to it both ways, other than onto a document marker.
    #[test]
    fn continuation_lines_keep_their_distance_to_the_floor() {
        use super::{push_continuation_lines_at, Output};

        let moved = |raw, floor, loaded_floor| {
            let mut output = Output::default();
            push_continuation_lines_at(&mut output, raw, floor, Some(loaded_floor));
            String::from_utf8(output.into_bytes().unwrap()).unwrap()
        };
        assert_eq!(moved("x\n\n  y", 3, 1), "x\n\n    y");
        assert_eq!(moved("x\n \n    y\n   z", 1, 3), "x\n \n  y\n z");
        assert_eq!(moved("x\r\n   y", 0, 2), "x\r\n y");
        assert_eq!(moved("x\n  y", 2, 2), "x\n  y");
        assert_eq!(moved("'x\n  ---'", 0, 2), "'x\n  ---'");
        assert_eq!(moved("'x\n   ---'", 0, 2), "'x\n ---'");
        // Loaded left of the floor, which only a lenient load takes.
        assert_eq!(moved("x\ny", 3, 2), "x\n   y");
    }

    /// A node written as its tag or anchor alone, with no content, re-emits
    /// exactly as written in every position and under every null style. A
    /// `null` token after the tag would read back as the string "null".
    #[test]
    fn tagged_empty_nodes_reemit_without_a_null_token() {
        for input in [
            // Mapping values, with and without an anchor or a comment.
            "k: !t\n",
            "k: !t # note\n",
            "k: !t &a # note\n",
            "k: &a # note\n",
            "k: !t\n# about z\nz: 1\n",
            "k: &a\n\n# about z\nz: 1\n",
            "k: !t   # padded\nz: 1\n",
            "k: !!str # note\n",
            "k: !t # note\n# below\nz: 1\n",
            // Sequence items.
            "- !t\n- 2\n",
            "- !t # note\n- 2\n",
            "- !t &a # note\n- 2\n",
            "- !t # note\n# below\n- 2\n",
            "- !t\n# about 2\n- 2\n",
            // Mapping keys.
            "!t : a\n",
            "!!null : a\n",
            "!t &a : a\n",
            // Flow collection entries.
            "f: [!t , a]\n",
            "f: [a, !!str ]\n",
            "f: {b: !t , !!str : c}\n",
            // The document root.
            "!t\n",
            "!t &a\n",
            "!\n",
            // The YAML test suite's FH7J, with its second mapping moved up onto
            // the dash line as the emitter writes it.
            "- !!str\n- !!null : a\n  b: !!str\n- !!str : !!null\n",
        ] {
            for style in [NullStyle::Empty, NullStyle::Tilde, NullStyle::Null] {
                let nodes = crate::roundtrip::composer::compose(input).unwrap();
                let out = super::emit_roundtrip_all_with(&nodes, style).unwrap();
                assert_eq!(std::str::from_utf8(&out).unwrap(), input, "{style:?}");
            }
        }
    }

    /// A tagged empty root keeps its comment on the same line as the tag.
    #[test]
    fn tagged_empty_root_keeps_its_comment() {
        let mut root = crate::roundtrip::composer::compose("!t\n")
            .unwrap()
            .remove(0);
        root.set_inline_comment(Some("note".to_owned()));
        let out = String::from_utf8(emit_roundtrip_with(&root, NullStyle::Null).unwrap()).unwrap();
        assert_eq!(out, "!t # note\n");
    }

    /// A synthetic tagged null (the `represent` path) is its tag alone in
    /// every null style, as the fast encoder writes it: under a tag, `~` and
    /// `null` would read back as strings.
    #[test]
    fn synthetic_tagged_null_is_the_tag_alone() {
        let doc = |style| {
            let mut value = synthetic_null();
            value.set_tag(Some("!t".into()));
            let root = YamlNode::new(
                YamlNodeKind::Mapping(vec![(scalar("k"), value)]),
                Span::default(),
            );
            String::from_utf8(emit_roundtrip_with(&root, style).unwrap()).unwrap()
        };

        assert_eq!(doc(NullStyle::Empty), "k: !t\n");
        assert_eq!(doc(NullStyle::Tilde), "k: !t\n");
        assert_eq!(doc(NullStyle::Null), "k: !t\n");
    }

    /// A key empty in its source comes back empty, in its own form, in every
    /// position and under every null style.
    #[test]
    fn empty_keys_reemit_as_written() {
        for input in [
            ": v\n",
            ":\n",
            "a: 1\n: v\n",
            "a:\n: v\n",
            "- : v\n",
            "?\n: v\n",
            "? !t\n: v\n",
            "? &a\n: v\n",
            "f: {: v}\n",
            "f: {a: 1, : v}\n",
            "f: {? : v}\n",
            "f: [{: v}]\n",
        ] {
            for style in [NullStyle::Empty, NullStyle::Tilde, NullStyle::Null] {
                let nodes = crate::roundtrip::composer::compose(input).unwrap();
                let out = super::emit_roundtrip_all_with(&nodes, style).unwrap();
                assert_eq!(std::str::from_utf8(&out).unwrap(), input, "{style:?}");
            }
        }
    }

    /// A synthetic null key (assigned through the API) is a `null` or `~`
    /// token, as the fast encoder writes it, never an empty key.
    #[test]
    fn synthetic_null_key_follows_the_null_style() {
        let doc = |style| {
            let root = YamlNode::new(
                YamlNodeKind::Mapping(vec![(synthetic_null(), scalar("v"))]),
                Span::default(),
            );
            String::from_utf8(emit_roundtrip_with(&root, style).unwrap()).unwrap()
        };

        assert_eq!(doc(NullStyle::Empty), "null: v\n");
        assert_eq!(doc(NullStyle::Tilde), "~: v\n");
        assert_eq!(doc(NullStyle::Null), "null: v\n");
    }

    /// A key next to a value left out, or at the end of the input, keeps its
    /// source form, which reads back as it did.
    #[test]
    fn keys_without_a_value_keep_their_source_form() {
        for input in [
            // An anchored key below an explicit key whose `:` is left out: the
            // anchor is not one on a value of the explicit key.
            "?\n&a : 1\n",
            "a: 1\n? b\n&x c: 3\n",
            // The comment after a flow key's `:` trails the empty value, not
            // the entry inside the key, so the key stays on one line.
            "[Y]:\t#\n",
            "{a}: #\n",
            // A keep-chomped block scalar that ended the input, and still does.
            "? |+\n x",
        ] {
            assert_eq!(reemit(input), input);
        }
    }

    /// The one decision on the explicit key form: kept where the author wrote
    /// it, needed where the key cannot sit on one line, and for a synthetic
    /// key with properties after the first entry.
    #[test]
    fn key_needs_explicit_decides_the_key_form() {
        // Whether the first key of the mapping `input` needs the explicit form.
        let first_key_explicit = |input: &str, is_first: bool| {
            let root = crate::roundtrip::composer::compose(input)
                .unwrap()
                .remove(0);
            let YamlNodeKind::Mapping(pairs) = &root.kind else {
                panic!("not a mapping: {input:?}");
            };
            super::key_needs_explicit(&pairs[0].0, is_first)
        };

        for input in [
            "? a\n: 1\n",
            "?\n: 1\n",
            "? [a]\n: 1\n",
            "? - a\n: 1\n",
            "? |\n x\n: 1\n",
        ] {
            assert!(first_key_explicit(input, true), "{input:?}");
        }

        for input in ["a: 1\n", ": 1\n", "!t : 1\n", "[a]: 1\n", "[a]: # c\n"] {
            assert!(!first_key_explicit(input, true), "{input:?}");
            assert!(!first_key_explicit(input, false), "{input:?}");
        }

        // A comment inside a flow key, at any depth, spreads it over lines.
        let mut item = scalar("a");
        item.set_inline_comment(Some("c".to_owned()));
        for _ in 0..2 {
            let key = YamlNode::new(YamlNodeKind::Sequence(vec![item]), Span::default())
                .with_style(NodeStyle::Flow);
            assert!(super::key_needs_explicit(&key, true));
            item = key;
        }

        let mut synthetic = scalar("k");
        synthetic.synthetic = true;
        synthetic.set_tag(Some("!t".into()));
        assert!(super::key_needs_explicit(&synthetic, false));
        assert!(!super::key_needs_explicit(&synthetic, true));
    }

    /// Which plain texts read back as themselves, and which only do right
    /// before a key's `:`.
    #[test]
    fn plain_reads_back_where_the_scanner_reads_it_plain() {
        for value in ["a", "a-b", "a:b", "http://x", "a#b", "-a", "?a", ":a"] {
            for line_start in [false, true] {
                assert!(
                    super::plain_reads_back(value, false, line_start),
                    "{value:?}"
                );
                assert!(
                    super::plain_reads_back(value, true, line_start),
                    "{value:?}"
                );
            }
        }

        for value in ["-", "?", ":", "a:", "e :"] {
            assert!(!super::plain_reads_back(value, false, false), "{value:?}");
            assert!(super::plain_reads_back(value, true, false), "{value:?}");
        }

        for value in ["a: b", "a #b", "a\t#b", "- a", "? a", ": a"] {
            assert!(!super::plain_reads_back(value, false, false), "{value:?}");
            assert!(!super::plain_reads_back(value, true, false), "{value:?}");
        }
    }

    /// At column 0, a leading `%` and a document marker do not read back as
    /// plain text; anywhere else on a line they do.
    #[test]
    fn plain_reads_back_at_the_start_of_a_line() {
        for value in ["%", "%x", "% a", "--- a", "...\tx", "---", "..."] {
            assert!(super::plain_reads_back(value, false, false), "{value:?}");
            assert!(!super::plain_reads_back(value, false, true), "{value:?}");
        }

        // A key's `:` right after a bare marker keeps it plain; after a
        // marker and a space it does not.
        for value in ["---", "..."] {
            assert!(super::plain_reads_back(value, true, true), "{value:?}");
        }
        for value in ["%x", "--- a", "... a"] {
            assert!(!super::plain_reads_back(value, true, true), "{value:?}");
        }

        for value in ["---x", "....", "-- -", "a %", "x---"] {
            assert!(super::plain_reads_back(value, false, true), "{value:?}");
        }
    }

    /// A plain scalar the source indented, which would open a directive or a
    /// document marker at column 0, is quoted where the emitter writes it
    /// there: the root, below a `---`, behind a byte order mark, and a key of
    /// a root mapping. A tag or anchor in front of it keeps it off column 0,
    /// and so does a `---` on its line.
    #[test]
    fn plain_text_at_column_0_is_quoted_where_it_would_change_meaning() {
        for (input, expected) in [
            (" %x\n", "\"%x\"\n"),
            ("\t%\t\n", "\"%\"\t\n"),
            ("\t...\tx\n", "\"...\\tx\"\n"),
            (" --- a\n", "\"--- a\"\n"),
            (" ---\nb\n", "\"--- b\"\n"),
            ("---\n %x\n", "---\n\"%x\"\n"),
            ("a\n---\n %x\n", "a\n---\n\"%x\"\n"),
            ("--- %x\n", "--- %x\n"),
            ("\u{feff} %x\n", "\u{feff}\"%x\"\n"),
            (" %x: 1\n %y: 2\n", "\"%x\": 1\n\"%y\": 2\n"),
            (" ... a: 1\n", "\"... a\": 1\n"),
            (" ---: 1\n", "---: 1\n"),
            ("!t %x\n", "!t %x\n"),
            ("&a ... x\n", "&a ... x\n"),
            ("k: %x\n", "k: %x\n"),
        ] {
            let out = reemit_moved(input);
            assert_eq!(out, expected, "{input:?}");
            assert!(same_value(input, &out), "{input:?} -> {out:?}");
        }

        // A mapping that stays further in starts no line at column 0.
        assert_eq!(reemit(" %x: 1\n %y: 2\n"), " %x: 1\n %y: 2\n");
    }

    /// A multi-line root plain scalar keeps its source lines where none of
    /// them starts a directive or a marker at column 0.
    #[test]
    fn multiline_root_plain_scalar_replays_where_column_0_is_safe() {
        for input in ["a\n%b\n", "a\n b\n", "---\na\n%b\n"] {
            assert_eq!(reemit(input), input);
        }
    }

    /// A keep chomping indicator is found wherever it sits in the header.
    #[test]
    fn block_header_keeps_reads_the_chomping_indicator() {
        assert!(super::block_header_keeps("|+\n x"));
        assert!(super::block_header_keeps(">2+\n  x"));
        assert!(super::block_header_keeps("|+2 # c\n  x"));
        assert!(!super::block_header_keeps("|\n x"));
        assert!(!super::block_header_keeps("|- # a+b\n x"));
        assert!(!super::block_header_keeps("|2\n  +"));
    }

    /// A keep-chomped block scalar that ended the input keeps its value when
    /// output follows it, and its source form when nothing does.
    #[test]
    fn unterminated_keep_block_scalar_is_rebuilt_only_when_followed() {
        assert_eq!(reemit("k: |+\n  x"), "k: |+\n  x");
        assert_eq!(reemit("- |+\n x"), "- |+\n x");

        let mut nodes = crate::roundtrip::composer::compose("k: |+\n  x").unwrap();
        let YamlNodeKind::Mapping(pairs) = &mut nodes[0].kind else {
            panic!("not a mapping");
        };
        pairs.push((scalar("b"), scalar("1")));
        let out = super::emit_roundtrip_all_with(&nodes, NullStyle::Null).unwrap();
        let out = std::str::from_utf8(&out).unwrap();

        assert_eq!(out, "k: |-\n  x\nb: 1\n");
        assert!(same_value(out, "k: x\nb: 1\n"));
    }

    /// A value an include directive resolved to is written as the directive,
    /// with the directive's own comment. The content's comments belong to the
    /// included file, so none of them shows up here.
    #[test]
    fn a_directive_keeps_its_own_comment_and_not_its_content() {
        use crate::roundtrip::ast::{Comments, IncludeSource};

        let mut nodes = crate::roundtrip::composer::compose("a: 1\nb: 1\n").unwrap();
        let YamlNodeKind::Mapping(pairs) = &mut nodes[0].kind else {
            panic!("not a mapping");
        };

        let mut content = scalar("v");
        content.set_inline_comment(Some("from the included file".to_owned()));
        content.set_source(Some(Box::new(IncludeSource {
            copy_id: 0,
            tag: "!include".into(),
            target: "leaf.yaml".into(),
            target_style: ScalarStyle::Plain,
            target_file_id: None,
            included: None,
            comments: Some(Box::new(Comments {
                inline: Some("note".to_owned()),
                inline_spaces: 2,
                ..Comments::default()
            })),
        })));
        pairs[0].1 = content;
        pairs[1].1 = scalar("2");

        let out = super::emit_roundtrip_all_with(&nodes, NullStyle::Null).unwrap();

        assert_eq!(
            std::str::from_utf8(&out).unwrap(),
            "a: !include leaf.yaml  # note\nb: 2\n"
        );
    }

    #[test]
    fn a_block_scalar_keeps_raw_breaks_whatever_its_header_comment_holds() {
        // The source of a block scalar starts at its indicator, header comment
        // included. Only the body is the value, so only the body is counted.
        for src in [
            "k: |\n  a\u{2028}b\n",
            "k: | # n\u{2028}ote\n  a\u{2028}b\n",
            "k: > # \u{85}\u{2029}\n  a\u{85}b\n",
        ] {
            let nodes = crate::roundtrip::composer::compose(src).unwrap();
            let YamlNodeKind::Mapping(pairs) = &nodes[0].kind else {
                panic!("not a mapping: {src:?}");
            };
            assert!(super::keeps_raw_yaml_11_breaks(&pairs[0].1), "{src:?}");
        }
    }
}
