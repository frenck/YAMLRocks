//! The old pipeline's reading of an input, written out as the YAML test suite's
//! `test.event` lines, for the differential to hold the pull parser's events
//! against.
//!
//! The old parser's events are the scanner's tokens renamed, so on their own
//! they do not say what the document is: an empty node has no event, an
//! indentless sequence has no start, and a `BlockEnd` closes whatever is
//! open. The fast decoder gives them their meaning. [`render`] walks the
//! events the way the decoder does, one method per decoder function
//! (`decode_stream`, `decode_node`, `decode_mapping`, `decode_sequence`,
//! `decode_sequence_item`, `decode_block_sequence`), and writes a line where
//! the decoder builds a node, an empty node where it falls back to null, and
//! nothing where it drops a node. The `Key` and `Value` markers carry no
//! content, so they leave no line of their own.
//!
//! It only runs on input the decoder accepted, so it leaves every check to
//! the decoder and follows the structure alone. A change to how the decoder
//! walks the events belongs here too, or the differential reports the drift.

use crate::decode::TagHandles;
use crate::parser::validate;
use crate::parser::{Event, EventKind};

use super::differential::{properties_text, scalar_line};

/// The `test.event` lines of `events`, a whole stream from the old parser, as
/// the decoder reads it.
pub(super) fn render(events: &[Event<'_>]) -> Vec<String> {
    let mut renderer = Renderer {
        events,
        pos: 0,
        lines: Vec::new(),
        tag_handles: TagHandles::new(),
    };
    renderer.stream();
    renderer.lines
}

struct Renderer<'events, 'input> {
    events: &'events [Event<'input>],
    pos: usize,
    lines: Vec<String>,
    /// The `%TAG` handles of the current document.
    tag_handles: TagHandles,
}

impl<'events, 'input> Renderer<'events, 'input> {
    fn peek(&self) -> Option<&'events EventKind<'input>> {
        self.events.get(self.pos).map(|event| &event.kind)
    }

    fn next_is_value(&self) -> bool {
        matches!(self.peek(), Some(EventKind::Value))
    }

    fn push(&mut self, line: impl Into<String>) {
        self.lines.push(line.into());
    }

    /// The null the decoder puts where a node is missing.
    fn empty_node(&mut self) {
        self.push("=VAL :");
    }

    /// `decode_stream`.
    fn stream(&mut self) {
        while let Some(kind) = self.peek() {
            match kind {
                EventKind::StreamStart => {
                    self.pos += 1;
                    self.push("+STR");
                }
                EventKind::StreamEnd => {
                    self.pos += 1;
                    self.push("-STR");
                }
                // A `...` with no open document.
                EventKind::DocumentEnd => self.pos += 1,
                EventKind::DocumentStart => {
                    self.pos += 1;
                    self.push("+DOC ---");
                    self.node_or_empty(false);
                    self.document_end();
                }
                EventKind::Directive(_) => {
                    let run = validate::directive_run(self.events, self.pos)
                        .expect("the decoder accepted the directives");
                    self.tag_handles = run.tag_handles;
                    self.pos = run.end;
                }
                _ => {
                    // An implicit document, which only counts once it holds a
                    // node: a bare terminator leaves none.
                    let start = self.pos;
                    let document_line = self.lines.len();
                    self.push("+DOC");
                    if self.node(false) {
                        self.document_end();
                    } else {
                        self.lines.truncate(document_line);
                        self.tag_handles.clear();
                    }

                    if self.pos <= start {
                        self.pos += 1;
                    }
                }
            }
        }
    }

    /// Close a document, explicitly if a `...` follows its root node.
    fn document_end(&mut self) {
        if matches!(self.peek(), Some(EventKind::DocumentEnd)) {
            self.pos += 1;
            self.push("-DOC ...");
        } else {
            self.push("-DOC");
        }
        self.tag_handles.clear();
    }

    /// A node, or the null the decoder unwraps a missing one to.
    fn node_or_empty(&mut self, allow_indentless_seq: bool) {
        if !self.node(allow_indentless_seq) {
            self.empty_node();
        }
    }

    /// `decode_node`: whether there was a node to read. The native stack
    /// grows as it does for the decoder, since nesting goes to the depth cap.
    fn node(&mut self, allow_indentless_seq: bool) -> bool {
        crate::stack::guard(|| self.node_inner(allow_indentless_seq))
    }

    /// `decode_node_inner`.
    fn node_inner(&mut self, allow_indentless_seq: bool) -> bool {
        let mut anchor = None;
        let mut tag = None;
        let kind = loop {
            match self.peek() {
                Some(EventKind::Tag(name)) => tag = Some(name.as_str()),
                Some(EventKind::Anchor(name)) => anchor = Some(name.as_str()),
                Some(kind) => break kind,
                None => return false,
            }
            self.pos += 1;
        };
        let properties = properties_text(anchor, tag, &self.tag_handles);

        // A tag on a node that turns out to be empty makes an empty scalar.
        let is_node = matches!(
            kind,
            EventKind::Scalar(..)
                | EventKind::MappingStart { .. }
                | EventKind::SequenceStart { .. }
                | EventKind::Alias(_)
        ) || (allow_indentless_seq && matches!(kind, EventKind::SequenceEntry));
        if tag.is_some() && !is_node {
            self.push(format!("=VAL{properties} :"));
            return true;
        }

        match kind {
            EventKind::Scalar(value, style) => {
                self.pos += 1;
                self.push(scalar_line(&properties, *style, value));
            }
            EventKind::MappingStart { flow } => {
                self.pos += 1;
                self.push(format!("+MAP{}{properties}", flow_marker(*flow, " {}")));
                self.mapping();
                self.push("-MAP");
            }
            EventKind::SequenceStart { flow } => {
                self.pos += 1;
                self.push(format!("+SEQ{}{properties}", flow_marker(*flow, " []")));
                self.sequence(*flow);
                self.push("-SEQ");
            }
            EventKind::Alias(name) => {
                self.pos += 1;
                self.push(format!("=ALI *{name}"));
            }
            EventKind::SequenceEntry if allow_indentless_seq => {
                self.push(format!("+SEQ{properties}"));
                self.block_sequence();
                self.push("-SEQ");
            }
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
                // An anchor alone still makes a (null) node.
                if anchor.is_none() {
                    return false;
                }
                self.push(format!("=VAL{properties} :"));
            }
            // The decoder skips anything else and reads the node after it,
            // dropping the properties it had read.
            _ => {
                self.pos += 1;
                return self.node(allow_indentless_seq);
            }
        }
        true
    }

    /// `decode_mapping`, after its start.
    fn mapping(&mut self) {
        loop {
            match self.peek() {
                None
                | Some(EventKind::StreamEnd | EventKind::DocumentEnd | EventKind::DocumentStart) => {
                    return;
                }
                Some(EventKind::MappingEnd | EventKind::BlockEnd) => {
                    self.pos += 1;
                    return;
                }
                Some(EventKind::FlowEntry) => self.pos += 1,
                Some(EventKind::Key { explicit }) => {
                    self.pos += 1;
                    self.node_or_empty(*explicit);
                    self.mapping_value();
                }
                Some(_) => {
                    let start = self.pos;
                    self.node_or_empty(false);
                    self.mapping_value();

                    if self.pos <= start {
                        return;
                    }
                }
            }
        }
    }

    /// A mapping value: the node after a `:`, or null without one.
    fn mapping_value(&mut self) {
        if self.next_is_value() {
            self.pos += 1;
            self.node_or_empty(true);
        } else {
            self.empty_node();
        }
    }

    /// `decode_sequence`, after its start.
    fn sequence(&mut self, flow: bool) {
        loop {
            match self.peek() {
                None
                | Some(EventKind::StreamEnd | EventKind::DocumentEnd | EventKind::DocumentStart) => {
                    return;
                }
                Some(EventKind::SequenceEnd | EventKind::BlockEnd | EventKind::MappingEnd) => {
                    self.pos += 1;
                    return;
                }
                Some(EventKind::SequenceEntry | EventKind::FlowEntry) => {
                    self.pos += 1;
                    self.sequence_item(flow);
                }
                Some(_) => {
                    let start = self.pos;
                    if !self.sequence_item(flow) || self.pos <= start {
                        return;
                    }
                }
            }
        }
    }

    /// `decode_sequence_item`: whether there was an item to read. In a flow
    /// sequence, a `:` after the item makes it the key of a single-pair
    /// mapping, which the decoder only learns once it has read the key, so
    /// the mapping's start goes in front of the key's lines then.
    fn sequence_item(&mut self, flow: bool) -> bool {
        if !flow
            && matches!(
                self.peek(),
                Some(
                    EventKind::SequenceEntry
                        | EventKind::SequenceEnd
                        | EventKind::MappingEnd
                        | EventKind::BlockEnd
                )
            )
        {
            self.empty_node();
            return true;
        }

        if flow && matches!(self.peek(), Some(EventKind::Key { .. })) {
            self.pos += 1;
            self.push("+MAP {}");
            self.node_or_empty(false);
            if self.next_is_value() {
                self.pos += 1;
            }
            self.node_or_empty(false);
            self.push("-MAP");
            return true;
        }

        let key_line = self.lines.len();
        if flow && self.next_is_value() {
            self.empty_node();
        } else if !self.node(false) {
            return false;
        }

        if flow && self.next_is_value() {
            self.pos += 1;
            self.lines.insert(key_line, "+MAP {}".to_owned());
            self.node_or_empty(false);
            self.push("-MAP");
        }
        true
    }

    /// `decode_block_sequence`: a sequence at its mapping key's indent, which
    /// has no start or end event of its own.
    fn block_sequence(&mut self) {
        loop {
            match self.peek() {
                Some(EventKind::SequenceEntry) => {
                    self.pos += 1;
                    if matches!(
                        self.peek(),
                        Some(
                            EventKind::SequenceEntry
                                | EventKind::SequenceEnd
                                | EventKind::MappingEnd
                                | EventKind::BlockEnd
                                | EventKind::Key { .. }
                                | EventKind::Value
                        )
                    ) {
                        self.empty_node();
                    } else {
                        // The decoder drops an entry it finds no node for.
                        self.node(false);
                    }
                }
                Some(EventKind::MappingEnd) => {
                    self.pos += 1;
                    return;
                }
                // The `BlockEnd` of the level belongs to the mapping.
                _ => return,
            }
        }
    }
}

fn flow_marker(flow: bool, marker: &str) -> &str {
    if flow {
        marker
    } else {
        ""
    }
}
