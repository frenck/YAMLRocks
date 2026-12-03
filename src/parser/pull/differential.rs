//! The pull parser held against the old pipeline.
//!
//! Nothing here is on a load path. It serves the fuzz target and the tests,
//! which check three things on any input:
//!
//! - The events are well-formed and read back as the YAML test suite writes
//!   them ([`read_events`] renders them in the suite's `test.event` format).
//! - The parser accepts what the fast decoder behind `loads` accepts, and
//!   rejects the rest with the same message at the same position
//!   ([`compare_with_decoder`]).
//! - Where both accept, they read the same events. The old parser's events,
//!   read the way the decoder reads them, are rendered in the same format
//!   ([`super::decoder_events`]), and the two renderings must match line for
//!   line: every node and its place, every scalar's style and text, every
//!   anchor and resolved tag, every alias, and whether each document's
//!   `---` and `...` were written. Explicit key markers and positions are
//!   not part of the format, so they are not compared.
//!
//! The decoder keeps the anchors it has seen, so it also rejects an alias to
//! an anchor that does not exist (yet). That is a reader's rule, not a
//! grammar rule, so [`read_events`] keeps the same table, the way the
//! decoder does, to compare like with like.

use std::collections::HashSet;

use crate::decode::{decode_with, expand_tag, DecodeError, TagHandles};
use crate::parser::{self as old, ParseOptions};
use crate::resolver::Schema;
use crate::scanner::{ScalarStyle, ScanError, Span};

use super::decoder_events;
use super::{
    Event, EventKind, NodeProperties, Parser, MISPLACED_KEY_MESSAGE, MISSING_COMMA_MESSAGE,
    MISSING_DASH_MESSAGE,
};

/// How the pull parser compares with the fast decoder on one input.
#[derive(Debug)]
pub(crate) enum Comparison {
    /// Both accept it, and read it as the same events.
    BothAccept,
    /// Both reject it, with the same message at the same position.
    BothReject,
    /// The parser rejects a construct the decoder lets through (see
    /// [`is_stricter`]), and the decoder accepts the input or rejects it
    /// further on.
    Stricter,
    /// The decoder refused an alias bomb at its node limit. That budget is a
    /// reader's rule this parser has no part in, so there is nothing to
    /// compare.
    NodeLimit,
    /// A difference, described.
    Differ(String),
}

/// Run `input` through the pull parser and through the fast decoder, under
/// `schema` (which decides whether flow collections are read leniently, as
/// PyYAML does), and say how the two compare.
pub(crate) fn compare_with_decoder(input: &str, schema: Schema) -> Comparison {
    let options = ParseOptions::for_schema(schema);
    let parsed = read_events(input, options);
    let decoded = decode_with(input, schema, false, false);

    match (parsed, decoded) {
        (Ok(parsed), Ok(_)) => compare_events(input, options, &parsed),
        (_, Err(error)) if crate::fuzz::is_node_limit_error(&error) => Comparison::NodeLimit,
        (Err(parsed), decoded) if is_stricter(&parsed.message, parsed.span, decoded.as_ref().err()) => {
            Comparison::Stricter
        }
        (Err(parsed), Err(decoded)) => {
            if parsed.message == decoded.message && parsed.span == decoded.span {
                Comparison::BothReject
            } else {
                Comparison::Differ(format!(
                    "both reject, differently\n  input:   {input:?}\n  parser:  {}\n  decoder: {decoded}",
                    describe(&parsed)
                ))
            }
        }
        (Err(parsed), Ok(documents)) => Comparison::Differ(format!(
            "the parser rejects what the decoder accepts\n  input:   {input:?}\n  parser:  {}\n  decoder: {} document(s)",
            describe(&parsed),
            documents.len()
        )),
        (Ok(_), Err(decoded)) => Comparison::Differ(format!(
            "the parser accepts what the decoder rejects\n  input:   {input:?}\n  decoder: {decoded}"
        )),
    }
}

/// Hold the pull parser's events for an input both sides accept against the
/// old parser's events, as the decoder reads them.
pub(super) fn compare_events(input: &str, options: ParseOptions, parsed: &[String]) -> Comparison {
    let old_events = match old::Parser::new(input).with_options(options).parse_all() {
        Ok(events) => events,
        Err(error) => {
            return Comparison::Differ(format!(
                "the decoder accepts what the old parser rejects\n  input:   {input:?}\n  old parser: {}",
                describe(&error)
            ))
        }
    };

    let decoded = decoder_events::render(&old_events);

    let Some(line) =
        (0..parsed.len().max(decoded.len())).find(|&line| parsed.get(line) != decoded.get(line))
    else {
        return Comparison::BothAccept;
    };

    let at = |lines: &[String]| lines.get(line).map_or("(none)", String::as_str).to_owned();
    Comparison::Differ(format!(
        "both accept, reading different events\n  input:   {input:?}\n  event {}:\n    parser:  {}\n    decoder: {}",
        line + 1,
        at(parsed),
        at(&decoded)
    ))
}

/// Whether a pull parser error, `message` at `span`, is one of the errors the
/// decoder does not have, for a construct no YAML allows and the decoder reads
/// past:
///
/// - a node in a block sequence without its `-` (`- "a"\n  "b"`), which the
///   decoder reads as one more item;
/// - a flow entry without its `,` (`[&a ? b : c]`, `{a: [] ? b: c}`), read
///   as one more entry;
/// - a mapping key the scanner left without a mapping, at a document's start
///   (`&a ? b: c: d`), which the decoder skips.
///
/// It counts only when the decoder accepts the input, or rejects it at or
/// past the same spot (it reads on and may trip over something else later),
/// since an earlier decoder error is one the parser should have met first.
///
/// Positions compare by line and column: the scanner gives a mapping start
/// and key marker it inserts after the fact the line and column of the key
/// but the offset of its `:`.
pub(crate) fn is_stricter(message: &str, span: Span, decoded: Option<&DecodeError>) -> bool {
    let stricter = [
        MISSING_DASH_MESSAGE,
        MISSING_COMMA_MESSAGE,
        MISPLACED_KEY_MESSAGE,
    ]
    .contains(&message);
    let position = |span: Span| (span.line, span.column);

    stricter && decoded.is_none_or(|decoded| position(decoded.span) >= position(span))
}

fn describe(error: &ScanError) -> String {
    format!(
        "{} at line {}, column {}",
        error.message,
        error.span.line + 1,
        error.span.column + 1
    )
}

/// Read `input` with the pull parser, checking that its events are
/// well-formed and that every alias names an anchor already seen, and render
/// them in the YAML test suite's `test.event` format, one line per event.
///
/// Any error goes through [`Parser::prefer_scan_error`], so it is the error
/// the old pipeline reports. A malformed event stream is a parser bug and
/// panics.
pub(crate) fn read_events(input: &str, options: ParseOptions) -> Result<Vec<String>, ScanError> {
    let mut parser = Parser::new(input).with_options(options);
    let mut reader = EventReader::new(input.len());

    loop {
        let event = match parser.next_event() {
            Ok(event) => event,
            Err(error) => return Err(parser.prefer_scan_error(error)),
        };
        let is_end = matches!(event.kind, EventKind::StreamEnd);

        if let Err(error) = reader.read(event) {
            return Err(parser.prefer_scan_error(error));
        }
        if is_end {
            return Ok(reader.finish());
        }
    }
}

/// What an open [`Frame`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Stream,
    Document,
    Mapping { single_pair: bool },
    Sequence { flow: bool },
}

/// An open stream, document or collection.
#[derive(Debug)]
struct Frame {
    kind: FrameKind,
    /// How many complete nodes it holds so far.
    nodes: usize,
    /// The anchor of the collection, bound once it closes.
    anchor: Option<String>,
    /// The index of the line that opened it.
    start_line: usize,
}

/// Follows the events, checks their shape, keeps the anchor table, and
/// writes the `test.event` lines.
struct EventReader {
    input_len: usize,
    lines: Vec<String>,
    frames: Vec<Frame>,
    /// The anchors of the current document, as the decoder binds them: once
    /// their node is complete.
    anchors: HashSet<String>,
    /// The `%TAG` handles of the current document.
    tag_handles: TagHandles,
    /// The line where a flow collection that is a flow sequence entry starts,
    /// right after it closes, for a [`EventKind::RetroactivePair`] to insert
    /// its mapping start in front of.
    closed_flow_entry: Option<usize>,
    started: bool,
    ended: bool,
}

impl EventReader {
    fn new(input_len: usize) -> Self {
        Self {
            input_len,
            lines: Vec::new(),
            frames: Vec::new(),
            anchors: HashSet::new(),
            tag_handles: TagHandles::new(),
            closed_flow_entry: None,
            started: false,
            ended: false,
        }
    }

    fn finish(self) -> Vec<String> {
        assert!(
            self.ended && self.frames.is_empty(),
            "the stream did not end"
        );
        self.lines
    }

    fn read(&mut self, event: Event<'_>) -> Result<(), ScanError> {
        assert!(!self.ended, "an event after the stream's end: {event:?}");
        assert!(
            event.span.offset <= event.end_offset && event.end_offset <= self.input_len,
            "an event outside its input: {event:?}"
        );
        let closed_flow_entry = self.closed_flow_entry.take();

        match event.kind {
            EventKind::StreamStart => {
                assert!(!self.started, "a second stream start");
                self.started = true;
                self.open(FrameKind::Stream, None);
                self.lines.push("+STR".to_owned());
            }
            EventKind::StreamEnd => {
                self.close(FrameKind::Stream);
                self.ended = true;
                self.lines.push("-STR".to_owned());
            }

            EventKind::DocumentStart {
                explicit,
                directives,
            } => {
                assert_eq!(self.innermost(), FrameKind::Stream, "a nested document");
                self.tag_handles = directives.map(|d| d.tag_handles).unwrap_or_default();
                self.open(FrameKind::Document, None);
                self.lines
                    .push(if explicit { "+DOC ---" } else { "+DOC" }.to_owned());
            }
            EventKind::DocumentEnd { explicit } => {
                let document = self.close(FrameKind::Document);
                assert_eq!(document.nodes, 1, "a document without exactly one root");
                self.anchors.clear();
                self.tag_handles.clear();
                self.lines
                    .push(if explicit { "-DOC ..." } else { "-DOC" }.to_owned());
            }

            EventKind::MappingStart {
                properties,
                flow,
                single_pair,
                explicit_key,
            } => {
                self.check_node_position(explicit_key.is_some());
                if single_pair {
                    assert_eq!(
                        self.innermost(),
                        FrameKind::Sequence { flow: true },
                        "a single pair outside a flow sequence"
                    );
                    assert!(properties.is_none(), "a single pair with properties");
                }
                let line = format!(
                    "+MAP{}{}",
                    if flow { " {}" } else { "" },
                    self.properties(&properties)
                );
                self.lines.push(line);
                self.open(FrameKind::Mapping { single_pair }, anchor_of(properties));
            }
            EventKind::MappingEnd => {
                let mapping = self.close_collection();
                let FrameKind::Mapping { single_pair } = mapping.kind else {
                    panic!("a mapping end closes a {:?}", mapping.kind);
                };
                assert!(
                    mapping.nodes.is_multiple_of(2),
                    "a mapping with a key and no value"
                );
                assert!(
                    !single_pair || mapping.nodes == 2,
                    "a single pair of {} nodes",
                    mapping.nodes
                );
                self.lines.push("-MAP".to_owned());
                self.complete_node(mapping.anchor);
            }

            EventKind::SequenceStart {
                properties,
                flow,
                explicit_key,
            } => {
                self.check_node_position(explicit_key.is_some());
                let line = format!(
                    "+SEQ{}{}",
                    if flow { " []" } else { "" },
                    self.properties(&properties)
                );
                self.lines.push(line);
                self.open(FrameKind::Sequence { flow }, anchor_of(properties));
            }
            EventKind::SequenceEnd => {
                let sequence = self.close_collection();
                assert!(
                    matches!(sequence.kind, FrameKind::Sequence { .. }),
                    "a sequence end closes a {:?}",
                    sequence.kind
                );
                self.lines.push("-SEQ".to_owned());
                self.complete_node(sequence.anchor);
            }

            EventKind::Scalar {
                value,
                style,
                properties,
                explicit_key,
            } => {
                self.check_node_position(explicit_key.is_some());
                let line = scalar_line(&self.properties(&properties), style, &value);
                self.lines.push(line);
                self.complete_node(anchor_of(properties));
            }

            EventKind::Alias { name, explicit_key } => {
                self.check_node_position(explicit_key.is_some());
                if !self.anchors.contains(&name) {
                    return Err(ScanError::new(
                        format!("unknown alias: *{name}"),
                        event.span,
                    ));
                }
                self.lines.push(format!("=ALI *{name}"));
                self.complete_node(None);
            }

            EventKind::RetroactivePair => {
                let key_line =
                    closed_flow_entry.expect("a retroactive pair after no flow collection entry");
                // The collection just read is the pair's key, not an entry
                // of the sequence.
                self.innermost_frame().nodes -= 1;
                self.lines.insert(key_line, "+MAP {}".to_owned());
                self.open(FrameKind::Mapping { single_pair: true }, None);
                let pair = self.innermost_frame();
                pair.nodes = 1;
                pair.start_line = key_line;
            }
        }
        Ok(())
    }

    /// Open a frame whose start line is the last one written.
    fn open(&mut self, kind: FrameKind, anchor: Option<String>) {
        self.frames.push(Frame {
            kind,
            nodes: 0,
            anchor,
            start_line: self.lines.len().saturating_sub(1),
        });
    }

    fn close(&mut self, kind: FrameKind) -> Frame {
        let frame = self.frames.pop().expect("an end with nothing open");
        assert_eq!(frame.kind, kind, "an end of the wrong kind");
        frame
    }

    /// Close the innermost frame, which must be a collection, remembering
    /// where it started if it is a flow collection in a flow sequence.
    fn close_collection(&mut self) -> Frame {
        let frame = self.frames.pop().expect("an end with nothing open");
        assert!(
            matches!(
                frame.kind,
                FrameKind::Mapping { .. } | FrameKind::Sequence { .. }
            ),
            "a collection end closes a {:?}",
            frame.kind
        );

        if self.innermost() == (FrameKind::Sequence { flow: true }) {
            self.closed_flow_entry = Some(frame.start_line);
        }
        frame
    }

    fn innermost_frame(&mut self) -> &mut Frame {
        self.frames.last_mut().expect("an open stream")
    }

    fn innermost(&self) -> FrameKind {
        self.frames.last().expect("an open stream").kind
    }

    /// A node may only stand in a document or a collection, and only a
    /// mapping key may be marked as written after `?`.
    fn check_node_position(&self, explicit_key: bool) {
        let frame = self.frames.last().expect("a node outside the stream");
        assert_ne!(frame.kind, FrameKind::Stream, "a node outside a document");
        if explicit_key {
            assert!(
                matches!(frame.kind, FrameKind::Mapping { .. }) && frame.nodes.is_multiple_of(2),
                "an explicit key outside a key position"
            );
        }
    }

    /// Count a complete node in its parent and bind its anchor.
    fn complete_node(&mut self, anchor: Option<String>) {
        let parent = self.innermost_frame();
        parent.nodes += 1;
        if parent.kind == FrameKind::Document {
            assert_eq!(parent.nodes, 1, "a document with two roots");
        }

        if let Some(anchor) = anchor {
            self.anchors.insert(anchor);
        }
    }

    /// The ` &anchor <tag>` part of a node's line.
    fn properties(&self, properties: &NodeProperties) -> String {
        let Some(properties) = properties else {
            return String::new();
        };
        assert!(
            properties.anchor.is_some() || properties.tag.is_some(),
            "empty properties"
        );

        properties_text(
            properties.anchor.as_deref(),
            properties.tag.as_deref(),
            &self.tag_handles,
        )
    }
}

/// The ` &anchor <tag>` part of a node's `test.event` line, with the tag
/// resolved against the document's `%TAG` handles.
pub(super) fn properties_text(
    anchor: Option<&str>,
    tag: Option<&str>,
    tag_handles: &TagHandles,
) -> String {
    let mut text = String::new();
    if let Some(anchor) = anchor {
        text.push_str(" &");
        text.push_str(anchor);
    }
    if let Some(tag) = tag {
        let expanded = expand_tag(tag, tag_handles);
        let resolved = expanded
            .strip_prefix("!<")
            .and_then(|inner| inner.strip_suffix('>'))
            .unwrap_or(&expanded);
        text.push_str(" <");
        text.push_str(&percent_decode(resolved));
        text.push('>');
    }
    text
}

/// A scalar's `test.event` line, after its rendered `properties`.
pub(super) fn scalar_line(properties: &str, style: ScalarStyle, value: &str) -> String {
    format!(
        "=VAL{properties} {}{}",
        style_indicator(style),
        escape(value)
    )
}

fn anchor_of(properties: NodeProperties) -> Option<String> {
    properties.and_then(|properties| properties.anchor)
}

fn style_indicator(style: ScalarStyle) -> char {
    match style {
        ScalarStyle::Plain => ':',
        ScalarStyle::SingleQuoted => '\'',
        ScalarStyle::DoubleQuoted => '"',
        ScalarStyle::Literal => '|',
        ScalarStyle::Folded => '>',
    }
}

/// Decode the `%XX` escapes in a resolved tag, as the test suite writes it
/// (`!e!tag%21` is `tag:example.com,2000:app/tag!`). The parser hands out a
/// tag as written; this is part of resolving it, which is the reader's job.
fn percent_decode(tag: &str) -> String {
    let bytes = tag.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        let escape = (bytes[index] == b'%')
            .then(|| tag.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escape {
            Some(byte) => {
                decoded.push(byte);
                index += 3;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Escape a scalar's value the way the test suite's event files do.
fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\0' => escaped.push_str("\\0"),
            '\u{8}' => escaped.push_str("\\b"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            _ => escaped.push(ch),
        }
    }
    escaped
}
