//! The scanner: the first stage of the pipeline, turning raw YAML text into a
//! flat token stream.
//!
//! It owns everything that depends on raw characters and layout: indentation
//! tracking, block versus flow context, the four scalar styles (plain, quoted,
//! literal, folded), anchors, aliases, tags, directives, and comments. Comments
//! are scanned as first-class tokens rather than discarded, which is what lets
//! the round-trip path reattach them later. Every token carries a [`Span`] so
//! later stages can report precise source locations.
//!
//! The next stage, the [`crate::parser`], consumes these tokens and groups them
//! into structural events.

mod char_traits;
pub(crate) mod comment;
mod reader;
mod scalar;
mod token;
#[cfg(test)]
mod token_tests;

use crate::fallible::{self, OutOfMemory};
use crate::limits::{MAX_DEPTH, MAX_IMPLICIT_KEY_CHARS};
use std::borrow::Cow;
use std::collections::VecDeque;

pub use comment::{Comment, CommentText};
pub use token::{Span, Token, TokenKind};

use char_traits::{is_break, is_flow_indicator, is_whitespace_or_break, is_whitespace_or_flow};
// Re-exported for the round-trip anchor setter, which validates an edited anchor
// name against the same rule the scanner uses to read one.
pub(crate) use char_traits::is_anchor_char;
// Re-exported for text that is emitted verbatim (a comment, an anchor name, a
// tag), which is checked against the scan a load runs over the whole document.
pub(crate) use reader::first_non_printable;
use reader::Reader;
// Re-exported for the include resolver, which reads files as bytes, and for the
// schema directive, which is found without a scan.
pub(crate) use reader::{invalid_utf8_error, span_after};

/// Diagnostic for flow-collection content at or below the indentation of the
/// block the collection opened in (test-suite case `9C9N`). Shared so the
/// token-level check and the plain scalar scanner, which can cross a line break
/// on its own, report it identically.
const FLOW_INDENT_MESSAGE: &str = "flow content must be indented more than its block context";

/// A possible block simple key started by a node property, an alias or a flow
/// collection (`&a key:`, `*a :`, `[a, b]:`). These do not take the inline key
/// path of a scalar, so a `:` that confirms one inserts its mapping start and
/// `Key` marker retroactively, in front of the tokens buffered since.
#[derive(Clone, Copy)]
struct PendingKey {
    /// Index in `tokens` where the `Key` marker goes.
    token_index: usize,
    /// Where the key starts: its first property or node.
    span: Span,
    /// Whether a tab preceded the key, so a `:` can reject it; see
    /// [`Scanner::tab_before_token`].
    had_tab: bool,
}

/// A node that has a place only as the start of the next key; see
/// [`Scanner::unkeyed_node`].
#[derive(Clone, Copy)]
struct UnkeyedNode {
    span: Span,
    /// Whether it is an anchor or tag, which have their own message.
    is_property: bool,
}

/// Where the entry a flow collection opens in stands with its key, saved
/// while the collection is open: the inner entries have their own.
#[derive(Clone, Copy)]
struct FlowEntryKey {
    /// See [`FlowState::key_start`].
    start: Option<Span>,
    /// See [`FlowState::explicit_key`].
    explicit: bool,
}

/// What an open flow collection is: its opening bracket.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FlowKind {
    /// A flow mapping, opened by `{`.
    Mapping,
    /// A flow sequence, opened by `[`.
    Sequence,
}

/// What an open block collection is: the token that opened its level.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    /// Opened by a `BlockMappingStart`.
    Mapping,
    /// Opened by a `BlockSequenceStart`.
    Sequence,
}

/// One block indentation level, saved on [`Scanner::indent_stack`] while a
/// deeper level is open.
#[derive(Clone, Copy)]
struct BlockLevel {
    /// See [`Scanner::current_indent`].
    indent: i32,
    /// See [`Scanner::current_kind`].
    kind: Option<BlockKind>,
}

impl BlockLevel {
    /// The document level, outside every block collection.
    const DOCUMENT: Self = Self {
        indent: -1,
        kind: None,
    };
}

/// A line number no input reaches, for a line field that has not been set
/// yet: it never equals the line of a real token.
const NO_LINE: u32 = u32::MAX;

/// The state that only means something inside a flow collection. Whether the
/// scanner is inside one at all is [`Scanner::flow_level`], which block code
/// reads too; [`Self::kinds`] always holds exactly `flow_level` entries.
///
/// The fields after `block_indent` describe the current entry of the
/// innermost collection. They are reset by [`Self::open`] when a collection
/// opens and by [`Self::start_entry`] at a `,`, and those two resets are not
/// the same set of fields; see each. Closing a collection leaves them as the
/// closed collection set them, and the `?` and `:` indicators write some of
/// them in block context too, so at block level they hold stale values until
/// the next [`Self::open`].
struct FlowState {
    /// The kind of each open flow collection, innermost last. A flow
    /// sequence's single pair requires its implicit key and `:` on one line;
    /// a flow mapping does not, so the two are distinguished here.
    kinds: Vec<FlowKind>,
    /// The key state of the entry each enclosing flow collection sits in,
    /// innermost last. A nested collection used as a key (`{[a, b]: c}`) is
    /// measured from its opening bracket once it closes, and an explicit `?`
    /// in front of it (`{? [a, b]: c}`) still lifts the limit.
    enclosing_keys: Vec<FlowEntryKey>,
    /// Source line on which the outermost open flow collection began. Used to
    /// reject a multiline flow collection used as an implicit mapping key.
    outer_start_line: u32,
    /// The block indentation in effect when the outermost flow collection
    /// opened. A flow continuation line must be indented past it. Set before
    /// anything reads it, so its starting value never matters.
    block_indent: i32,
    /// Whether a value, or the `?` or `:` of an entry without one, has been
    /// scanned since the last flow separator (`,`) or opening bracket. Used to
    /// reject empty flow entries (a leading or repeated comma).
    value_seen: bool,
    /// Whether the previous flow token completed a node value, so the next
    /// node must be preceded by a separator (`,`, or a `:`/`?` introducing a
    /// fresh key/value). A node starting while this is set means a missing
    /// entry comma (`[a b]`).
    need_sep: bool,
    /// The source line of the node that [`Self::need_sep`] is owed for: the
    /// implicit key a following `:` would pair to. Used to enforce the
    /// single-line key rule inside a flow sequence. Only read while
    /// `need_sep` is set, and always written together with it.
    pending_key_line: u32,
    /// Whether an explicit `?` key indicator is pending in the current flow
    /// entry. An explicit key may span multiple lines, so the single-line
    /// flow-sequence key rule does not apply to it.
    explicit_key: bool,
    /// Whether the previous flow node was a JSON-like key (a quoted scalar or a
    /// flow collection). After such a key a `:` may introduce the value with no
    /// separating space (`"key":value`), the adjacent-value form. Every flow
    /// token consumes it, so it only ever describes the token just before.
    prev_json: bool,
    /// Where the node of the current entry started: the implicit key a
    /// following `:` would pair, measured against [`MAX_IMPLICIT_KEY_CHARS`].
    /// Cleared by the `,`, `?` and `:` indicators.
    key_start: Option<Span>,
    /// Whether the anchor or tag just scanned stands where an implicit key
    /// can start. A plain scalar behind it is then that key, and in a flow
    /// mapping it may run over several lines (`{&a long\n  key: v}`). Without
    /// properties the scalar itself is scanned as a key. Cleared by the next
    /// node and by the `,`, `?` and `:` indicators.
    key_properties: bool,
}

impl FlowState {
    /// The state before any flow collection has opened.
    fn new() -> Self {
        Self {
            kinds: Vec::new(),
            enclosing_keys: Vec::new(),
            outer_start_line: 0,
            block_indent: -1,
            value_seen: false,
            need_sep: false,
            pending_key_line: 0,
            explicit_key: false,
            prev_json: false,
            key_start: None,
            key_properties: false,
        }
    }

    /// The kind of the innermost open flow collection, if any.
    fn innermost(&self) -> Option<FlowKind> {
        self.kinds.last().copied()
    }

    /// A flow collection of `kind` opens: it is the node of the enclosing
    /// entry, whose key waits for the collection to close, and its own first
    /// entry starts fresh.
    ///
    /// Unlike [`Self::start_entry`] this clears [`Self::prev_json`], and it
    /// moves [`Self::key_start`] onto the stack instead of dropping it.
    fn open(&mut self, kind: FlowKind) {
        self.kinds.push(kind);
        self.enclosing_keys.push(FlowEntryKey {
            start: self.key_start.take(),
            explicit: self.explicit_key,
        });

        // A freshly opened collection has no value in its first entry yet, and
        // no previous node: a collection that closed earlier at block level
        // must not lend its adjacent-value state to this one (`[a]\n[:b]`).
        self.value_seen = false;
        self.need_sep = false;
        self.explicit_key = false;
        self.prev_json = false;
        self.key_properties = false;
    }

    /// The innermost flow collection closes: back in the enclosing entry, with
    /// its key as it was. An explicit key left open inside (`{? a}`) ends with
    /// the collection. Returns the kind the collection was opened as, so the
    /// caller can check the closing bracket against it.
    ///
    /// The closed collection is a node of the enclosing entry; the caller
    /// marks that once the bracket is known to match.
    fn close(&mut self) -> Option<FlowKind> {
        let opened = self.kinds.pop();
        if let Some(enclosing) = self.enclosing_keys.pop() {
            self.key_start = enclosing.start;
            self.explicit_key = enclosing.explicit;
        }
        opened
    }

    /// A `,` starts the next entry of the current collection. The `,` was
    /// dispatched by a flow token, which already consumed
    /// [`Self::prev_json`], so it is left alone here.
    fn start_entry(&mut self) {
        self.value_seen = false;
        self.need_sep = false;
        self.explicit_key = false;
        self.key_start = None;
        self.key_properties = false;
    }

    /// A node that started on `line` is complete: the next node needs a
    /// separator first, and a `:` that follows pairs this node as its key.
    fn finish_node(&mut self, line: u32) {
        self.need_sep = true;
        self.pending_key_line = line;
        self.key_properties = false;
    }

    /// Like [`Self::finish_node`], for a JSON-like node (a quoted scalar or a
    /// flow collection), which a `:` may also follow with no space.
    fn finish_json_node(&mut self, line: u32) {
        self.finish_node(line);
        self.prev_json = true;
    }
}

/// Read a block scalar from its source text alone, as if the node holding it
/// had the indentation `parent_indent` (-1 at the document root). `source`
/// starts at the `|` or `>` header and ends after the scalar's last line, as
/// the round-trip composer keeps it. Returns `None` when that text is not a
/// block scalar at that indentation, and an error when there was no memory to
/// read it.
///
/// The round-trip emitter uses this to decide whether replaying the source
/// where the scalar is written now still yields its value: the block's
/// indentation, and so what its lines mean, depends on where it sits.
pub(crate) fn reread_block_scalar(
    source: &str,
    parent_indent: i32,
) -> Result<Option<String>, OutOfMemory> {
    let literal = match source.as_bytes().first() {
        Some(b'|') => true,
        Some(b'>') => false,
        _ => return Ok(None),
    };

    let mut reader = Reader::new(source);
    match scalar::scan_block(&mut reader, literal, parent_indent) {
        Ok(value) => Ok(Some(fallible::into_owned(value)?)),
        Err(error) if error.kind == ScanErrorKind::OutOfMemory => Err(OutOfMemory),
        Err(_) => Ok(None),
    }
}

/// Read a quoted scalar from its source text alone, from its opening quote
/// through its closing one, wherever its lines start. Returns `None` when that
/// text is not one whole quoted scalar, and an error when there was no memory
/// to read it.
pub(crate) fn reread_quoted_scalar(source: &str) -> Result<Option<String>, OutOfMemory> {
    let mut reader = Reader::new(source);
    let value = match source.as_bytes().first() {
        Some(b'"') => scalar::scan_double_quoted(&mut reader, i32::MIN),
        Some(b'\'') => scalar::scan_single_quoted(&mut reader, i32::MIN),
        _ => return Ok(None),
    };

    match value {
        Ok(value) if reader.is_eof() => Ok(Some(fallible::into_owned(value)?)),
        Err(error) if error.kind == ScanErrorKind::OutOfMemory => Err(OutOfMemory),
        _ => Ok(None),
    }
}

/// YAML scanner: converts a byte stream into a sequence of tokens.
///
/// The scanner handles indentation tracking, block/flow context management,
/// and comment extraction as first-class tokens.
///
/// # How the state fits together
///
/// **Block or flow context.** [`Self::flow_level`] picks the context: zero is
/// block context, anything else is inside a flow collection. The block
/// indentation fields and flags only mean something in block context, and
/// [`FlowState`] only in flow context. Neither is cleared when the other
/// context takes over: in `a: [b]` the block mapping level stays open while
/// `[b]` is scanned, and the entry state `[b]` left behind is still there,
/// stale, after the `]`. The next flow collection to open resets it
/// ([`FlowState::open`]). The simple key fields are only set in block
/// context, but a flow collection can itself be the key (`[a, b]: c`), so a
/// key noted at its `[` stays pending through it. `simple_key_allowed`, the
/// queue and the document-level fields matter in both contexts.
///
/// **A line break resets per-line state, and a scalar that eats one must do
/// that itself.** When [`Self::scan_to_next_token`] crosses a line break it
/// clears `on_doc_start_line`, `tab_before_token` and `overlong_key`, measures
/// `line_indent` afresh, drops a pending simple key from an earlier line, and
/// in block context allows a simple key again. [`Self::fetch_more_tokens`]
/// then checks the new line's indentation inside a flow collection. A scalar
/// scanner that consumes line breaks on its own skips all of that, so today:
///
/// - `fetch_plain_scalar` allows a simple key again only when it crossed a
///   line in block context, and drops a simple key left on an earlier line
///   (`k:\n  !!str bar\n&a z: v`). `scan_plain` repeats the flow indentation
///   and tab checks on each line it lands on, through [`scalar::FlowLines`].
/// - `fetch_block_scalar` always drops the pending simple key and allows a new
///   one (`- !t |-\n  x\n- !t k: v`).
/// - The quoted scalars check their continuation lines against
///   [`Self::quoted_parent_indent`] and leave the simple key alone. A `:` on a
///   later line ignores a key from an earlier one, since [`Self::fetch_value`]
///   only takes a key from its own line.
/// - None of them clears `overlong_key`: `fetch_value` only reports one from
///   its own line too. None updates `line_indent`, which is only read right
///   after `scan_to_next_token` crossed a line break itself.
/// - None of them clears `on_doc_start_line`. That only changes which error an
///   invalid document gets: `--- |\n x\n- y` is reported as a block
///   collection starting on the `---` line.
///
/// **Keys with something in front of them.** In block context a key that
/// starts with a property, an alias or a flow collection (`&a key: v`,
/// `*a : v`, `[a]: v`) is recorded as a [`PendingKey`]. The `:` that confirms
/// it inserts `BlockMappingStart` and `Key` in front of the tokens queued
/// since, so [`Self::next_token`] hands nothing out while one is pending. In
/// flow context nothing is recorded: `{!t a: b}`, `{*a : b}` and the
/// adjacent-value form `{"a":b}` emit a `Value` with no `Key` before it, and
/// the parser pairs it with the node in front. A scalar key with nothing in
/// front of it gets its `Key` straight away in both contexts (`a: b`,
/// `{a: b}`).
///
/// **Sentinels.** `current_indent` is `-1` at the document level, below every
/// column, so the first node at any column opens a level; the scalar scanners
/// compare against it the same way. [`NO_LINE`] marks a line
/// field that was never set. [`Self::quoted_parent_indent`] passes `i32::MIN`
/// to switch the quoted scalar indentation check off.
///
/// **After an error** the state is not consistent and the scanner is not
/// meant to be driven further; the order of writes around each error is kept
/// as it is all the same.
pub struct Scanner<'input> {
    // Input and the token queue.
    reader: Reader<'input>,
    // A front-drained queue: `fetch_*` push tokens to the back, `next_token`
    // pops from the front. A `VecDeque` keeps the handoff O(1) per token
    // (`Vec::remove(0)` would be O(n), quadratic over a long token stream).
    tokens: VecDeque<Token<'input>>,
    stream_started: bool,
    stream_ended: bool,

    // Block indentation. Block context only.
    /// The indentation of the innermost open block collection: the column its
    /// level opened at, or `-1` at the document level.
    current_indent: i32,
    /// What the innermost block level is, `None` at the document level. A
    /// non-`-` line at a sequence's own indent ends it; a mapping at the same
    /// indent simply continues.
    current_kind: Option<BlockKind>,
    /// The enclosing block levels, outermost first: what `current_indent` and
    /// `current_kind` return to as deeper levels close.
    indent_stack: Vec<BlockLevel>,
    /// Whether a tab was consumed in the whitespace immediately before the token
    /// now being fetched (block context only; reset at the start of each
    /// [`Self::scan_to_next_token`]). A tab is valid separation before a plain or
    /// flow scalar, but it cannot indent a block collection node, so a `-` entry
    /// or a mapping key positioned right after such a tab is rejected. The check
    /// is deferred to the node fetch because the tab alone does not say which it
    /// is (`foo:\n \tbar` is a value and fine; `foo:\n \tbar: 1` is a key and not).
    tab_before_token: bool,
    /// Whether the previous block token was a sequence entry `-` with no
    /// content yet. A `-` that opens a deeper indent is valid only as such an
    /// empty entry's value; otherwise it is a mis-indented item
    /// (`- key: value\n - item`). The token buffer is drained as tokens are
    /// handed out, so this cannot be read back from `tokens`.
    after_block_entry: bool,
    /// Whether reaching the current token closed one or more deeper block
    /// levels. Distinguishes a sequence item mis-indented out of a just-closed
    /// mapping (`- key: value\n - item`, an error) from a `-` that folds into a
    /// preceding plain scalar (`- a\n - b`, one scalar, no level was closed).
    unwound_block_level: bool,
    /// Whether a `:`, `?` or `-` is awaiting its node (it was emitted, and so
    /// far nothing but an anchor or tag came after it).
    block_node_pending: bool,
    /// Whether the block token being fetched stands at or before the indent of
    /// its mapping while a node is pending ([`Self::block_node_pending`]). That
    /// node must be indented past the key, so this token can only start the
    /// next key or entry. A scalar that turns out to be no key is rejected: most
    /// often its `:` was forgotten (`host:\napi\nport: 1`).
    ///
    /// A block scalar is let through. The spec wants its `|` or `>` indented as
    /// well, but PyYAML, libyaml and ruamel.yaml all read `key:\n|\n  text`, and
    /// it cannot be a key with a forgotten `:`.
    node_unindented: bool,
    /// Source line of the most recent `:` value indicator, or [`NO_LINE`]. A
    /// block sequence entry on that same line (`key: - a`) is invalid: the
    /// sequence value must begin on the next line.
    value_indicator_line: u32,
    /// Source line of the most recent anchor/tag property, or [`NO_LINE`]. A
    /// block sequence entry on that same line (`&a - x`) is invalid.
    property_line: u32,

    // Flow collections.
    /// How many flow collections are open: zero in block context.
    flow_level: u32,
    /// The state of the open flow collections and their current entry.
    flow: FlowState,
    /// Leading spaces on the line [`Self::scan_to_next_token`] last moved onto:
    /// the line's indentation. A tab is never indentation, so the flow indent
    /// check compares this rather than the column after the blanks.
    line_indent: u32,

    // Simple keys.
    simple_key_allowed: bool,
    /// A pending "possible simple key" introduced by an anchor/tag property, an
    /// alias or a flow collection at a key position (`&a key:`, `*a :`,
    /// `[a]:`). Such a key does not take the inline-key path, so its
    /// `BlockMappingStart`/`Key` must be inserted retroactively, at the column
    /// it started at, once a `:` confirms it. Block context only.
    simple_key: Option<PendingKey>,
    /// Where a pending simple key started that grew past
    /// [`MAX_IMPLICIT_KEY_CHARS`] before any `:` came. It can no longer be a
    /// key, so it was dropped and the tokens held for it released; a `:` still
    /// arriving on its line is then reported as an overlong key. Block context
    /// only.
    overlong_key: Option<Span>,
    /// A property, alias or flow collection found at or before the indent of a
    /// mapping whose value is still pending. The value must be indented past
    /// its key, so such a node can only start the next implicit key on its line
    /// (`key:\n&a next: 1`, the empty `key` followed by an anchored key). Its
    /// error is held here until a `:` on that line confirms the key; if the
    /// possible key is dropped instead (`seq:\n&anchor\n- a`, `key:\n[a]`), the
    /// error is raised. Block context only.
    unkeyed_node: Option<UnkeyedNode>,

    // Document level.
    /// Whether the cursor is still on the line of a `---` document-start marker.
    /// A block collection may not begin inline there (`--- key: value`).
    on_doc_start_line: bool,
    /// Whether a `%` directive is allowed at the current point: only at the start
    /// of the stream or right after a `...` document-end marker. Any document
    /// content or a `---` start closes the window; a `...` reopens it. A directive
    /// reached while closed (`%YAML 1.2\n---\n%YAML 1.2`) is invalid.
    directives_allowed: bool,

    // Comments.
    /// All comments seen so far, in source order. Only populated when
    /// [`Scanner::record_comments`] is enabled (the round-trip path).
    comments: Vec<Comment>,

    // Configuration.
    /// Whether to retain comments. The fast path leaves this `false` so
    /// comment scanning has near-zero cost; the round-trip path enables it.
    record_comments: bool,
    /// Accept a flow-collection line at or below the enclosing block's indent,
    /// the way PyYAML does. Off by default; see [`Self::set_lenient_flow_indent`].
    lenient_flow_indent: bool,
}

impl<'input> Scanner<'input> {
    pub fn new(input: &'input str) -> Self {
        Self {
            reader: Reader::new(input),
            // Pre-sized so ordinary documents never grow them: the token
            // queue holds a handful of lookahead tokens and the indent stack
            // tracks block nesting depth.
            tokens: VecDeque::with_capacity(16),
            stream_started: false,
            stream_ended: false,
            current_indent: BlockLevel::DOCUMENT.indent,
            current_kind: BlockLevel::DOCUMENT.kind,
            indent_stack: Vec::with_capacity(16),
            tab_before_token: false,
            after_block_entry: false,
            unwound_block_level: false,
            block_node_pending: false,
            node_unindented: false,
            value_indicator_line: NO_LINE,
            property_line: NO_LINE,
            flow_level: 0,
            flow: FlowState::new(),
            line_indent: 0,
            simple_key_allowed: true,
            simple_key: None,
            overlong_key: None,
            unkeyed_node: None,
            on_doc_start_line: false,
            directives_allowed: true,
            comments: Vec::new(),
            record_comments: false,
            lenient_flow_indent: false,
        }
    }

    pub fn new_with_file_id(input: &'input str, file_id: u32) -> Self {
        Self {
            reader: Reader::new_with_file_id(input, file_id),
            ..Self::new(input)
        }
    }

    /// Whether the input began with a UTF-8 byte order mark (now skipped).
    pub fn had_bom(&self) -> bool {
        self.reader.had_bom()
    }

    /// Enable retention of comments for the round-trip path.
    pub fn set_record_comments(&mut self, record: bool) {
        self.record_comments = record;
    }

    /// Accept flow-collection content (including the closing bracket) at or
    /// below the indentation of the block it opened in, as PyYAML does:
    ///
    /// ```yaml
    /// command: [
    ///   "echo",
    /// ]
    /// ```
    ///
    /// The spec rejects that (test-suite case `9C9N`), so this stays off unless
    /// the caller asks for PyYAML compatibility. Indentation carries no structure
    /// inside a flow collection, so skipping the check changes nothing else.
    pub fn set_lenient_flow_indent(&mut self, lenient: bool) {
        self.lenient_flow_indent = lenient;
    }

    /// Take all comments collected so far, leaving the scanner's list empty.
    pub fn take_comments(&mut self) -> Vec<Comment> {
        std::mem::take(&mut self.comments)
    }

    /// Produce the next token from the input stream.
    pub fn next_token(&mut self) -> Result<Token<'input>, ScanError> {
        loop {
            // A pending simple key means a `Key` (and possibly a
            // `BlockMappingStart`) may still need to be inserted before the
            // already-buffered tokens, so do not hand any out until it resolves.
            if self.simple_key.is_none() {
                if let Some(token) = self.tokens.pop_front() {
                    return Ok(token);
                }
            }
            if self.stream_ended {
                if let Some(token) = self.tokens.pop_front() {
                    return Ok(token);
                }
                let span = self.reader.span();
                return Ok(Token::new(TokenKind::StreamEnd, span));
            }
            self.fetch_more_tokens()?;
        }
    }

    /// The token [`Self::next_token`] would produce, left at the front of the
    /// queue for [`Self::take_token`]. A reader that looks at a token before
    /// it decides what to do with it reads it in place this way, instead of
    /// moving it out and holding it on the side.
    pub fn peek_token(&mut self) -> Result<&Token<'input>, ScanError> {
        loop {
            // The same rule as `next_token`: nothing is handed out while a
            // `Key` may still have to go in front of the queued tokens.
            if (self.simple_key.is_none() || self.stream_ended) && !self.tokens.is_empty() {
                break;
            }
            if self.stream_ended {
                // Queued, so taking it works like taking any other token.
                let span = self.reader.span();
                self.tokens
                    .push_back(Token::new(TokenKind::StreamEnd, span));
                break;
            }
            self.fetch_more_tokens()?;
        }
        Ok(self.tokens.front().expect("a token is queued"))
    }

    /// Take the token [`Self::peek_token`] showed.
    pub fn take_token(&mut self) -> Token<'input> {
        self.tokens.pop_front().expect("a token was peeked")
    }

    fn fetch_more_tokens(&mut self) -> Result<(), ScanError> {
        if !self.stream_started {
            self.stream_started = true;
            // Reject non-printable input up front (once), so every load path
            // refuses raw control characters the way the YAML spec (and PyYAML)
            // require, before any token is produced.
            self.reader.check_printable()?;
            let span = self.reader.span();
            self.tokens
                .push_back(Token::new(TokenKind::StreamStart, span));
            return Ok(());
        }

        let line_before = self.reader.line();
        self.scan_to_next_token()?;

        // Inside a flow collection, a continuation line must be indented past
        // the block context that the collection opened in. The YAML spec (and
        // the test suite, e.g. `9C9N`) treats a line at or below that column as
        // having escaped the collection, so it is malformed, even though PyYAML
        // leniently accepts it. We stay spec-strict by default; real configs that
        // rely on the lenient reading are recorded in the real-world suite's
        // xfails, and PyYAML compatibility opts back into accepting them.
        if self.flow_level > 0
            && !self.lenient_flow_indent
            && !self.reader.is_eof()
            && self.reader.line() > line_before
            && (self.line_indent as i32) <= self.flow.block_indent
        {
            return Err(ScanError::new(FLOW_INDENT_MESSAGE, self.reader.span()));
        }

        if self.flow_level == 0 && !self.reader.is_eof() {
            let column = self.reader.column() as i32;
            self.unwound_block_level = false;
            self.unwind_indents(column);
            self.close_seq_if_non_entry();
        }

        if self.reader.is_eof() && !self.stream_ended {
            if self.flow_level > 0 {
                return Err(ScanError::new(
                    "unclosed flow collection at end of input",
                    self.reader.span(),
                ));
            }
            // A simple key never completed (no `:`); its tokens stand as-is.
            self.drop_simple_key()?;
            self.unwind_indents(-1);
            self.stream_ended = true;
            let span = self.reader.span();
            self.tokens
                .push_back(Token::new(TokenKind::StreamEnd, span));
            return Ok(());
        }

        if self.reader.is_eof() {
            return Ok(());
        }

        self.drop_overlong_simple_key();
        self.fetch_next_token()
    }

    /// Drop a pending simple key once the next token starts more than
    /// [`MAX_IMPLICIT_KEY_CHARS`] past it, the way libyaml retires a stale one.
    /// It can no longer be a key, so the tokens held back for its `Key` marker
    /// are free to go: a long single-line flow collection (minified JSON) then
    /// streams through instead of sitting in the queue until its line ends.
    fn drop_overlong_simple_key(&mut self) {
        let Some(key) = self.simple_key else {
            return;
        };

        if !self.implicit_key_too_long(key.span) {
            return;
        }

        self.simple_key = None;
        self.overlong_key = Some(key.span);
    }

    /// Whether an implicit key starting at `start` and ending at the current
    /// position (its `:`) is longer than [`MAX_IMPLICIT_KEY_CHARS`]. The limit
    /// counts characters; a byte distance within it already settles the
    /// common case without decoding anything.
    fn implicit_key_too_long(&self, start: Span) -> bool {
        let end = self.reader.offset();

        // Counting stops at the first character past the limit, so a huge key
        // costs no more than one at the limit.
        end - start.offset > MAX_IMPLICIT_KEY_CHARS
            && self
                .reader
                .slice(start.offset, end)
                .chars()
                .nth(MAX_IMPLICIT_KEY_CHARS)
                .is_some()
    }

    /// Check the length of a scalar that turned out to be an implicit key,
    /// with the cursor on its `:`. In a flow collection the key starts at the
    /// entry's first property, when it has one, rather than at the scalar.
    fn check_inline_key_length(&mut self, scalar_span: Span) -> Result<(), ScanError> {
        let key_start = if self.flow_level > 0 {
            self.flow.key_start.take().unwrap_or(scalar_span)
        } else {
            scalar_span
        };

        if self.implicit_key_too_long(key_start) {
            return Err(overlong_key_error(key_start));
        }
        Ok(())
    }

    fn fetch_next_token(&mut self) -> Result<(), ScanError> {
        let ch = self.reader.peek();

        if self.flow_level > 0 {
            return self.fetch_flow_token(ch);
        }

        self.fetch_block_token(ch)
    }

    fn fetch_flow_token(&mut self, ch: char) -> Result<(), ScanError> {
        // A `---`/`...` document marker at column 0 cannot appear inside a flow
        // collection; the collection spans documents, which is invalid.
        if self.reader.column() == 0
            && (self.reader.check_ahead("---") || self.reader.check_ahead("..."))
            && self.reader.peek_at(3).is_none_or(is_whitespace_or_break)
        {
            return Err(ScanError::new(
                "a document marker is not allowed inside a flow collection",
                self.reader.span(),
            ));
        }
        // Whether the previous flow node was a JSON-like key, allowing this `:`
        // to introduce its value with no separating space. Consumed by this
        // token; a quoted scalar / flow collection re-arms it.
        let prev_json = self.flow.prev_json;
        self.flow.prev_json = false;

        // A new node may not begin while a separator is still owed from the
        // previous value (`[a b]`). The structural tokens `]`, `}`, `,` are
        // separators, and `#` errors on its own below. A `:` is never a node
        // start: even adjacent (`"foo":bar`, or a `:bar` continuation on the
        // next line) it pairs a value to the preceding node as its key. A `?`
        // or `-` followed by a blank/flow indicator is likewise a separator.
        let is_separator = matches!(ch, ']' | '}' | ',' | '#' | ':')
            || (matches!(ch, '?' | '-')
                && self.reader.peek_next().is_none_or(is_whitespace_or_flow));
        if !is_separator && self.flow.need_sep {
            return Err(ScanError::new(
                "missing ',' between flow collection entries",
                self.reader.span(),
            ));
        }

        // The first node of an entry, its properties included, is where an
        // implicit key would start. A node after `?` is an explicit key, which
        // has no length limit.
        if !is_separator && !self.flow.explicit_key && self.flow.key_start.is_none() {
            self.flow.key_start = Some(self.reader.span());
        }

        // A `:` that pairs the preceding node as an implicit key: inside a flow
        // sequence (a single-pair entry) the key and its `:` must be on one
        // line (`[ key\n : value ]` and `[ "key"\n :value ]` are invalid). A
        // flow mapping permits the `:` on a following line.
        if ch == ':'
            && self.flow.need_sep
            && !self.flow.explicit_key
            && self.flow.innermost() == Some(FlowKind::Sequence)
            && self.flow.pending_key_line != self.reader.line()
        {
            return Err(ScanError::new(
                "the implicit key of a flow sequence pair must be on one line",
                self.reader.span(),
            ));
        }

        match ch {
            '[' => self.fetch_flow_collection_start(TokenKind::FlowSequenceStart),
            '{' => self.fetch_flow_collection_start(TokenKind::FlowMappingStart),
            ']' => self.fetch_flow_collection_end(TokenKind::FlowSequenceEnd),
            '}' => self.fetch_flow_collection_end(TokenKind::FlowMappingEnd),
            ',' => self.fetch_flow_entry(),
            ':' if prev_json || self.reader.peek_next().is_none_or(is_whitespace_or_flow) => {
                self.fetch_value()
            }
            '?' if self.reader.peek_next().is_none_or(is_whitespace_or_flow) => self.fetch_key(),
            // A bare `-` (followed by a flow indicator or blank) cannot start a
            // plain scalar in flow context (`[-]`, `[-, -]`).
            '-' if self.reader.peek_next().is_none_or(is_whitespace_or_flow) => {
                Err(ScanError::new(
                    "a plain scalar cannot be a bare '-' here",
                    self.reader.span(),
                ))
            }
            // A node (scalar, alias, or a node carrying an anchor/tag, including
            // an anchored empty node) satisfies the pending flow entry.
            '\'' => self.flow_node(Self::fetch_single_quoted_scalar),
            '"' => self.flow_node(Self::fetch_double_quoted_scalar),
            '&' => self.flow_node(Self::fetch_anchor),
            '*' => self.flow_node(Self::fetch_alias),
            '!' => self.flow_node(Self::fetch_tag),
            '#' => Err(ScanError::new(
                "a comment must be preceded by whitespace",
                self.reader.span(),
            )),
            // `@` and the backtick are reserved indicators in YAML: they cannot
            // start a plain scalar (they must be quoted), matching PyYAML.
            '@' | '`' => Err(reserved_indicator_error(ch, self.reader.span())),
            // `|` and `>` open a block scalar, which a flow collection cannot
            // hold, and no indicator starts a plain scalar. Read as text, a
            // copy to a block collection would be a block scalar there.
            '|' | '>' => Err(block_indicator_in_flow_error(ch, self.reader.span())),
            _ => self.flow_node(Self::fetch_plain_scalar),
        }
    }

    /// Run a value-producing fetch and mark that this flow entry now has a value.
    fn flow_node(
        &mut self,
        fetch: fn(&mut Self) -> Result<(), ScanError>,
    ) -> Result<(), ScanError> {
        fetch(self)?;
        self.flow.value_seen = true;
        Ok(())
    }

    fn fetch_block_token(&mut self, ch: char) -> Result<(), ScanError> {
        self.node_unindented =
            self.block_node_pending && self.reader.column() as i32 <= self.current_indent;
        // Any token other than a node property (anchor/tag) settles a pending
        // node: a scalar/collection fills it, a new key/entry leaves it null.
        // Only a property keeps it open, so the indentation of what follows the
        // property can still be checked against the key.
        if !matches!(ch, '&' | '!') {
            self.block_node_pending = false;
        }
        // Each block token clears the "just after a `-`" state; a block entry
        // re-sets it at the end of `fetch_block_entry`. Capture it first so the
        // entry can tell whether it follows an empty parent entry.
        let after_entry = self.after_block_entry;
        self.after_block_entry = false;
        // Directives are only valid before a document. A `%` keeps the window
        // open and `...` reopens it (handled in their fetchers); anything else
        // here, document content or a `---` start, closes it.
        let is_directive = ch == '%' && self.reader.column() == 0;
        // A document-end marker is only one at column 0; an indented `...` is a
        // plain scalar (`key: ...`, `- ...`), so it must not reopen the directive
        // window any more than it ends the document below.
        let is_doc_end = ch == '.'
            && self.reader.column() == 0
            && self.reader.check_ahead("...")
            && self.reader.peek_at(3).is_none_or(is_whitespace_or_break);
        if !is_directive && !is_doc_end {
            self.directives_allowed = false;
        }
        match ch {
            '-' if self.reader.check_next_is_blank()
                || self.reader.check_next_is_break_or_eof() =>
            {
                self.fetch_block_entry(after_entry)
            }
            // `---`/`...` are document markers only at the start of a line
            // (column 0). Indented, they are ordinary plain-scalar content in a
            // mapping value or sequence item (`key: ...`, `- ---`), which the spec
            // and PyYAML both read as the literal string, not a marker.
            '-' if self.reader.column() == 0
                && self.reader.check_ahead("---")
                && self.reader.peek_at(3).is_none_or(is_whitespace_or_break) =>
            {
                self.fetch_document_start()
            }
            '.' if self.reader.column() == 0
                && self.reader.check_ahead("...")
                && self.reader.peek_at(3).is_none_or(is_whitespace_or_break) =>
            {
                self.fetch_document_end()
            }
            '%' if self.reader.column() == 0 => self.fetch_directive(),
            '[' => self.fetch_flow_collection_start(TokenKind::FlowSequenceStart),
            '{' => self.fetch_flow_collection_start(TokenKind::FlowMappingStart),
            ']' => self.fetch_flow_collection_end(TokenKind::FlowSequenceEnd),
            '}' => self.fetch_flow_collection_end(TokenKind::FlowMappingEnd),
            '?' if self.reader.peek_next().is_none_or(is_whitespace_or_break) => self.fetch_key(),
            ':' if self.reader.peek_next().is_none_or(is_whitespace_or_break) => self.fetch_value(),
            // A plain scalar can contain a comma but cannot begin with one: the
            // comma is a flow indicator excluded from the plain first character
            // (e.g. a tag immediately followed by `,`, as in `!!str, xxx`).
            ',' => Err(ScanError::new(
                "a plain scalar cannot start with ','",
                self.reader.span(),
            )),
            '\'' => self.fetch_single_quoted_scalar(),
            '"' => self.fetch_double_quoted_scalar(),
            '|' => self.fetch_block_scalar(true),
            '>' => self.fetch_block_scalar(false),
            '&' => self.fetch_anchor(),
            '*' => self.fetch_alias(),
            '!' => self.fetch_tag(),
            '#' => Err(ScanError::new(
                "a comment must be preceded by whitespace",
                self.reader.span(),
            )),
            // `@` and the backtick are reserved indicators in YAML: they cannot
            // start a plain scalar (they must be quoted), matching PyYAML.
            '@' | '`' => Err(reserved_indicator_error(ch, self.reader.span())),
            _ => self.fetch_plain_scalar(),
        }
    }

    // -- Skip whitespace and comments --

    fn scan_to_next_token(&mut self) -> Result<(), ScanError> {
        // A `#` only begins a comment when it is at the start of input/line or
        // preceded by whitespace; otherwise it is not a comment indicator and a
        // `#` reaching the token dispatcher is rejected as stray content.
        //
        // A tab is never indentation (YAML indents with spaces), but it is valid
        // separation before a plain or flow scalar. Whether a leading or
        // separating tab is an error therefore depends on the node it precedes,
        // so we only record that a tab was seen and defer the verdict to the node
        // fetch (`fetch_block_entry`, the key promotions); see `tab_before_token`.
        self.tab_before_token = false;
        loop {
            match self.reader.peek() {
                ' ' => {
                    // Indentation and separation are runs of spaces; skip the
                    // whole run in one pass rather than one byte per loop turn.
                    let starts_line = self.reader.column() == 0;
                    self.reader.skip_spaces();
                    if starts_line {
                        self.line_indent = self.reader.column();
                    }
                }
                '\t' => {
                    if self.flow_level == 0 {
                        self.tab_before_token = true;
                    } else if self.reader.column() == 0 {
                        // A flow collection spanning lines indents continuation
                        // lines with spaces, so a tab opening a line is invalid
                        // indentation (`[\n\tfoo]`). It is allowed only when it
                        // merely separates flow punctuation (`\t[`) or sits on a
                        // blank line; a tab after leading spaces is separation,
                        // not indentation, so this only fires at column 0.
                        let next = self.reader.peek_after_blanks();
                        let separating = next.is_none_or(|c| is_break(c) || is_flow_indicator(c));
                        if !separating {
                            return Err(tab_indent_error(self.reader.span()));
                        }
                    }
                    self.reader.advance();
                }
                '\n' | '\r' => {
                    self.reader.advance_line();
                    self.line_indent = 0;
                    self.on_doc_start_line = false;
                    // Only a tab on the token's own line is indentation for it; a
                    // tab on an intervening blank line is just blank content.
                    self.tab_before_token = false;
                    // A block simple key must complete on its own line; once the
                    // line ends with no `:`, it was an ordinary node.
                    // A node waiting on that key is rejected here too, also
                    // when the key was dropped before for its length.
                    if self.unkeyed_node.is_some()
                        || self
                            .simple_key
                            .is_some_and(|key| key.span.line != self.reader.line())
                    {
                        self.drop_simple_key()?;
                    }
                    self.overlong_key = None;
                    if self.flow_level == 0 {
                        self.simple_key_allowed = true;
                    }
                }
                '#' if self.reader.prev_is_whitespace_or_start() => {
                    self.scan_comment()?;
                }
                _ => break,
            }
        }
        Ok(())
    }

    fn scan_comment(&mut self) -> Result<(), ScanError> {
        let span = self.reader.span();
        self.reader.advance(); // skip '#'
        let start = self.reader.offset();
        while !self.reader.is_eof() && !is_break(self.reader.peek()) {
            self.reader.advance();
        }
        if !self.record_comments {
            return Ok(());
        }

        // The white space at the end is no part of the text, and neither is one
        // space in front of it. Both are kept apart, so a rebuilt line is the
        // way it was written.
        let written = CommentText::split(self.reader.slice(start, self.reader.offset()));
        let comment = Comment {
            text: fallible::copy_text(written.text)?,
            unspaced: written.unspaced,
            line_end_blanks: fallible::copy_text(written.line_end_blanks)?,
            span,
        };
        fallible::push(&mut self.comments, comment)?;
        Ok(())
    }

    /// Check if ':' (value indicator) follows the current position, skipping
    /// spaces and tabs (`"key"\t: value`). Used after scanning a scalar to
    /// detect mapping keys. Does not cross line boundaries.
    fn check_value_after_scalar(&mut self) -> bool {
        let saved = self.reader.save();
        while !self.reader.is_eof() && matches!(self.reader.peek(), ' ' | '\t') {
            self.reader.advance();
        }
        if !self.reader.is_eof() && self.reader.peek() == ':' {
            let next = self.reader.peek_next();
            if next.is_none_or(is_whitespace_or_break)
                || (self.flow_level > 0 && next.is_some_and(is_flow_indicator))
            {
                return true;
            }
        }
        self.reader.restore(saved);
        false
    }

    /// After a complete node in block context (a quoted scalar or a closed flow
    /// collection), only a line break, a comment, or `:` (making it a mapping
    /// key) may follow on the line. Trailing plain content (`key: "x" junk`,
    /// `{a: b}junk`) is invalid. In flow context the surrounding separators
    /// (`,` `]` `}`) govern instead, so this is a no-op there.
    fn check_no_block_trailing(&self, context: &str) -> Result<(), ScanError> {
        if self.flow_level > 0 {
            return Ok(());
        }
        match self.reader.peek_after_blanks() {
            None | Some('\n' | '\r' | '#' | ':') => Ok(()),
            Some(_) => Err(ScanError::new(
                format!("unexpected content after {context}"),
                self.reader.span(),
            )),
        }
    }

    // -- Indentation --

    /// Open a new block-context indentation level, emitting `kind` (a
    /// `BlockMappingStart`/`BlockSequenceStart`) stamped with `span`: the
    /// position of the first key or entry, so collection nodes report an
    /// accurate source location.
    fn roll_indent(
        &mut self,
        column: i32,
        span: Span,
        kind: TokenKind<'input>,
    ) -> Result<(), ScanError> {
        if self.flow_level > 0 {
            return Ok(());
        }
        // A block mapping or sequence cannot begin on the `---` line itself; the
        // marker line may only carry a scalar or a flow node.
        if self.on_doc_start_line {
            return Err(ScanError::new(
                "a block collection cannot start on the same line as ---",
                span,
            ));
        }
        if column > self.current_indent {
            let block_kind = if matches!(kind, TokenKind::BlockSequenceStart) {
                BlockKind::Sequence
            } else {
                BlockKind::Mapping
            };
            self.push_block_level(column, block_kind);
            self.tokens.push_back(Token::new(kind, span));
        }
        Ok(())
    }

    fn unwind_indents(&mut self, column: i32) {
        if self.flow_level > 0 {
            return;
        }
        while self.current_indent > column {
            let span = self.reader.span();
            self.tokens.push_back(Token::new(TokenKind::BlockEnd, span));
            self.pop_block_level();
            self.unwound_block_level = true;
        }
    }

    /// Close a block sequence when a non-`-` line appears at the sequence's own
    /// indent (`- a\n- b\ninvalid`). A block sequence's items are all introduced
    /// by `-`; other content at its indent belongs to an enclosing level.
    fn close_seq_if_non_entry(&mut self) {
        // Only when the current level is a sequence, the cursor sits exactly at
        // its indent, and the next token is not a block entry `-`.
        if self.current_kind != Some(BlockKind::Sequence) || self.flow_level > 0 {
            return;
        }
        if self.reader.column() as i32 != self.current_indent {
            return;
        }
        let is_block_entry = self.reader.peek() == '-'
            && (self.reader.check_next_is_blank() || self.reader.check_next_is_break_or_eof());
        if is_block_entry {
            return;
        }
        let span = self.reader.span();
        self.tokens.push_back(Token::new(TokenKind::BlockEnd, span));
        self.pop_block_level();
    }

    /// Open a block level of `kind` at `indent`, saving the current one.
    fn push_block_level(&mut self, indent: i32, kind: BlockKind) {
        self.indent_stack.push(BlockLevel {
            indent: self.current_indent,
            kind: self.current_kind,
        });
        self.current_indent = indent;
        self.current_kind = Some(kind);
    }

    /// Close the current block level, back to the one it opened in.
    fn pop_block_level(&mut self) {
        let enclosing = self.indent_stack.pop().unwrap_or(BlockLevel::DOCUMENT);
        self.current_indent = enclosing.indent;
        self.current_kind = enclosing.kind;
    }

    // -- Document markers --

    fn fetch_document_start(&mut self) -> Result<(), ScanError> {
        self.unwind_indents(-1);
        self.current_indent = -1;
        let span = self.reader.span();
        self.reader.advance_n(3); // skip '---'
        self.simple_key_allowed = false;
        self.on_doc_start_line = true;
        self.tokens
            .push_back(Token::new(TokenKind::DocumentStart, span));
        Ok(())
    }

    fn fetch_document_end(&mut self) -> Result<(), ScanError> {
        self.unwind_indents(-1);
        self.current_indent = -1;
        let span = self.reader.span();
        self.reader.advance_n(3); // skip '...'

        // Only spaces and a comment may follow `...` on its line; a node cannot
        // (unlike `---`, which may carry inline content).
        let next = self.reader.peek_after_blanks();
        if !matches!(next, None | Some('\n' | '\r' | '#')) {
            return Err(ScanError::new(
                "unexpected content after document-end marker (...)",
                span,
            ));
        }
        self.simple_key_allowed = false;
        // A `...` ends the document, so directives may introduce the next one.
        self.directives_allowed = true;
        self.tokens
            .push_back(Token::new(TokenKind::DocumentEnd, span));
        Ok(())
    }

    fn fetch_directive(&mut self) -> Result<(), ScanError> {
        // A directive is valid only at the start of the stream or right after a
        // `...` document-end marker; otherwise the previous document is still
        // open and must be closed with `...` first.
        if !self.directives_allowed {
            return Err(ScanError::new(
                "a directive must start the stream or follow a document-end marker (...)",
                self.reader.span(),
            ));
        }
        self.unwind_indents(-1);
        let span = self.reader.span();
        self.reader.advance(); // skip '%'
        let start = self.reader.offset();
        while !self.reader.is_eof() && !is_break(self.reader.peek()) {
            self.reader.advance();
        }
        let text = fallible::copy_text(self.reader.slice(start, self.reader.offset()))?;
        self.simple_key_allowed = false;
        self.tokens
            .push_back(Token::new(TokenKind::Directive(text), span));
        Ok(())
    }

    // -- Flow collections --

    fn fetch_flow_collection_start(&mut self, kind: TokenKind<'input>) -> Result<(), ScanError> {
        let span = self.reader.span();
        // Bound flow nesting in the scanner so a `[[[[...` bomb trips the depth
        // guard here (before EOF) rather than building an unbounded token run.
        if self.flow_level as usize >= MAX_DEPTH {
            return Err(ScanError::new(
                format!("maximum nesting depth ({MAX_DEPTH}) exceeded"),
                span,
            ));
        }
        if self.flow_level == 0 {
            self.flow.outer_start_line = span.line;
            self.flow.block_indent = self.current_indent;
            // A top-level flow collection may itself be a block mapping key
            // (`[a, b]: c`). Record it as a possible simple key so a following
            // `:` inserts the mapping start and `Key` marker before it.
            self.note_possible_simple_key(span);
            self.hold_unindented_node(span, false);
        }
        self.reader.advance();
        self.flow_level += 1;
        let flow_kind = if matches!(kind, TokenKind::FlowMappingStart) {
            FlowKind::Mapping
        } else {
            FlowKind::Sequence
        };
        self.flow.open(flow_kind);
        self.simple_key_allowed = true;
        self.tokens.push_back(Token::new(kind, span));
        Ok(())
    }

    fn fetch_flow_collection_end(&mut self, kind: TokenKind<'input>) -> Result<(), ScanError> {
        let span = self.reader.span();
        if self.flow_level == 0 {
            let bracket = if matches!(kind, TokenKind::FlowSequenceEnd) {
                ']'
            } else {
                '}'
            };
            return Err(ScanError::new(
                format!("unexpected '{bracket}' with no open flow collection"),
                span,
            ));
        }
        self.reader.advance();
        self.flow_level -= 1;
        // The closing indicator must match the opener: `]` closes a `[` and `}`
        // closes a `{`. A mismatch (`[a, b}` or `{a: b]`) is invalid YAML, which
        // the spec and the YAML test suite reject rather than silently accept.
        let opened = self.flow.close();
        let closing = if matches!(kind, TokenKind::FlowMappingEnd) {
            FlowKind::Mapping
        } else {
            FlowKind::Sequence
        };
        if opened != Some(closing) {
            let (opener, closer) = if closing == FlowKind::Mapping {
                ('[', '}')
            } else {
                ('{', ']')
            };
            return Err(ScanError::new(
                format!("mismatched flow collection: '{closer}' cannot close a '{opener}'"),
                span,
            ));
        }
        self.simple_key_allowed = false;
        // A closed collection is itself a value in the entry that contained it,
        // and a JSON-like key that a following `:` may bind adjacently.
        self.flow.value_seen = true;
        self.flow.finish_json_node(span.line);
        self.tokens.push_back(Token::new(kind, span));
        if self.flow_level == 0 {
            // Back at block level, a closed flow collection is a complete node;
            // trailing plain content on the line (`{a: b}junk`) is invalid.
            self.check_no_block_trailing("flow collection")?;
            // A flow collection used as an implicit key (`[a]: b`) must fit on a
            // single line.
            if span.line != self.flow.outer_start_line && self.followed_by_value_indicator() {
                return Err(ScanError::new(
                    "a multiline flow collection cannot be an implicit mapping key",
                    span,
                ));
            }
        }
        Ok(())
    }

    /// Whether the next non-space character on the line is a `:` value indicator.
    fn followed_by_value_indicator(&self) -> bool {
        self.reader.peek_after_blanks() == Some(':')
    }

    fn fetch_flow_entry(&mut self) -> Result<(), ScanError> {
        let span = self.reader.span();
        // A `,` must separate two values; an empty entry (a leading or repeated
        // comma, as in `[, a]` or `[a, , b]`) is invalid.
        if !self.flow.value_seen {
            return Err(ScanError::new("empty flow entry (stray ',')", span));
        }
        self.reader.advance(); // skip ','
        self.simple_key_allowed = true;
        self.flow.start_entry();
        self.tokens
            .push_back(Token::new(TokenKind::FlowEntry, span));
        Ok(())
    }

    // -- Block entries --

    fn fetch_block_entry(&mut self, after_entry: bool) -> Result<(), ScanError> {
        let column = self.reader.column() as i32;
        let span = self.reader.span();
        // A tab cannot indent a block sequence entry, whether it leads the line
        // or separates the entry from a parent indicator (`-\t-`, `- \t-`).
        if self.tab_before_token {
            return Err(tab_indent_error(span));
        }
        // A block sequence value must begin on the line after its mapping key,
        // not inline after the `:` (`key: - a`).
        if span.line == self.value_indicator_line {
            return Err(ScanError::new(
                "a block sequence cannot start on the same line as its mapping key",
                span,
            ));
        }
        // Nor inline after an anchor/tag property (`&a - x`).
        if span.line == self.property_line {
            return Err(ScanError::new(
                "a block sequence entry cannot follow an anchor or tag on the same line",
                span,
            ));
        }
        // A `-` that opens a deeper indent level inside an existing sequence,
        // reached by closing a deeper block (a mapping), is a mis-indented item
        // (`- key: value\n - item`). It is valid only as an empty parent entry's
        // value, which directly follows that entry's own `-`. When no level was
        // closed the `-` belongs to a folding plain scalar (`- a\n - b`), so it
        // is left alone.
        if column > self.current_indent
            && self.current_kind == Some(BlockKind::Sequence)
            && !after_entry
            && self.unwound_block_level
        {
            return Err(ScanError::new(
                "a sequence entry is indented past its sequence",
                span,
            ));
        }
        self.roll_indent(column, span, TokenKind::BlockSequenceStart)?;
        self.reader.advance(); // skip '-'
        if self.reader.peek() == ' ' {
            self.reader.advance();
        }
        self.simple_key_allowed = true;
        self.after_block_entry = true;
        self.block_node_pending = true;
        self.tokens
            .push_back(Token::new(TokenKind::BlockEntry, span));
        Ok(())
    }

    // -- Key / Value --

    fn fetch_key(&mut self) -> Result<(), ScanError> {
        let span = self.reader.span();
        // A `?` opens a block mapping; a tab cannot indent it, so a leading tab
        // before the `?` is invalid.
        if self.flow_level == 0 && self.tab_before_token {
            return Err(tab_indent_error(span));
        }
        if self.flow_level == 0 {
            let column = self.reader.column() as i32;
            self.roll_indent(column, span, TokenKind::BlockMappingStart)?;
        }
        self.reader.advance(); // skip '?'

        // Nor can a tab indent the explicit key's own node (`?\tkey`).
        if self.flow_level == 0 && self.reader.peek() == '\t' {
            return Err(tab_indent_error(self.reader.span()));
        }
        if !self.reader.is_eof() && self.reader.peek() == ' ' {
            self.reader.advance();
        }
        // After `?`, a simple key is allowed: the explicit key's node may be a
        // compact block mapping or sequence on the same line (`? a: b`, spec
        // example 8.19). Flow already allowed it; block must too.
        self.simple_key_allowed = true;
        // A `?` introduces a fresh key, satisfying any owed separator. Mark it
        // explicit so the single-line flow-sequence key rule is relaxed.
        self.flow.need_sep = false;
        if self.flow_level > 0 {
            self.flow.explicit_key = true;
            self.flow.key_start = None;
            self.flow.key_properties = false;
            // A bare `?` is an entry by itself, with an empty key: a `,` can
            // follow it (`{? , b: 1}`).
            self.flow.value_seen = true;
        } else {
            self.block_node_pending = true;
        }
        self.tokens
            .push_back(Token::new(TokenKind::Key { explicit: true }, span));
        Ok(())
    }

    fn fetch_value(&mut self) -> Result<(), ScanError> {
        let span = self.reader.span();
        if self.flow_level > 0 && !self.flow.explicit_key {
            if let Some(key_start) = self.flow.key_start.take() {
                if self.implicit_key_too_long(key_start) {
                    return Err(overlong_key_error(key_start));
                }
            }
        }
        self.flow.key_start = None;
        self.flow.key_properties = false;

        if self.flow_level == 0 {
            if let Some(key_start) = self
                .overlong_key
                .take()
                .filter(|key_start| key_start.line == span.line)
            {
                return Err(overlong_key_error(key_start));
            }

            if let Some(key) = self
                .simple_key
                .take()
                .filter(|key| key.span.line == span.line)
            {
                // A tab cannot indent the mapping this key opens.
                if key.had_tab {
                    return Err(tab_indent_error(span));
                }
                // Dropping an overlong key waits while a property depends on
                // it (see `drop_overlong_simple_key`), so it may land here.
                if self.implicit_key_too_long(key.span) {
                    return Err(overlong_key_error(key.span));
                }
                // The key this `:` confirms is what a node at the pending
                // value's indent was waiting to start.
                self.unkeyed_node = None;
                // A property-prefixed key (`&a key:`) confirmed by this `:`.
                // Insert the mapping-start and key marker retroactively at the
                // key's own column, before its buffered tokens.
                let key_col = key.span.column as i32;
                let mut at = key.token_index;
                if key_col > self.current_indent {
                    self.push_block_level(key_col, BlockKind::Mapping);
                    self.tokens
                        .insert(at, Token::new(TokenKind::BlockMappingStart, key.span));
                    at += 1;
                }
                self.tokens
                    .insert(at, Token::new(TokenKind::Key { explicit: false }, key.span));
            } else {
                let column = self.reader.column() as i32;
                self.roll_indent(column, span, TokenKind::BlockMappingStart)?;
            }
        }
        self.reader.advance(); // skip ':'
        if !self.reader.is_eof() && self.reader.peek() == ' ' {
            self.reader.advance();
        }
        // After `:`, a simple key is allowed so the value may be a compact block
        // mapping on the same line (the `: moon: white` value of an explicit key,
        // spec example 8.19).
        self.simple_key_allowed = true;
        // A `:` introduces a fresh value, satisfying any owed separator and
        // closing out any explicit key.
        self.flow.need_sep = false;
        self.flow.explicit_key = false;
        if self.flow_level == 0 {
            self.block_node_pending = true;
        } else {
            // A bare `:` is an entry by itself, with an empty key and value:
            // a `,` can follow it (`{: , b: 1}`).
            self.flow.value_seen = true;
        }
        self.tokens.push_back(Token::new(TokenKind::Value, span));
        Ok(())
    }

    /// Hold a property, alias or flow collection that is not indented past the
    /// key whose value is still pending ([`Self::node_unindented`]). Whether a
    /// `:` makes it the next key is not known yet; see [`Self::unkeyed_node`].
    fn hold_unindented_node(&mut self, span: Span, is_property: bool) {
        if self.node_unindented {
            self.unkeyed_node = Some(UnkeyedNode { span, is_property });
        }
    }

    /// Forget the pending possible simple key: the `:` that would confirm it
    /// can no longer come. A node waiting on that key to give it a place
    /// ([`Self::unkeyed_node`]) has none, so it is rejected here.
    fn drop_simple_key(&mut self) -> Result<(), ScanError> {
        self.simple_key = None;
        match self.unkeyed_node.take() {
            Some(node) if node.is_property => Err(unkeyed_property_error(node.span)),
            Some(node) => Err(unkeyed_value_error(node.span)),
            None => Ok(()),
        }
    }

    /// Record a possible block simple key at the current property token, so a
    /// later `:` on the same line can retroactively insert the mapping start and
    /// `Key` marker before the property's tokens. Only the first property of a
    /// potential key is recorded.
    fn note_possible_simple_key(&mut self, span: Span) {
        if self.flow_level == 0 && self.simple_key_allowed && self.simple_key.is_none() {
            self.simple_key = Some(PendingKey {
                token_index: self.tokens.len(),
                span,
                had_tab: self.tab_before_token,
            });
        }
    }

    // -- Anchors and aliases --

    fn fetch_anchor(&mut self) -> Result<(), ScanError> {
        let span = self.reader.span();
        self.note_possible_simple_key(span);
        self.reader.advance(); // skip '&'
        let start = self.reader.offset();
        while !self.reader.is_eof() && is_anchor_char(self.reader.peek()) {
            self.reader.advance();
        }
        if self.reader.offset() == start {
            return Err(ScanError::new("expected anchor name", span));
        }
        let name = fallible::copy_text(self.reader.slice(start, self.reader.offset()))?;
        self.note_key_properties();
        self.simple_key_allowed = false;
        if self.flow_level == 0 {
            self.property_line = span.line;
            self.hold_unindented_node(span, true);
        }
        self.tokens
            .push_back(Token::new(TokenKind::Anchor(name), span));
        Ok(())
    }

    fn fetch_alias(&mut self) -> Result<(), ScanError> {
        let span = self.reader.span();
        // An alias may itself be a mapping key (`*a : value`); record it as a
        // possible simple key so a following `:` can insert the mapping start
        // and `Key` marker before it, as for an anchor/tag-prefixed key.
        self.note_possible_simple_key(span);
        self.reader.advance(); // skip '*'
        let start = self.reader.offset();
        while !self.reader.is_eof() && is_anchor_char(self.reader.peek()) {
            self.reader.advance();
        }
        if self.reader.offset() == start {
            return Err(ScanError::new("expected alias name", span));
        }
        let name = fallible::copy_text(self.reader.slice(start, self.reader.offset()))?;
        self.simple_key_allowed = false;
        // An alias is a complete node; a following node needs a separator.
        if self.flow_level > 0 {
            self.flow.finish_node(span.line);
        } else {
            self.hold_unindented_node(span, false);
        }
        self.tokens
            .push_back(Token::new(TokenKind::Alias(name), span));
        Ok(())
    }

    // -- Tags --

    /// Remember that a property in a flow collection stands where an implicit
    /// key can start (see [`FlowState::key_properties`]). Called before the
    /// property takes `simple_key_allowed` away.
    fn note_key_properties(&mut self) {
        if self.flow_level > 0 && self.simple_key_allowed {
            self.flow.key_properties = true;
        }
    }

    fn fetch_tag(&mut self) -> Result<(), ScanError> {
        let span = self.reader.span();
        self.note_possible_simple_key(span);
        self.note_key_properties();
        if self.flow_level == 0 {
            self.property_line = span.line;
            self.hold_unindented_node(span, true);
        }
        self.reader.advance(); // skip first '!'
        let start = self.reader.offset();

        if self.reader.peek() == '!' {
            // Secondary tag: !!tag
            self.reader.advance();
            while !self.reader.is_eof()
                && !is_whitespace_or_break(self.reader.peek())
                && self.reader.peek() != ','
                && self.reader.peek() != ']'
                && self.reader.peek() != '}'
            {
                self.reader.advance();
            }
            let suffix = self.reader.slice(start, self.reader.offset());
            let tag = format!("!{suffix}");
            self.simple_key_allowed = false;
            self.tokens.push_back(Token::new(TokenKind::Tag(tag), span));
        } else if self.reader.peek() == '<' {
            // Verbatim tag: !<tag>. The body is URI text with no whitespace or
            // line breaks, terminated by `>`. Stopping only at `>`/EOF would let
            // an unterminated `!<foo` swallow the rest of the document, so a
            // break or whitespace inside the body ends the scan and (with a
            // missing `>`) is reported instead of silently consumed.
            self.reader.advance(); // skip '<'
            let inner_start = self.reader.offset();
            while !self.reader.is_eof()
                && self.reader.peek() != '>'
                && !is_whitespace_or_break(self.reader.peek())
            {
                self.reader.advance();
            }
            if self.reader.peek() != '>' {
                return Err(ScanError::new(
                    "unterminated verbatim tag: expected '>'",
                    span,
                ));
            }
            let tag = fallible::copy_text(self.reader.slice(inner_start, self.reader.offset()))?;
            self.reader.advance(); // skip '>'
            if tag.is_empty() {
                return Err(ScanError::new("a verbatim tag must not be empty", span));
            }
            self.simple_key_allowed = false;
            self.tokens
                .push_back(Token::new(TokenKind::Tag(format!("!<{tag}>")), span));
        } else {
            // Primary tag: !tag
            while !self.reader.is_eof()
                && !is_whitespace_or_break(self.reader.peek())
                && self.reader.peek() != ','
                && self.reader.peek() != ']'
                && self.reader.peek() != '}'
            {
                self.reader.advance();
            }
            let suffix = self.reader.slice(start, self.reader.offset());
            let tag = if suffix.is_empty() {
                "!".to_owned()
            } else {
                format!("!{suffix}")
            };
            self.simple_key_allowed = false;
            self.tokens.push_back(Token::new(TokenKind::Tag(tag), span));
        }

        Ok(())
    }

    // -- Scalars --

    fn fetch_single_quoted_scalar(&mut self) -> Result<(), ScanError> {
        let was_simple_key_allowed = self.simple_key_allowed;
        let had_leading_tab = self.tab_before_token;
        let span = self.reader.span();
        let parent_indent = self.quoted_parent_indent();
        let value = scalar::scan_single_quoted(&mut self.reader, parent_indent)?;
        self.finish_quoted_scalar(
            value,
            ScalarStyle::SingleQuoted,
            span,
            was_simple_key_allowed,
            had_leading_tab,
        )
    }

    fn fetch_double_quoted_scalar(&mut self) -> Result<(), ScanError> {
        let was_simple_key_allowed = self.simple_key_allowed;
        let had_leading_tab = self.tab_before_token;
        let span = self.reader.span();
        let parent_indent = self.quoted_parent_indent();
        let value = scalar::scan_double_quoted(&mut self.reader, parent_indent)?;
        self.finish_quoted_scalar(
            value,
            ScalarStyle::DoubleQuoted,
            span,
            was_simple_key_allowed,
            had_leading_tab,
        )
    }

    /// The block indentation a quoted scalar's continuation lines must beat. In
    /// a flow collection that is the block the collection opened in, the same
    /// rule as for any other flow content, unless the lenient flow indentation
    /// (PyYAML compatibility) is on: then `i32::MIN`, which disables the check.
    fn quoted_parent_indent(&self) -> i32 {
        if self.flow_level == 0 {
            self.current_indent
        } else {
            self.strict_flow_indent().unwrap_or(i32::MIN)
        }
    }

    /// Inside a flow collection, the block indentation every line must be
    /// indented past (test-suite case `9C9N`); `None` outside a flow collection
    /// or when the lenient flow indentation (PyYAML compatibility) is on.
    fn strict_flow_indent(&self) -> Option<i32> {
        (self.flow_level > 0 && !self.lenient_flow_indent).then_some(self.flow.block_indent)
    }

    /// Shared tail of the single- and double-quoted scalar fetchers, which differ
    /// only in their scan function and `ScalarStyle`. The reader sits just past
    /// the closing quote. Emits the scalar as a mapping key when a `:` follows it,
    /// otherwise as a plain value.
    fn finish_quoted_scalar(
        &mut self,
        value: Cow<'input, str>,
        style: ScalarStyle,
        span: Span,
        was_simple_key_allowed: bool,
        had_leading_tab: bool,
    ) -> Result<(), ScanError> {
        let content_end = self.reader.offset();
        let end_line = self.reader.line();
        self.simple_key_allowed = false;

        if was_simple_key_allowed
            && !(self.flow_level > 0 && self.flow.explicit_key)
            && self.check_value_after_scalar()
        {
            if self.flow_level == 0 && span.line != end_line {
                return Err(ScanError::new(
                    "an implicit mapping key cannot span multiple lines",
                    span,
                ));
            }
            self.check_inline_key_length(span)?;
            if self.flow_level == 0 {
                // A tab cannot indent the mapping this quoted key opens, matching
                // the plain-key rule (`a:\n\t"b": c`).
                if had_leading_tab {
                    return Err(tab_indent_error(span));
                }
                let key_col = span.column as i32;
                self.roll_indent(key_col, span, TokenKind::BlockMappingStart)?;
            }
            self.tokens
                .push_back(Token::new(TokenKind::Key { explicit: false }, span));
            let mut scalar = Token::new(TokenKind::Scalar(value, style), span);
            scalar.end_offset = content_end;
            self.tokens.push_back(scalar);
            let val_span = self.reader.span();
            if self.flow_level == 0 {
                self.value_indicator_line = val_span.line;
                self.block_node_pending = true;
            }
            self.reader.advance(); // skip ':'
            if !self.reader.is_eof() && self.reader.peek() == ' ' {
                self.reader.advance();
            }
            self.tokens
                .push_back(Token::new(TokenKind::Value, val_span));
            self.flow.need_sep = false;
            return Ok(());
        }

        self.check_no_block_trailing("quoted scalar")?;
        let mut scalar = Token::new(TokenKind::Scalar(value, style), span);
        scalar.end_offset = content_end;
        self.tokens.push_back(scalar);
        if self.flow_level > 0 {
            self.flow.finish_json_node(span.line);
        } else if self.node_unindented {
            return Err(unkeyed_value_error(span));
        }
        Ok(())
    }

    fn fetch_block_scalar(&mut self, literal: bool) -> Result<(), ScanError> {
        let span = self.reader.span();
        let value = scalar::scan_block(&mut self.reader, literal, self.current_indent)?;
        let style = if literal {
            ScalarStyle::Literal
        } else {
            ScalarStyle::Folded
        };
        self.simple_key_allowed = true;
        // A block scalar is a complete node and can never be an implicit key (a
        // key must fit on one line). A property (tag or anchor) before it noted a
        // speculative simple key at its own token; the block scalar consumes all
        // of its lines in one go, so the per-line clearing in `scan_to_next_token`
        // never runs to retract that note. Clear it here, or the stale entry
        // suppresses the next line's key detection (`- !t |-\n  x\n- !t k: v`).
        self.drop_simple_key()?;
        // Record the block's source extent so the round-trip path can replay it
        // verbatim (folding a `>` block discards the original line breaks).
        let mut token = Token::new(TokenKind::Scalar(value, style), span);
        token.end_offset = self.reader.span().offset;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_plain_scalar(&mut self) -> Result<(), ScanError> {
        let was_simple_key_allowed = self.simple_key_allowed;
        let behind_key_properties = std::mem::take(&mut self.flow.key_properties);
        let start_line = self.reader.line();
        let span = self.reader.span();
        // Captured before scanning: whether a tab preceded this scalar. It only
        // matters if the scalar turns out to be a mapping key (a tab cannot
        // indent the mapping); a plain scalar value after a tab is fine.
        let had_leading_tab = self.tab_before_token;
        let flow = (self.flow_level > 0).then_some(scalar::FlowLines {
            block_indent: self.flow.block_indent,
            strict_indent: !self.lenient_flow_indent,
        });
        let (value, content_end) = scalar::scan_plain(
            &mut self.reader,
            self.flow_level > 0,
            self.current_indent,
            flow,
        )?;

        // scan_plain may consume line breaks. If we crossed a line boundary
        // in block context, a new simple key is allowed on the next line.
        self.simple_key_allowed = self.flow_level == 0 && self.reader.line() > start_line;

        // scan_plain can swallow the line break while folding/checking the next
        // line, bypassing the newline handler in scan_to_next_token. A pending
        // simple key from a now-past line can no longer complete, so drop it
        // here (`k:\n  !!str bar\n&a z: v`).
        if self.flow_level == 0
            && self
                .simple_key
                .is_some_and(|key| key.span.line != self.reader.line())
        {
            self.drop_simple_key()?;
        }

        // An explicit `?` flow key already emitted its `Key` marker; this scalar
        // is that key's content, not a fresh implicit key, so do not re-key it.
        let explicit_key_pending = self.flow_level > 0 && self.flow.explicit_key;
        if was_simple_key_allowed
            && !explicit_key_pending
            && !self.reader.is_eof()
            && self.reader.peek() == ':'
        {
            let next = self.reader.peek_next();
            // A `:` on a later line that is less indented than this scalar is
            // the value indicator of an enclosing construct (e.g. an explicit
            // `?` key whose block content ends with this scalar), not this
            // scalar's own key indicator. Leave it to the outer level rather
            // than reading the scalar as a multi-line implicit key.
            let shallow_colon = self.flow_level == 0
                && self.reader.line() > start_line
                && (self.reader.column() as i32) < span.column as i32;
            if !shallow_colon
                && (next.is_none_or(is_whitespace_or_break)
                    || (self.flow_level > 0 && next.is_some_and(is_flow_indicator)))
            {
                if self.flow_level == 0 && self.reader.line() > start_line {
                    return Err(ScanError::new(
                        "an implicit mapping key cannot span multiple lines",
                        span,
                    ));
                }
                self.check_inline_key_length(span)?;
                // Inside a flow sequence, a single-pair key and its `:` must
                // share a line (`[ key\n : value ]` is invalid); a flow mapping
                // allows the `:` on a following line.
                if self.flow_level > 0
                    && !self.flow.explicit_key
                    && self.flow.innermost() == Some(FlowKind::Sequence)
                    && self.reader.line() != start_line
                {
                    return Err(ScanError::new(
                        "the implicit key of a flow sequence pair must be on one line",
                        span,
                    ));
                }
                if self.flow_level == 0 {
                    // A tab cannot indent the mapping this key opens, so a key
                    // reached past a leading tab (`foo:\n \tbar: 1`) is invalid,
                    // unlike the same scalar used as a plain value (`foo:\n \tbar`).
                    if had_leading_tab {
                        return Err(tab_indent_error(span));
                    }
                    let key_col = span.column as i32;
                    self.roll_indent(key_col, span, TokenKind::BlockMappingStart)?;
                }
                self.tokens
                    .push_back(Token::new(TokenKind::Key { explicit: false }, span));
                let mut scalar = Token::new(TokenKind::Scalar(value, ScalarStyle::Plain), span);
                scalar.end_offset = content_end;
                self.tokens.push_back(scalar);
                let val_span = self.reader.span();
                if self.flow_level == 0 {
                    self.value_indicator_line = val_span.line;
                    self.block_node_pending = true;
                }
                self.reader.advance(); // skip ':'
                if !self.reader.is_eof() && self.reader.peek() == ' ' {
                    self.reader.advance();
                }
                self.tokens
                    .push_back(Token::new(TokenKind::Value, val_span));
                // The `:` just emitted introduces a value; no separator owed.
                self.flow.need_sep = false;
                return Ok(());
            }
        }

        // In a flow collection, a plain value that folds across a line break and
        // then meets a `:` was really a new mapping key with no separating comma
        // before it (`{ foo: 1\n bar: 2 }`). An explicit `?` key is exempt: its
        // multi-line content legitimately precedes the `:` value indicator.
        // So is a key behind its anchor or tag (`{&a long\n key: v}`): the `:`
        // pairs it as any node in front of it, and a flow sequence refuses
        // the line break there.
        if self.flow_level > 0
            && !explicit_key_pending
            && !behind_key_properties
            && self.reader.line() > start_line
            && !self.reader.is_eof()
            && self.reader.peek() == ':'
            && self
                .reader
                .peek_next()
                .is_none_or(|c| is_whitespace_or_break(c) || is_flow_indicator(c))
        {
            return Err(ScanError::new(
                "missing ',' between flow collection entries",
                span,
            ));
        }

        let mut scalar = Token::new(TokenKind::Scalar(value, ScalarStyle::Plain), span);
        scalar.end_offset = content_end;
        self.tokens.push_back(scalar);
        // A completed plain value owes a separator before the next flow node.
        if self.flow_level > 0 {
            self.flow.finish_node(span.line);
        } else if self.node_unindented {
            return Err(unkeyed_value_error(span));
        }
        Ok(())
    }
}

/// Style of a YAML scalar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarStyle {
    Plain,
    SingleQuoted,
    DoubleQuoted,
    Literal,
    Folded,
}

impl ScalarStyle {
    /// A stable, lowercase name for the style, used wherever the style is exposed
    /// to Python (the round-trip `YAMLRocksNode.style` and the annotated `__style__`). The
    /// two block styles are `"literal"` (`|`) and `"folded"` (`>`).
    pub fn name(self) -> &'static str {
        match self {
            ScalarStyle::Plain => "plain",
            ScalarStyle::SingleQuoted => "single",
            ScalarStyle::DoubleQuoted => "double",
            ScalarStyle::Literal => "literal",
            ScalarStyle::Folded => "folded",
        }
    }
}

/// Error during scanning.
#[derive(Debug, Clone)]
pub struct ScanError {
    pub kind: ScanErrorKind,
    pub message: String,
    pub span: Span,
}

/// Whether the input is at fault for a [`ScanError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanErrorKind {
    /// Malformed YAML.
    Syntax,
    /// There was no memory left to read the input. Has no message or position.
    OutOfMemory,
}

impl ScanError {
    pub fn new(message: impl Into<String>, span: Span) -> Self {
        Self {
            kind: ScanErrorKind::Syntax,
            message: message.into(),
            span,
        }
    }
}

impl From<OutOfMemory> for ScanError {
    fn from(_: OutOfMemory) -> Self {
        Self {
            kind: ScanErrorKind::OutOfMemory,
            // Allocates nothing.
            message: String::new(),
            span: Span::default(),
        }
    }
}

impl std::fmt::Display for ScanError {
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

impl std::error::Error for ScanError {}

/// Build the error for a reserved indicator (`@` or `` ` ``) found where a plain
/// scalar would start. The YAML spec reserves these two characters; a value that
/// needs to begin with one must be quoted.
fn reserved_indicator_error(ch: char, span: Span) -> ScanError {
    ScanError::new(
        format!("'{ch}' is a reserved indicator and cannot start a plain scalar"),
        span,
    )
}

/// Build the error for a `|` or `>` found where a node of a flow collection
/// would start. They open a block scalar, which a flow collection cannot hold,
/// and the YAML spec lets no indicator start a plain scalar: a text that
/// begins with one must be quoted.
fn block_indicator_in_flow_error(ch: char, span: Span) -> ScanError {
    ScanError::new(
        format!("'{ch}' cannot start a plain scalar in a flow collection; quote the text"),
        span,
    )
}

/// The error for a tab where a block collection node expects indentation. YAML
/// indents with spaces only, so a `-` entry or a mapping key reached past a tab
/// is invalid (a tab before a plain or flow scalar is valid separation, though).
fn tab_indent_error(span: Span) -> ScanError {
    ScanError::new("a tab cannot be used for indentation", span)
}

/// The error for an implicit key longer than [`MAX_IMPLICIT_KEY_CHARS`],
/// reported where the key starts. The explicit `? key` form has no limit, so
/// the message points there.
fn overlong_key_error(span: Span) -> ScanError {
    ScanError::new(
        format!(
            "an implicit mapping key cannot be longer than {MAX_IMPLICIT_KEY_CHARS} characters \
             (write a longer key as an explicit '? ' key)"
        ),
        span,
    )
}

/// A value that is neither indented past its mapping key nor a key itself.
/// The usual cause is a forgotten `:`, so the message points there as well.
fn unkeyed_value_error(span: Span) -> ScanError {
    ScanError::new(
        "a value must be indented past its mapping key (a key needs a ':' on the same line)",
        span,
    )
}

/// A node property that is neither indented past its mapping key nor the
/// start of the next key on its line, so it belongs to no node.
fn unkeyed_property_error(span: Span) -> ScanError {
    ScanError::new(
        "a node property must be indented past its mapping key",
        span,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reread_quoted_scalar_takes_one_whole_quoted_scalar() {
        let reread = |source| reread_quoted_scalar(source).unwrap();
        assert_eq!(reread(r#""\x41b""#).as_deref(), Some("Ab"));
        assert_eq!(reread("'it''s\n\nb'").as_deref(), Some("it's\nb"));
        assert_eq!(reread("\"a\nb\"").as_deref(), Some("a b"));

        for not_one in ["", "a", "\"a", "'a' ", "\"a\": 'b'", r#""\q""#] {
            assert_eq!(reread(not_one), None, "{not_one:?}");
        }
    }

    /// Scan `input` to the end, returning the first error.
    fn scan(input: &str) -> Result<(), ScanError> {
        let mut scanner = Scanner::new(input);
        while !matches!(scanner.next_token()?.kind, TokenKind::StreamEnd) {}
        Ok(())
    }

    /// Where `input` is rejected for an overlong key: zero-based line and
    /// column.
    fn overlong_at(input: &str) -> (u32, u32) {
        let error = scan(input).expect_err("the key is too long");
        assert_eq!(
            error.message,
            "an implicit mapping key cannot be longer than 1024 characters \
             (write a longer key as an explicit '? ' key)"
        );
        (error.span.line, error.span.column)
    }

    /// Implicit keys of `length` characters, counted up to the `:`, one per
    /// way a key reaches its `:` in the scanner, each with the zero-based
    /// column the key starts at.
    fn keys(length: usize) -> Vec<(String, u32)> {
        let k = |n: usize| "k".repeat(n);
        vec![
            (format!("{}: v\n", k(length)), 0),
            (format!("{} : v\n", k(length - 1)), 0),
            (format!("\"{}\": v\n", k(length - 2)), 0),
            (format!("&a {}: v\n", k(length - 3)), 0),
            (format!("[{}]: v\n", k(length - 2)), 0),
            (format!("{}: v\n", "é".repeat(length)), 0),
            (format!("{{{}: v}}\n", k(length)), 1),
            (format!("[{}: v]\n", k(length)), 1),
            (format!("{{&a {}: v}}\n", k(length - 3)), 1),
            (format!("{{[{}]: v}}\n", k(length - 2)), 1),
        ]
    }

    #[test]
    fn an_implicit_key_of_1024_characters_scans() {
        for (input, _) in keys(MAX_IMPLICIT_KEY_CHARS) {
            assert!(scan(&input).is_ok(), "{input:.40}");
        }
    }

    #[test]
    fn an_implicit_key_of_1025_characters_is_rejected_where_it_starts() {
        for (input, column) in keys(MAX_IMPLICIT_KEY_CHARS + 1) {
            assert_eq!(overlong_at(&input), (0, column), "{input:.40}");
        }
    }

    #[test]
    fn a_nested_key_is_measured_from_its_own_start() {
        let input = format!("top:\n  - {}: v\n", "k".repeat(1025));
        assert_eq!(overlong_at(&input), (1, 4));
    }

    #[test]
    fn an_explicit_key_has_no_limit() {
        let key = "k".repeat(5000);
        for input in [
            format!("? {key}\n: v\n"),
            format!("? &a [{key}]\n: v\n"),
            format!("{{? {key}: v}}\n"),
            format!("[? {key} : v]\n"),
            format!("{{? {{? [{key}] : v}} : v}}\n"),
        ] {
            assert!(scan(&input).is_ok(), "{input:.40}");
        }
    }

    #[test]
    fn an_explicit_key_inside_a_key_does_not_lift_its_limit() {
        // The `?` belongs to an entry of the inner collection. The collection
        // itself is still an implicit key of the outer mapping, and measured.
        let key = "k".repeat(1025);
        for input in [
            format!("{{{{? {key}}}: v}}\n"),
            format!("{{[? {key}]: v}}\n"),
        ] {
            assert_eq!(overlong_at(&input), (0, 1), "{input:.40}");
        }

        // A `?` in front of the collection makes the outer key explicit, and
        // it stays so once the collection closes.
        for input in [
            format!("{{? {{? {key}}}: v}}\n"),
            format!("{{? [{key}]\n : v}}\n"),
        ] {
            assert!(scan(&input).is_ok(), "{input:.40}");
        }
    }

    #[test]
    fn a_long_flow_collection_that_is_no_key_scans() {
        let items = vec!["item"; 2000].join(", ");
        for input in [
            format!("[{items}]\n"),
            format!("k: [{items}]\n"),
            format!("&a {{a: [{items}]}}\n"),
        ] {
            assert!(scan(&input).is_ok(), "{input:.40}");
        }
    }

    #[test]
    fn tokens_stream_out_once_a_possible_key_is_too_long() {
        // A top-level flow collection may be a key until its line ends, so its
        // tokens wait in the queue for a `Key` marker. Past the length limit it
        // can no longer be one, and the queue drains as it goes. Here every
        // character is a token, so at most the limit's worth ever waits.
        let input = format!("[{}]\n", vec!["1"; 100_000].join(","));
        let mut scanner = Scanner::new(&input);
        let mut longest_queue = 0;
        while !matches!(scanner.next_token().unwrap().kind, TokenKind::StreamEnd) {
            longest_queue = longest_queue.max(scanner.tokens.len());
        }
        assert!(
            longest_queue <= MAX_IMPLICIT_KEY_CHARS + 1,
            "{longest_queue}"
        );
    }
}
