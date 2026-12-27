//! The parser: the second stage of the pipeline, a state machine over the
//! scanner that hands out one well-formed event at a time.
//!
//! Where the [`crate::scanner`] deals in characters and layout, the parser
//! deals in shape, and it owns the grammar: every reader (the fast decoder
//! behind `loads`, the round-trip composer behind every other load path, the
//! upgrade check) reads these events, and none of them checks the grammar
//! again. Its events say what the document is, not how the scanner saw it:
//!
//! - every collection opens and closes (`MappingStart` .. `MappingEnd`), so a
//!   block collection's `BlockEnd` and an indentless sequence's missing start
//!   both turn into an ordinary pair of events;
//! - inside a mapping, keys and values simply alternate, with an empty plain
//!   scalar standing in for an empty node, so there are no `Key` or `Value`
//!   markers;
//! - a node's anchor and tag travel on the node's own event, together with the
//!   position of the first of them, and so do the `?` of an explicit key and,
//!   when asked for, the `-` of a block sequence entry;
//! - a document says whether its `---` and `...` were written, and carries its
//!   directives with the tag handles they define.
//!
//! The stream-level rules ([`rules`]) are checked here, as the grammar reaches
//! them, so a reader built on these events gets them for free. What stays with
//! a reader is what needs its own state: unknown aliases, the alias expansion
//! budget, duplicate and complex keys.
//!
//! # States
//!
//! Each [`State`] is a point in the grammar where the parser waits for the
//! next token: between documents, at a document's root, at an entry of each
//! kind of collection, at a mapping's key or value. Opening a collection
//! pushes the state to return to once it closes, so nesting lives on a heap
//! stack and the parser never recurses per level. One token of lookahead is
//! enough for everything but one shape, see below.
//!
//! # A flow collection as the key of a flow sequence pair
//!
//! In `[[a]: b]` the scanner marks nothing as a key, and the `:` that makes
//! `[a]` a key only shows up after the key has closed. Rather than buffer the
//! key's events, the parser emits them as an item and follows them with a
//! [`EventKind::RetroactivePair`] marker: the item just read is the key of a
//! single-pair mapping, its value and a `MappingEnd` follow. This is the one
//! place where the events are not well-formed on their own. It goes away once
//! the scanner marks such a key itself.
//!
//! # Which error wins
//!
//! The parser stops at the first problem, but it does not always report that
//! one: a scanner error anywhere in the stream wins over a grammar error
//! earlier in it. On any error that did not come from the scanner,
//! [`Parser::prefer_scan_error`] scans the rest of the input and reports the
//! scanner's error instead, if there is one. That is the order a reader that
//! scans the whole stream before parsing any of it reports, so the message and
//! position of an error do not depend on how far the grammar got. It only runs
//! on the error path, so valid input pays nothing for it. The errors of the
//! YAML test suite's invalid cases are pinned in
//! `tests/compliance/yaml_test_suite_errors.txt`.
//!
//! The grammar's own errors are pinned the same way, including the choice
//! between a missing `:` and a block collection used as a key, and the way
//! the nesting depth is counted. A few constructs no YAML allows (a node in a
//! block sequence without its `-`, a second entry in a flow collection
//! without a `,`, a mapping key the scanner left without a mapping) have
//! errors of their own here, and PyYAML rejects them too.

mod rules;
mod tags;
pub(crate) mod test_event;

#[cfg(test)]
mod tests;

pub(crate) use rules::nesting_too_deep;
pub(crate) use tags::{expand_tag, named_tag_handle, tag_directive_handle, TagHandles};

use std::borrow::Cow;

use smallvec::SmallVec;

use crate::display::shown;
use crate::limits::MAX_DEPTH;
use crate::resolver::Schema;
use crate::scanner::{
    Comment, ScalarStyle, ScanError, ScanErrorKind, Scanner, Span, Token, TokenKind,
};

/// How strictly to read the input. The default is spec-strict.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParseOptions {
    /// Accept flow-collection content at or below its block's indentation, as
    /// PyYAML does. See [`Scanner::set_lenient_flow_indent`].
    pub lenient_flow_indent: bool,
}

impl ParseOptions {
    /// The options that go with a scalar schema. PyYAML's schema (selected by
    /// `OPT_PYYAML_COMPAT`) also reads the layouts PyYAML accepts, so one flag
    /// switches the whole PyYAML dialect and every load path agrees on it.
    pub fn for_schema(schema: Schema) -> Self {
        Self {
            lenient_flow_indent: schema == Schema::Yaml11PyYaml,
        }
    }
}

/// The error for a node in a block mapping's key position that has no `:` of
/// its own: a Helm or Jinja directive line (`{{ if .X }}`), a bare flow
/// collection, a block scalar, a property or alias on its own. That is not a
/// mapping entry, and PyYAML rejects it too.
pub(crate) const MISSING_COLON_MESSAGE: &str = "expected ':' after mapping key";

/// The error for a block collection in mapping-key position: a block
/// mapping, or a block sequence under properties of its own
/// (`a: 1\n!t\n  - b`). An implicit key must be a single-line node, so this
/// is mis-indented content (`key:\n  ok: 1\n wrong: 2`), not a real key.
pub(crate) const BLOCK_COLLECTION_KEY_MESSAGE: &str = "a block collection cannot be a mapping key";

/// The error for a bare `-` sequence entry in mapping-key position. It is no
/// key at all: it is a sequence entry indented where it cannot belong to a
/// sequence, such as one dedented below the value it was meant for
/// (`o:\n  k:\n- a`).
pub(crate) const SEQUENCE_ENTRY_KEY_MESSAGE: &str =
    "expected a mapping key, but found a '-' sequence entry";

/// The error for a node in a block sequence that has no `-` of its own
/// (`- "a"\n  "b"`).
pub(crate) const MISSING_DASH_MESSAGE: &str = "a block sequence entry must start with '-'";

/// The error for two entries of a flow collection with no `,` between them
/// that the scanner lets through (`[&a ? b : c]`, `{a: [] ? b: c}`).
pub(crate) const MISSING_COMMA_MESSAGE: &str = "expected ',' or the end of the flow collection";

/// The error for a mapping key where a document's root node should start,
/// which the scanner produces for `&a ? b: c: d`.
pub(crate) const MISPLACED_KEY_MESSAGE: &str = "a mapping key is not allowed here";

/// The anchor and tag of a node, with where the first of them starts. Boxed on
/// the event, since most nodes have neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Properties {
    pub anchor: Option<String>,
    /// The tag exactly as written (`!!str`, `!e!x`, `!<tag:x>`). A named
    /// handle in it is known to be defined by the document's `%TAG`
    /// directives; resolving it to a full tag is up to the reader.
    pub tag: Option<String>,
    /// Where the first property starts, which is where the node starts.
    pub span: Span,
    /// Just past the last property. An empty node stands there: the parser
    /// finds it missing at the next token, which can sit lines further down.
    pub end: Span,
}

/// The properties of a node, if it has any.
pub(crate) type NodeProperties = Option<Box<Properties>>;

/// Where the indicators in front of a node stand: the `?` of a mapping key
/// written after one, and the `-` of a block sequence entry.
///
/// The two never meet on one node. The `-` goes to the entry, which is never a
/// key of its own: an explicit key in an entry (`- ? a`) is a key of the
/// mapping the entry is, and a sequence as an explicit key (`? - a`) puts its
/// `-` on its own entry. They share one box anyway: a second one would grow
/// every event by a pointer, for a field a load never reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Indicators {
    /// Where the `?` stands, when the node is a mapping key written after
    /// one. A reader reports a problem with the key there.
    pub explicit_key: Option<Span>,
    /// Where the `-` stands, when the node is an entry of a block sequence.
    /// Only recorded when asked for ([`Parser::set_record_dashes`]): the
    /// round-trip composer needs it to re-emit the entry as written, a load
    /// does not.
    pub dash: Option<Span>,
}

/// The indicators in front of a node, if it has any. Boxed for the same
/// reason as [`NodeProperties`]: few nodes have one, and every event the
/// parser hands out is moved a few times on its way to the reader, so a
/// smaller event is a cheaper one.
pub(crate) type NodeIndicators = Option<Box<Indicators>>;

/// The directives in front of a document, boxed on its `DocumentStart` since
/// most documents have none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Directives {
    /// The `%TAG` handles the run defines, in scope for this document only.
    pub tag_handles: TagHandles,
    /// Each directive's text as written, after its `%` (`YAML 1.2`,
    /// `TAG !e! tag:example.com,2000:`), in order, for the round-trip
    /// composer to replay.
    pub texts: Vec<String>,
    /// Where the run starts, at its first directive's `%`. The document's
    /// source starts there, not at its `---`.
    pub start: Span,
}

/// What an [`Event`] is.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EventKind<'input> {
    StreamStart,
    StreamEnd,

    /// `explicit` is whether a `---` opened the document.
    DocumentStart {
        explicit: bool,
        directives: Option<Box<Directives>>,
    },
    /// `explicit` is whether a `...` closed the document.
    DocumentEnd {
        explicit: bool,
    },

    /// A mapping. `single_pair` marks the `key: value` entry of a flow
    /// sequence (`[a: b]`), which has no braces of its own. `indicators`,
    /// here and on every node, has where the `?` or the `-` in front of the
    /// node stands, if one does.
    MappingStart {
        properties: NodeProperties,
        flow: bool,
        single_pair: bool,
        indicators: NodeIndicators,
    },
    MappingEnd,

    SequenceStart {
        properties: NodeProperties,
        flow: bool,
        indicators: NodeIndicators,
    },
    SequenceEnd,

    /// A scalar. An empty node, such as a missing mapping value, is an empty
    /// plain scalar positioned where the node would have started.
    Scalar {
        value: Cow<'input, str>,
        style: ScalarStyle,
        properties: NodeProperties,
        indicators: NodeIndicators,
    },

    /// An alias. It never has properties of its own.
    Alias {
        name: String,
        indicators: NodeIndicators,
    },

    /// The flow collection that just closed is the key of a single-pair
    /// mapping in a flow sequence (`[[a]: b]`, `[{a: 1}: b]`). Its value node
    /// and the pair's `MappingEnd` follow. It stands in for the
    /// `MappingStart` that belongs before the key; see the module docs.
    RetroactivePair,
}

/// A parser event and where it came from.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Event<'input> {
    pub kind: EventKind<'input>,
    /// Where the event starts. For a node with properties, that is the node's
    /// own token; [`Properties::span`] has where the properties start.
    pub span: Span,
    /// Byte offset just past the event's source. Equal to `span.offset` for
    /// an event without source of its own (an implicit document boundary, an
    /// empty node, a block collection's end).
    pub end_offset: usize,
}

impl<'input> Event<'input> {
    fn new(kind: EventKind<'input>, span: Span, end_offset: usize) -> Self {
        Self {
            kind,
            span,
            end_offset,
        }
    }

    /// An event with no source of its own, at `span`.
    fn empty(kind: EventKind<'input>, span: Span) -> Self {
        Self::new(kind, span, span.offset)
    }
}

/// A mapping value read after the `:` at `colon`. A value the source leaves
/// out (`key:`, `{a: , b: 1}`) is placed just past its `:`, where it would
/// have started: the parser found it missing at the next token, which can sit
/// lines further down, at the next key or `,`.
fn place_after_colon(mut value: Event<'_>, colon: Span) -> Event<'_> {
    let missing = matches!(
        &value.kind,
        EventKind::Scalar { value: text, properties: None, .. } if text.is_empty()
    ) && value.end_offset == value.span.offset;
    if missing {
        // The `:` is one byte, one column wide.
        value.span = Span::new(
            colon.file_id,
            colon.line,
            colon.column + 1,
            colon.offset + 1,
        );
        value.end_offset = value.span.offset;
    }
    value
}

// Every event is moved a few times on its way to the reader, so its size is
// part of what `loads` costs. Anything rare rides in a box (properties,
// indicators, directives) to keep it here.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Event<'static>>() <= 80);

/// The kind of the next token, without its payload, so a state can branch on
/// it while the token itself stays in the lookahead slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Next {
    StreamStart,
    StreamEnd,
    DocumentStart,
    DocumentEnd,
    Directive,
    BlockMappingStart,
    BlockSequenceStart,
    BlockEnd,
    BlockEntry,
    FlowMappingStart,
    FlowMappingEnd,
    FlowSequenceStart,
    FlowSequenceEnd,
    FlowEntry,
    Key { explicit: bool },
    Value,
    Scalar,
    Anchor,
    Alias,
    Tag,
}

impl Next {
    fn of(kind: &TokenKind<'_>) -> Self {
        match kind {
            TokenKind::StreamStart => Self::StreamStart,
            TokenKind::StreamEnd => Self::StreamEnd,
            TokenKind::DocumentStart => Self::DocumentStart,
            TokenKind::DocumentEnd => Self::DocumentEnd,
            TokenKind::Directive(_) => Self::Directive,
            TokenKind::BlockMappingStart => Self::BlockMappingStart,
            TokenKind::BlockSequenceStart => Self::BlockSequenceStart,
            TokenKind::BlockEnd => Self::BlockEnd,
            TokenKind::BlockEntry => Self::BlockEntry,
            TokenKind::FlowMappingStart => Self::FlowMappingStart,
            TokenKind::FlowMappingEnd => Self::FlowMappingEnd,
            TokenKind::FlowSequenceStart => Self::FlowSequenceStart,
            TokenKind::FlowSequenceEnd => Self::FlowSequenceEnd,
            TokenKind::FlowEntry => Self::FlowEntry,
            TokenKind::Key { explicit } => Self::Key {
                explicit: *explicit,
            },
            TokenKind::Value => Self::Value,
            TokenKind::Scalar(..) => Self::Scalar,
            TokenKind::Anchor(_) => Self::Anchor,
            TokenKind::Alias(_) => Self::Alias,
            TokenKind::Tag(_) => Self::Tag,
        }
    }

    /// Whether the token can start a node in flow context.
    fn starts_flow_node(self) -> bool {
        matches!(
            self,
            Self::Scalar
                | Self::Alias
                | Self::Anchor
                | Self::Tag
                | Self::FlowSequenceStart
                | Self::FlowMappingStart
        )
    }
}

/// What the parser knows about the token it looked at: all a state needs to
/// decide, without the token's payload.
#[derive(Clone, Copy)]
struct Lookahead {
    next: Next,
    span: Span,
}

/// Where the parser is in the grammar, waiting for the next token.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    StreamStart,
    /// Between documents: the next token opens one or ends the stream.
    DocumentStart,
    /// At a document's root node.
    DocumentContent,
    /// After a document's root node.
    DocumentEnd,
    /// At an entry of a block sequence, or its end.
    BlockSequenceEntry,
    /// At an entry of a sequence written at its mapping key's indent
    /// (`key:\n- a`), which has no start or end token of its own.
    IndentlessSequenceEntry,
    /// At a block mapping's next key, or its end.
    BlockMappingKey,
    /// After a block mapping key, at its `:` if it has one.
    BlockMappingValue,
    /// At a flow sequence entry, or its end. `comma_owed` is whether an entry
    /// was just read, so a `,` must come before the next one.
    FlowSequenceEntry {
        comma_owed: bool,
    },
    /// After a flow collection that is an entry of a flow sequence, where a
    /// `:` would make it the key of a single-pair mapping.
    FlowSequenceAfterCollection,
    /// At the key of a single-pair mapping in a flow sequence, after its `?`
    /// or its key marker.
    FlowPairKey,
    /// At the value of a single-pair mapping in a flow sequence.
    FlowPairValue,
    /// After the value of a single-pair mapping in a flow sequence.
    FlowPairEnd,
    /// At the `:` after a flow collection that turned out to be a pair's key.
    RetroactivePairValue,
    /// At a flow mapping's next key, or its end. `comma_owed` is whether an
    /// entry was just read, so a `,` must come before the next one.
    FlowMappingKey {
        comma_owed: bool,
    },
    /// After a flow mapping key, at its `:` if it has one.
    FlowMappingValue,
    /// The stream has ended.
    End,
}

/// The parser. See the module docs.
pub(crate) struct Parser<'input> {
    scanner: Scanner<'input>,
    /// The next token's kind and position, once looked at. The token itself
    /// stays at the front of the scanner's queue until it is taken.
    peeked: Option<Lookahead>,
    /// Whether an error came from the scanner rather than from the grammar.
    scan_failed: bool,
    state: State,
    /// The states to return to as the open collections close, innermost last.
    states: SmallVec<[State; 32]>,
    /// An event already produced, handed out by the next call.
    queued: Option<Event<'input>>,
    /// The indicators in front of the next node: its `?` when it is a key
    /// written after one, its `-` when it is a block sequence entry and
    /// dashes are recorded.
    next_indicators: NodeIndicators,
    /// Whether to record the `-` of each block sequence entry on its node.
    record_dashes: bool,
    /// The `%TAG` handles of the current document.
    tag_handles: TagHandles,
    /// How many collections are open, which is the nesting depth of the next
    /// node: a level per collection, checked as each node starts.
    depth: usize,
}

impl<'input> Parser<'input> {
    /// Create a parser over `input`, with `file_id` 0 (the single-source case).
    pub(crate) fn new(input: &'input str) -> Self {
        Self::with_scanner(Scanner::new(input))
    }

    /// Create a parser whose events carry `file_id` in their spans, so they
    /// stay attributable to their origin file once includes are resolved.
    pub(crate) fn new_with_file_id(input: &'input str, file_id: u32) -> Self {
        Self::with_scanner(Scanner::new_with_file_id(input, file_id))
    }

    fn with_scanner(scanner: Scanner<'input>) -> Self {
        Self {
            scanner,
            peeked: None,
            scan_failed: false,
            state: State::StreamStart,
            states: SmallVec::new(),
            queued: None,
            next_indicators: None,
            record_dashes: false,
            tag_handles: TagHandles::new(),
            depth: 0,
        }
    }

    /// Apply `options` to how the input is read.
    pub(crate) fn with_options(mut self, options: ParseOptions) -> Self {
        self.scanner
            .set_lenient_flow_indent(options.lenient_flow_indent);
        self
    }

    /// Keep the comments the scanner passes, for [`Self::take_comments`].
    /// Off by default: only the round-trip composer reattaches comments.
    pub(crate) fn set_record_comments(&mut self, record: bool) {
        self.scanner.set_record_comments(record);
    }

    /// The comments kept so far, in source order, leaving none behind. Only
    /// what [`Self::set_record_comments`] asked for.
    pub(crate) fn take_comments(&mut self) -> Vec<Comment> {
        self.scanner.take_comments()
    }

    /// Put the `-` of each block sequence entry on the entry's node
    /// ([`Indicators::dash`]). Off by default, since a load has no use for
    /// it and it costs a box per entry; the round-trip composer needs it to
    /// keep where each `-` stands.
    pub(crate) fn set_record_dashes(&mut self, record: bool) {
        self.record_dashes = record;
    }

    /// Whether the input began with a UTF-8 byte order mark (now skipped).
    /// The round-trip composer reads this to restore the mark on re-emission.
    pub(crate) fn had_bom(&self) -> bool {
        self.scanner.had_bom()
    }

    /// The error to report for `error`, one this parser or its caller
    /// raised partway through the stream.
    ///
    /// A scanner error anywhere in the stream wins (see the module docs).
    /// Unless `error` came from the scanner itself, scan the rest of the
    /// input and return its first scanner error, or `error` when there is
    /// none. Leaves the parser at the end of the input; call it once, on the
    /// error path only. Running out of memory says nothing about the input, so
    /// that error stays.
    pub(crate) fn prefer_scan_error(&mut self, error: ScanError) -> ScanError {
        if error.kind == ScanErrorKind::OutOfMemory {
            return error;
        }
        self.later_scan_error().unwrap_or(error)
    }

    /// The scanner error to report instead of an error this parser or its
    /// caller raised partway through the stream, if there is one: the first
    /// scanner error in the rest of the input. `None` when the
    /// error came from the scanner itself, or the rest scans cleanly. Leaves
    /// the parser at the end of the input; call it once, on the error path
    /// only. See [`Self::prefer_scan_error`].
    pub(crate) fn later_scan_error(&mut self) -> Option<ScanError> {
        if self.scan_failed {
            return None;
        }

        self.peeked = None;
        loop {
            match self.scanner.next_token() {
                Err(scan_error) => return Some(scan_error),
                Ok(token) if matches!(token.kind, TokenKind::StreamEnd) => return None,
                Ok(_) => {}
            }
        }
    }

    /// Where the next document starts, when one follows: its `---`, the
    /// first directive in front of it, or the first token of its root node.
    /// Call it between documents only, right after a `DocumentEnd`.
    ///
    /// It checks nothing about the document, its directives included, so a
    /// single-document load can refuse a second document before anything in
    /// it is read, the way PyYAML does. It skips the stray `...` markers the
    /// next event would skip anyway. Any other token, such as the end of the
    /// stream, is no document start: the next event deals with it.
    pub(crate) fn next_document_start(&mut self) -> Result<Option<Span>, ScanError> {
        debug_assert_eq!(self.state, State::DocumentStart, "not between documents");

        loop {
            match self.peek()? {
                Next::DocumentEnd => self.skip(),
                Next::DocumentStart
                | Next::Directive
                | Next::Scalar
                | Next::Alias
                | Next::Anchor
                | Next::Tag
                | Next::BlockMappingStart
                | Next::BlockSequenceStart
                | Next::FlowMappingStart
                | Next::FlowSequenceStart => return Ok(Some(self.peek_span())),
                _ => return Ok(None),
            }
        }
    }

    /// Produce the next event. After the stream's end, keeps producing
    /// `StreamEnd`.
    pub(crate) fn next_event(&mut self) -> Result<Event<'input>, ScanError> {
        // Checked before it is taken: `take` copies the whole slot out first,
        // and the slot is nearly always empty.
        if self.queued.is_some() {
            return Ok(self.queued.take().expect("an event is queued"));
        }

        loop {
            match self.state {
                State::StreamStart => {
                    self.peek()?;
                    let token = self.take();
                    self.state = State::DocumentStart;
                    return Ok(Event::empty(EventKind::StreamStart, token.span));
                }

                State::DocumentStart => {
                    if let Some(event) = self.document_start()? {
                        return Ok(event);
                    }
                }

                // An explicit document may be empty (`---` right before the
                // next marker or the end), which the node path reads as an
                // empty node.
                State::DocumentContent => return self.parse_node(State::DocumentEnd, false),

                State::DocumentEnd => return self.document_end(),

                State::BlockSequenceEntry => return self.block_sequence_entry(),

                State::IndentlessSequenceEntry => return self.indentless_sequence_entry(),

                State::BlockMappingKey => return self.block_mapping_key(),

                State::BlockMappingValue => {
                    if self.peek()? == Next::Value {
                        let colon = self.peek_span();
                        self.skip();
                        let value = self.parse_node(State::BlockMappingKey, true)?;
                        return Ok(place_after_colon(value, colon));
                    }

                    // No `:`, so the value is empty, and the token is the
                    // mapping's next entry or its end.
                    let span = self.peek_span();
                    self.state = State::BlockMappingKey;
                    return Ok(self.empty_scalar(span, None));
                }

                State::FlowSequenceEntry { comma_owed } => {
                    if let Some(event) = self.flow_sequence_entry(comma_owed)? {
                        return Ok(event);
                    }
                }

                State::FlowSequenceAfterCollection => {
                    if self.peek()? == Next::Value {
                        let span = self.peek_span();
                        self.state = State::RetroactivePairValue;
                        return Ok(Event::empty(EventKind::RetroactivePair, span));
                    }

                    self.state = State::FlowSequenceEntry { comma_owed: true };
                }

                State::RetroactivePairValue => {
                    // The `:` the previous state saw.
                    let colon = self.peek_span();
                    self.skip();
                    let value = self.parse_node(State::FlowPairEnd, false)?;
                    return Ok(place_after_colon(value, colon));
                }

                State::FlowPairKey => return self.parse_node(State::FlowPairValue, false),

                State::FlowPairValue => {
                    // A value is read here even without a `:`, so the depth
                    // check runs on the empty value too.
                    if self.peek()? == Next::Value {
                        let colon = self.peek_span();
                        self.skip();
                        let value = self.parse_node(State::FlowPairEnd, false)?;
                        return Ok(place_after_colon(value, colon));
                    }
                    return self.parse_node(State::FlowPairEnd, false);
                }

                State::FlowPairEnd => {
                    let span = self.peek_span_checked()?;
                    self.state = State::FlowSequenceEntry { comma_owed: true };
                    return Ok(Event::empty(EventKind::MappingEnd, span));
                }

                State::FlowMappingKey { comma_owed } => {
                    if let Some(event) = self.flow_mapping_key(comma_owed)? {
                        return Ok(event);
                    }
                }

                State::FlowMappingValue => {
                    if self.peek()? == Next::Value {
                        let colon = self.peek_span();
                        self.skip();
                        let value =
                            self.parse_node(State::FlowMappingKey { comma_owed: true }, true)?;
                        return Ok(place_after_colon(value, colon));
                    }

                    // A key alone (`{a, b}`) has an empty value.
                    let span = self.peek_span();
                    self.state = State::FlowMappingKey { comma_owed: true };
                    return Ok(self.empty_scalar(span, None));
                }

                State::End => {
                    let span = self.peek_span_checked()?;
                    return Ok(Event::empty(EventKind::StreamEnd, span));
                }
            }
        }
    }

    // -- Documents --

    /// Between documents. Returns `None` after skipping a stray `...`.
    fn document_start(&mut self) -> Result<Option<Event<'input>>, ScanError> {
        let span = self.peek_span_checked()?;
        match self.peek()? {
            Next::DocumentEnd => {
                // A `...` with no open document.
                self.skip();
                Ok(None)
            }
            Next::StreamEnd => {
                self.skip();
                self.state = State::End;
                Ok(Some(Event::empty(EventKind::StreamEnd, span)))
            }
            Next::Directive => self.directives().map(Some),
            // A key marker with no mapping start in front of it. The scanner
            // makes one when a node's properties are followed, on their line,
            // by a `?` whose content has a second `:` (`&a ? b: c: d`).
            Next::Key { .. } => Err(ScanError::new(MISPLACED_KEY_MESSAGE, span)),
            Next::DocumentStart => {
                let token = self.take();
                self.open_document();
                Ok(Some(Event::new(
                    EventKind::DocumentStart {
                        explicit: true,
                        directives: None,
                    },
                    span,
                    token.span.offset + 3,
                )))
            }
            _ => {
                // A document without `---`: the token is its root node.
                self.open_document();
                Ok(Some(Event::empty(
                    EventKind::DocumentStart {
                        explicit: false,
                        directives: None,
                    },
                    span,
                )))
            }
        }
    }

    fn open_document(&mut self) {
        self.state = State::DocumentContent;
    }

    /// A run of directives and the `---` that must follow it.
    ///
    /// `%YAML` must name exactly one `major.minor` version and appear at most
    /// once. `%TAG` may define each handle once. Any other (reserved)
    /// directive is ignored, as the spec says. The run must be followed by a
    /// `---`, since a directive applies to the document that marker opens;
    /// that error points at the start of the run. Where a directive may stand
    /// (at the start of the stream or after `...`) is the scanner's rule.
    fn directives(&mut self) -> Result<Event<'input>, ScanError> {
        let run_span = self.peek_span();
        let mut tag_handles = TagHandles::new();
        let mut texts = Vec::new();
        let mut seen_yaml = false;

        while self.peek()? == Next::Directive {
            let token = self.take();
            let TokenKind::Directive(text) = token.kind else {
                unreachable!("peeked a directive")
            };

            if rules::is_yaml_directive(&text, token.span)? {
                if seen_yaml {
                    return Err(ScanError::new("duplicate %YAML directive", token.span));
                }
                seen_yaml = true;
            } else if let Some((handle, prefix)) = tag_directive_handle(&text) {
                if tag_handles.contains_key(&handle) {
                    return Err(ScanError::new(
                        format!("duplicate %TAG directive for handle '{}'", shown(&handle)),
                        token.span,
                    ));
                }
                tag_handles.insert(handle, prefix);
            }
            texts.push(text);
        }

        if self.peek()? != Next::DocumentStart {
            return Err(ScanError::new(
                "directive must be followed by a document start (---)",
                run_span,
            ));
        }

        let token = self.take();
        self.tag_handles.clone_from(&tag_handles);
        self.open_document();
        Ok(Event::new(
            EventKind::DocumentStart {
                explicit: true,
                directives: Some(Box::new(Directives {
                    tag_handles,
                    texts,
                    start: run_span,
                })),
            },
            token.span,
            token.span.offset + 3,
        ))
    }

    /// After a document's root node: only a document marker (`---`, `...`,
    /// or a directive) or the end of the stream may follow. Anything else is
    /// a second root node with no separator.
    fn document_end(&mut self) -> Result<Event<'input>, ScanError> {
        let span = self.peek_span_checked()?;
        let explicit = match self.peek()? {
            Next::DocumentEnd => true,
            Next::DocumentStart | Next::Directive | Next::StreamEnd => false,
            _ => return Err(ScanError::new("trailing content after document", span)),
        };

        let end_offset = if explicit {
            self.skip();
            span.offset + 3
        } else {
            span.offset
        };
        self.tag_handles.clear();
        self.state = State::DocumentStart;
        Ok(Event::new(
            EventKind::DocumentEnd { explicit },
            span,
            end_offset,
        ))
    }

    // -- Block collections --

    fn block_sequence_entry(&mut self) -> Result<Event<'input>, ScanError> {
        let span = self.peek_span_checked()?;
        match self.peek()? {
            Next::BlockEntry => {
                self.skip();
                self.record_dash(span);
                // An entry with nothing after its `-` is empty.
                if matches!(self.peek()?, Next::BlockEntry | Next::BlockEnd) {
                    let span = self.peek_span();
                    return Ok(self.empty_scalar(span, None));
                }

                self.parse_node(State::BlockSequenceEntry, false)
            }
            Next::BlockEnd => {
                self.skip();
                Ok(self.close_collection(EventKind::SequenceEnd, span, span.offset))
            }
            _ => Err(ScanError::new(MISSING_DASH_MESSAGE, span)),
        }
    }

    fn indentless_sequence_entry(&mut self) -> Result<Event<'input>, ScanError> {
        let span = self.peek_span_checked()?;
        if self.peek()? != Next::BlockEntry {
            // Anything but a `-` ends the sequence, and is left for the
            // mapping it shares its indent with.
            return Ok(self.close_collection(EventKind::SequenceEnd, span, span.offset));
        }

        self.skip();
        self.record_dash(span);
        // Nothing after the `-`, or the mapping's next key right after it: an
        // empty entry.
        if matches!(
            self.peek()?,
            Next::BlockEntry | Next::BlockEnd | Next::Key { .. } | Next::Value
        ) {
            let span = self.peek_span();
            return Ok(self.empty_scalar(span, None));
        }

        self.parse_node(State::IndentlessSequenceEntry, false)
    }

    fn block_mapping_key(&mut self) -> Result<Event<'input>, ScanError> {
        let span = self.peek_span_checked()?;
        match self.peek()? {
            Next::Key { explicit } => {
                self.skip();
                self.record_explicit_key(explicit, span);
                // Like a value, an explicit key may be a sequence at the
                // `?`'s own indent (`?\n- a`).
                self.parse_node(State::BlockMappingValue, explicit)
            }
            Next::Value => {
                // An empty key (`: value`). It counts as a node for the
                // depth check, so it goes through the node path, which
                // leaves the `:` alone.
                self.parse_node(State::BlockMappingValue, false)
            }
            Next::BlockEnd => {
                self.skip();
                Ok(self.close_collection(EventKind::MappingEnd, span, span.offset))
            }
            _ => Err(self.unkeyed_block_entry(span)),
        }
    }

    /// The error for a block mapping entry without a key marker, which can
    /// only be a node with no `:` after it. A block collection there has its
    /// own message, at where it starts, and so does a bare `-` sequence entry;
    /// anything else is a missing colon, at where the entry starts. The
    /// node's properties are skipped unchecked, so an undefined tag handle on
    /// them does not win.
    fn unkeyed_block_entry(&mut self, entry_span: Span) -> ScanError {
        // Properties before a block sequence make it a node of its own, a
        // collection in key position. Without them the `-` is only a
        // misplaced sequence entry.
        let mut has_properties = false;
        loop {
            match self.peek() {
                Ok(Next::Anchor | Next::Tag) => {
                    has_properties = true;
                    self.skip();
                }
                Ok(Next::BlockMappingStart) => {
                    return ScanError::new(BLOCK_COLLECTION_KEY_MESSAGE, self.peek_span());
                }
                Ok(Next::BlockSequenceStart) if has_properties => {
                    return ScanError::new(BLOCK_COLLECTION_KEY_MESSAGE, self.peek_span());
                }
                Ok(Next::BlockSequenceStart | Next::BlockEntry) => {
                    return ScanError::new(SEQUENCE_ENTRY_KEY_MESSAGE, self.peek_span());
                }
                Ok(_) => return ScanError::new(MISSING_COLON_MESSAGE, entry_span),
                Err(error) => return error,
            }
        }
    }

    // -- Flow collections --

    /// At a flow sequence entry. Returns `None` after consuming a `,`.
    fn flow_sequence_entry(
        &mut self,
        comma_owed: bool,
    ) -> Result<Option<Event<'input>>, ScanError> {
        let span = self.peek_span_checked()?;
        match self.peek()? {
            Next::FlowSequenceEnd => {
                self.skip();
                Ok(Some(self.close_collection(
                    EventKind::SequenceEnd,
                    span,
                    span.offset + 1,
                )))
            }
            Next::FlowEntry if comma_owed => {
                self.skip();
                self.state = State::FlowSequenceEntry { comma_owed: false };
                Ok(None)
            }
            _ if comma_owed => Err(ScanError::new(MISSING_COMMA_MESSAGE, span)),
            Next::Key { explicit } => {
                self.skip();
                self.record_explicit_key(explicit, span);
                self.state = State::FlowPairKey;
                Ok(Some(single_pair_start(span)))
            }
            Next::Value => {
                // A pair with an empty key (`[: v]`). Unlike the empty key
                // of a block mapping, it does not count for the depth check.
                self.queued = Some(self.empty_scalar(span, None));
                self.state = State::FlowPairValue;
                Ok(Some(single_pair_start(span)))
            }
            next if next.starts_flow_node() => self.flow_sequence_node().map(Some),
            _ => Err(ScanError::new(MISSING_COMMA_MESSAGE, span)),
        }
    }

    /// A flow sequence entry that starts with a node and no key marker. The
    /// scanner marks only a plain or quoted scalar as a key, so whether the
    /// node is a pair's key (`[*a : b]`, `[&x a: b]`, `[[a]: b]`) shows only
    /// in the token after it.
    fn flow_sequence_node(&mut self) -> Result<Event<'input>, ScanError> {
        self.check_depth()?;
        let properties = self.properties()?;
        let span = self.peek_span();

        match self.peek()? {
            Next::Scalar | Next::Alias => {
                let after = State::FlowSequenceEntry { comma_owed: true };
                let node = self.scalar_or_alias(properties, after)?;
                self.after_flow_sequence_node(node)
            }
            Next::FlowSequenceStart | Next::FlowMappingStart => {
                // Whether a `:` follows shows once it closes.
                Ok(self.start_collection(properties, State::FlowSequenceAfterCollection))
            }
            _ => {
                // Only properties, so an empty node (`[&a , b]`, `[&a : b]`).
                let node = self.empty_node(span, properties);
                self.state = State::FlowSequenceEntry { comma_owed: true };
                self.after_flow_sequence_node(node)
            }
        }
    }

    /// Hand out a flow sequence entry just read, or, when a `:` follows it,
    /// the start of the pair it is the key of.
    fn after_flow_sequence_node(
        &mut self,
        node: Event<'input>,
    ) -> Result<Event<'input>, ScanError> {
        if self.peek()? == Next::Value {
            let span = node_start(&node);
            self.queued = Some(node);
            self.state = State::FlowPairValue;
            return Ok(single_pair_start(span));
        }

        Ok(node)
    }

    /// At a flow mapping's key. Returns `None` after consuming a `,`.
    fn flow_mapping_key(&mut self, comma_owed: bool) -> Result<Option<Event<'input>>, ScanError> {
        let span = self.peek_span_checked()?;
        match self.peek()? {
            Next::FlowMappingEnd => {
                self.skip();
                Ok(Some(self.close_collection(
                    EventKind::MappingEnd,
                    span,
                    span.offset + 1,
                )))
            }
            Next::FlowEntry if comma_owed => {
                self.skip();
                self.state = State::FlowMappingKey { comma_owed: false };
                Ok(None)
            }
            _ if comma_owed => Err(ScanError::new(MISSING_COMMA_MESSAGE, span)),
            Next::Key { explicit } => {
                self.skip();
                self.record_explicit_key(explicit, span);
                self.parse_node(State::FlowMappingValue, explicit).map(Some)
            }
            next if next == Next::Value || next.starts_flow_node() => {
                // A key without a marker (`{a, b}`, `{*a : b}`, `{[a]: b}`), or
                // an empty one before its `:`.
                self.parse_node(State::FlowMappingValue, false).map(Some)
            }
            _ => Err(ScanError::new(MISSING_COMMA_MESSAGE, span)),
        }
    }

    // -- Nodes --

    /// Parse a node, then go on in `after`: right away for a scalar, an
    /// alias or an empty node, once it closes for a collection. Most nodes
    /// are scalars, so `after` only goes on the stack for a collection. A
    /// token that cannot start a node leaves an empty node, with whatever
    /// properties came before it, and stays for the enclosing collection.
    /// `indentless` allows a sequence at the parent's own indent, which only a
    /// mapping value and an explicit key may have.
    fn parse_node(&mut self, after: State, indentless: bool) -> Result<Event<'input>, ScanError> {
        self.check_depth()?;

        // The common case first: a scalar without properties.
        if self.peek()? == Next::Scalar {
            return Ok(self.scalar(None, after));
        }

        let properties = self.properties()?;
        let span = self.peek_span();
        match self.peek()? {
            Next::Scalar | Next::Alias => self.scalar_or_alias(properties, after),
            Next::FlowSequenceStart
            | Next::FlowMappingStart
            | Next::BlockSequenceStart
            | Next::BlockMappingStart => Ok(self.start_collection(properties, after)),
            Next::BlockEntry if indentless => {
                // The sequence's first `-` is its first entry, so it stays.
                self.depth += 1;
                self.states.push(after);
                self.state = State::IndentlessSequenceEntry;
                let indicators = self.take_indicators();
                Ok(Event::empty(
                    EventKind::SequenceStart {
                        properties,
                        flow: false,
                        indicators,
                    },
                    span,
                ))
            }
            _ => {
                self.state = after;
                Ok(self.empty_node(span, properties))
            }
        }
    }

    /// The nesting depth cap ([`MAX_DEPTH`]), checked each time a node
    /// starts, before its properties, empty nodes included.
    fn check_depth(&mut self) -> Result<(), ScanError> {
        if self.depth >= MAX_DEPTH {
            let span = self.peek_span_checked()?;
            return Err(rules::nesting_too_deep(span));
        }
        Ok(())
    }

    /// Read the anchor and tag in front of a node. A named tag handle must be
    /// defined by the document, and a node has at most one anchor; a second
    /// tag replaces the first.
    fn properties(&mut self) -> Result<NodeProperties, ScanError> {
        let mut properties: NodeProperties = None;
        loop {
            match self.peek()? {
                Next::Anchor => {
                    let token = self.take();
                    let TokenKind::Anchor(name) = token.kind else {
                        unreachable!("peeked an anchor")
                    };
                    let slot = properties.get_or_insert_with(|| new_properties(token.span));
                    if slot.anchor.is_some() {
                        return Err(rules::two_anchors(token.span));
                    }
                    // The `&` is not part of the name.
                    slot.end = past_text(token.span, "&", &name);
                    slot.anchor = Some(name);
                }
                Next::Tag => {
                    let token = self.take();
                    let TokenKind::Tag(tag) = token.kind else {
                        unreachable!("peeked a tag")
                    };
                    rules::check_tag_handle(&tag, &self.tag_handles, token.span)?;
                    let slot = properties.get_or_insert_with(|| new_properties(token.span));
                    slot.end = past_text(token.span, "", &tag);
                    slot.tag = Some(tag);
                }
                _ => return Ok(properties),
            }
        }
    }

    /// A scalar or an alias, whichever the next token is, then on to `after`.
    fn scalar_or_alias(
        &mut self,
        properties: NodeProperties,
        after: State,
    ) -> Result<Event<'input>, ScanError> {
        if self.peek()? == Next::Scalar {
            return Ok(self.scalar(properties, after));
        }

        let token = self.take();
        if properties.is_some() {
            return Err(rules::alias_with_properties(token.span));
        }
        let TokenKind::Alias(name) = token.kind else {
            unreachable!("peeked an alias")
        };
        self.state = after;
        let indicators = self.take_indicators();
        let end_offset = token.span.offset + 1 + name.len();
        Ok(Event::new(
            EventKind::Alias { name, indicators },
            token.span,
            end_offset,
        ))
    }

    /// The scalar the next token is, then on to `after`.
    fn scalar(&mut self, properties: NodeProperties, after: State) -> Event<'input> {
        let token = self.take();
        let TokenKind::Scalar(value, style) = token.kind else {
            unreachable!("peeked a scalar")
        };
        self.state = after;
        let indicators = self.take_indicators();
        Event::new(
            EventKind::Scalar {
                value,
                style,
                properties,
                indicators,
            },
            token.span,
            token.end_offset,
        )
    }

    /// Open the collection whose start token is next. `after` is the state
    /// to return to once it closes.
    fn start_collection(&mut self, properties: NodeProperties, after: State) -> Event<'input> {
        let token = self.take();
        let indicators = self.take_indicators();
        self.depth += 1;
        self.states.push(after);

        let (kind, state, end_offset) = match token.kind {
            TokenKind::FlowSequenceStart => (
                EventKind::SequenceStart {
                    properties,
                    flow: true,
                    indicators,
                },
                State::FlowSequenceEntry { comma_owed: false },
                token.span.offset + 1,
            ),
            TokenKind::FlowMappingStart => (
                EventKind::MappingStart {
                    properties,
                    flow: true,
                    single_pair: false,
                    indicators,
                },
                State::FlowMappingKey { comma_owed: false },
                token.span.offset + 1,
            ),
            TokenKind::BlockSequenceStart => (
                EventKind::SequenceStart {
                    properties,
                    flow: false,
                    indicators,
                },
                State::BlockSequenceEntry,
                token.span.offset,
            ),
            TokenKind::BlockMappingStart => (
                EventKind::MappingStart {
                    properties,
                    flow: false,
                    single_pair: false,
                    indicators,
                },
                State::BlockMappingKey,
                token.span.offset,
            ),
            other => unreachable!("not a collection start: {other:?}"),
        };

        self.state = state;
        Event::new(kind, token.span, end_offset)
    }

    /// Close the innermost collection with `kind`.
    fn close_collection(
        &mut self,
        kind: EventKind<'input>,
        span: Span,
        end_offset: usize,
    ) -> Event<'input> {
        self.depth -= 1;
        self.pop_state();
        Event::new(kind, span, end_offset)
    }

    /// The empty node found missing at the next token, `next`. It stands right
    /// after its properties, if it has any.
    fn empty_node(&mut self, next: Span, properties: NodeProperties) -> Event<'input> {
        let span = properties
            .as_deref()
            .map_or(next, |properties| properties.end);
        self.empty_scalar(span, properties)
    }

    fn empty_scalar(&mut self, span: Span, properties: NodeProperties) -> Event<'input> {
        let indicators = self.take_indicators();
        Event::empty(
            EventKind::Scalar {
                value: Cow::Borrowed(""),
                style: ScalarStyle::Plain,
                properties,
                indicators,
            },
            span,
        )
    }

    /// Note the `?` at `span` for the next node, when the key marker there
    /// is an explicit one.
    ///
    /// This and [`Self::record_dash`] run for every key and every entry, so
    /// they are kept small enough to inline into their states, where the
    /// usual case is one test: an implicit key, dashes not recorded.
    #[inline]
    fn record_explicit_key(&mut self, explicit: bool, span: Span) {
        if explicit {
            self.next_indicators_mut().explicit_key = Some(span);
        }
    }

    /// Note the `-` at `span` for the next node, which is the entry it
    /// starts, when dashes are recorded.
    #[inline]
    fn record_dash(&mut self, span: Span) {
        if self.record_dashes {
            self.next_indicators_mut().dash = Some(span);
        }
    }

    /// The indicators of the next node, boxed on first use. Kept out of
    /// line, so the allocation does not weigh on the states that call it.
    #[inline(never)]
    fn next_indicators_mut(&mut self) -> &mut Indicators {
        self.next_indicators.get_or_insert_with(Box::default)
    }

    fn take_indicators(&mut self) -> NodeIndicators {
        self.next_indicators.take()
    }

    fn pop_state(&mut self) {
        self.state = self.states.pop().unwrap_or(State::End);
    }

    // -- Tokens --

    /// The kind of the next token, looking at it first if needed.
    ///
    /// Every state asks this, often more than once for the same token, so the
    /// kind is worked out once, when the token is first looked at, and asking
    /// again is a field read.
    #[inline]
    fn peek(&mut self) -> Result<Next, ScanError> {
        match self.peeked {
            Some(lookahead) => Ok(lookahead.next),
            None => self.look_at_next_token(),
        }
    }

    /// Look at the token at the front of the scanner's queue, scanning it
    /// first if needed. It stays in the queue until [`Self::take`].
    fn look_at_next_token(&mut self) -> Result<Next, ScanError> {
        match self.scanner.peek_token() {
            Ok(token) => {
                let lookahead = Lookahead {
                    next: Next::of(&token.kind),
                    span: token.span,
                };
                self.peeked = Some(lookahead);
                Ok(lookahead.next)
            }
            Err(error) => {
                self.scan_failed = true;
                Err(error)
            }
        }
    }

    /// Where the next token starts. Only after [`Self::peek`].
    fn peek_span(&self) -> Span {
        self.peeked.expect("a token was peeked").span
    }

    /// Where the next token starts, reading it first if needed.
    fn peek_span_checked(&mut self) -> Result<Span, ScanError> {
        self.peek()?;
        Ok(self.peek_span())
    }

    /// Take the token [`Self::peek`] looked at.
    fn take(&mut self) -> Token<'input> {
        debug_assert!(self.peeked.is_some(), "a token was peeked");
        self.peeked = None;
        self.scanner.take_token()
    }

    fn skip(&mut self) {
        self.take();
    }
}

fn new_properties(span: Span) -> Box<Properties> {
    Box::new(Properties {
        anchor: None,
        tag: None,
        span,
        end: span,
    })
}

/// Just past `indicator` and `text`, which stand on one line from `start`.
fn past_text(start: Span, indicator: &str, text: &str) -> Span {
    let columns = indicator.len() + text.chars().count();
    Span::new(
        start.file_id,
        start.line,
        start.column + columns as u32,
        start.offset + indicator.len() + text.len(),
    )
}

/// Where a node starts: at its properties, if it has any.
pub(crate) fn node_start(event: &Event<'_>) -> Span {
    let properties = match &event.kind {
        EventKind::Scalar { properties, .. }
        | EventKind::MappingStart { properties, .. }
        | EventKind::SequenceStart { properties, .. } => properties.as_deref(),
        _ => None,
    };
    properties.map_or(event.span, |properties| properties.span)
}

/// The start of a flow sequence's single-pair mapping, at `span`.
fn single_pair_start<'input>(span: Span) -> Event<'input> {
    Event::empty(
        EventKind::MappingStart {
            properties: None,
            flow: true,
            single_pair: true,
            indicators: None,
        },
        span,
    )
}
