//! The round-trip composer as it read the old parser, kept as the oracle the
//! composer on the pull parser is checked against ([`super::differential`]).
//!
//! The old parser renames tokens to events one to one and leaves the grammar
//! to its readers, so this composer carries the grammar itself: it looks for
//! terminators, pairs `Key` and `Value` markers, and runs the shared stream
//! rules ([`crate::parser::validate`]). The tree it builds goes through the
//! same [`ComposeState`] as the composer's, so only the reading of the events
//! is compared. It goes, with the old parser, once nothing compares against
//! them any more.

use crate::decode::{DecodeError, TagHandles};
use crate::parser::validate::{self, MAX_DEPTH};
use crate::parser::{Event, EventKind, ParseOptions, Parser};
use crate::scanner::Span;

use super::super::ast::{NodeStyle, YamlNode, YamlNodeKind};
use super::super::data_rules::DataReading;
use super::{
    collection_style, line_start_of, mark_compact_nested_sequence, mark_dash_pad, ComposeState,
    Composition, PendingEmptyDocument,
};

/// Compose `input` the way the round-trip composer did on the old parser:
/// every event read up front, then composed. Takes what [`super::Composer`]
/// takes.
pub(super) fn compose(
    input: &str,
    file_id: u32,
    options: ParseOptions,
    data: Option<DataReading>,
    keep_empty: bool,
) -> Result<Composition<'_>, DecodeError> {
    let mut parser = Parser::new_with_file_id(input, file_id).with_options(options);
    let (events, comments) = parser.parse_all_with_comments()?;
    let mut composer = OldComposer {
        state: ComposeState::new(input, data),
        pos: 0,
        pending_tag: None,
        pending_anchor: None,
        depth: 0,
    };
    let nodes = composer.compose_stream(&events, keep_empty)?;
    Ok(Composition::new(
        nodes,
        comments,
        composer.state,
        parser.had_bom(),
    ))
}

struct OldComposer<'input> {
    state: ComposeState<'input>,
    pos: usize,
    pending_tag: Option<String>,
    pending_anchor: Option<String>,
    depth: usize,
}

impl OldComposer<'_> {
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
                    self.state
                        .start_document(std::mem::take(&mut pending_tag_handles));
                    let root = self.compose_node(events, false)?;
                    validate::expect_document_boundary(events, self.pos)?;
                    if let Some(mut node) = root {
                        node.explicit_start = true;
                        node.directives = std::mem::take(&mut pending_directives);
                        self.state
                            .attach_empty_run(&mut node, &mut empty_run, document_start);
                        self.state.push_document_start(&documents, document_start);
                        documents.push(node);
                    } else if keep_empty {
                        let mut node = YamlNode::new(YamlNodeKind::Null, marker_span);
                        node.explicit_start = true;
                        node.directives = std::mem::take(&mut pending_directives);
                        self.state.push_document_start(&documents, document_start);
                        documents.push(node);
                    } else {
                        let start =
                            self.state
                                .empty_document_start(&documents, &empty_run, document_start);
                        empty_run.push(PendingEmptyDocument {
                            start,
                            has_directives: !pending_directives.is_empty(),
                            explicit_end: self.pos < events.len()
                                && matches!(events[self.pos].kind, EventKind::DocumentEnd),
                        });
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
                    self.state.start_document(TagHandles::new());
                    if let Some(mut node) = self.compose_node(events, false)? {
                        validate::expect_document_boundary(events, self.pos)?;
                        let line_start = line_start_of(self.state.input, document_start);
                        self.state
                            .attach_empty_run(&mut node, &mut empty_run, line_start);
                        self.state.push_document_start(&documents, document_start);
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

        self.state.finish_stream(&mut documents, &mut empty_run);
        Ok(documents)
    }

    /// Compose one node. `allow_indentless_seq` is set only in a mapping-value
    /// position, where a block sequence may sit at the key's own indent with no
    /// `SequenceStart` of its own (`k:\n- a`). Elsewhere (a sequence entry, a
    /// key, the root) a bare `SequenceEntry` belongs to an enclosing sequence, so
    /// a tagged empty entry (`- !!str` before a sibling `-`) is an empty scalar,
    /// not a nested sequence.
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
        let result = crate::stack::guard(|| self.compose_node_inner(events, allow_indentless_seq));
        self.depth -= 1;
        result
    }

    fn compose_node_inner(
        &mut self,
        events: &[Event],
        allow_indentless_seq: bool,
    ) -> Result<Option<YamlNode>, DecodeError> {
        // Consume annotations
        loop {
            if self.pos >= events.len() {
                return Ok(None);
            }
            match &events[self.pos].kind {
                EventKind::Tag(tag) => {
                    validate::check_tag_handle(
                        tag,
                        &self.state.tag_handles,
                        events[self.pos].span,
                    )?;
                    self.pending_tag = Some(tag.clone());
                    self.pos += 1;
                }
                EventKind::Anchor(name) => {
                    if self.pending_anchor.is_some() {
                        return Err(validate::two_anchors(events[self.pos].span).into());
                    }
                    self.pending_anchor = Some(name.clone());
                    self.pos += 1;
                }
                _ => break,
            }
        }

        let event = &events[self.pos];
        let span = event.span;
        let event_end = event.end_offset;
        let tag = self.pending_tag.take();
        let anchor = self.pending_anchor.take();

        let mut node = match &event.kind {
            EventKind::Scalar(value, style) => {
                self.pos += 1;
                YamlNode::new(YamlNodeKind::Scalar(value.to_string(), *style), span)
            }

            EventKind::MappingStart { flow, .. } => {
                self.pos += 1;
                let pairs = self.compose_mapping(events, *flow)?;
                YamlNode::new(YamlNodeKind::Mapping(pairs), span)
                    .with_style(collection_style(*flow))
            }

            EventKind::SequenceStart { flow, .. } => {
                self.pos += 1;
                let items = self.compose_sequence(events, *flow)?;
                YamlNode::new(YamlNodeKind::Sequence(items), span)
                    .with_style(collection_style(*flow))
            }

            EventKind::Alias(name) => {
                if anchor.is_some() || tag.is_some() {
                    return Err(validate::alias_with_properties(span).into());
                }
                self.state.read_alias(name, span)?;
                self.pos += 1;
                YamlNode::new(YamlNodeKind::Alias(name.clone()), span)
            }

            EventKind::SequenceEntry if allow_indentless_seq => {
                let items = self.compose_block_sequence(events)?;
                YamlNode::new(YamlNodeKind::Sequence(items), span)
            }

            // Terminators: return without consuming so the enclosing collection
            // loop can observe them. A tag or anchor with no following node
            // still yields a null node.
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

        self.state.finish_node(&mut node, anchor, tag, event_end);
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
                    key.explicit_key = explicit;

                    // Only a `:` introduces a value.
                    let val = if self.pos < events.len()
                        && matches!(events[self.pos].kind, EventKind::Value)
                    {
                        self.pos += 1;
                        self.compose_node(events, true)?
                            .unwrap_or_else(|| YamlNode::new(YamlNodeKind::Null, Span::default()))
                    } else {
                        YamlNode::new(YamlNodeKind::Null, Span::default())
                    };
                    self.state.check_key(&key, key_span)?;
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
                    // `:`.
                    if !flow {
                        crate::parser::check_unkeyed_block_entry(events, self.pos)?;
                    }
                    let key = match self.compose_node(events, false)? {
                        Some(node) => node,
                        // An implicit key with no node of its own (`: value`)
                        // sits at the `:` that introduces the pair.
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
                    let val = if has_value {
                        self.compose_node(events, true)?
                            .unwrap_or_else(|| YamlNode::new(YamlNodeKind::Null, Span::default()))
                    } else {
                        YamlNode::new(YamlNodeKind::Null, Span::default())
                    };
                    self.state.check_key(&key, key_span)?;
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
                            self.state.record_detached_dash(&node, dash_span);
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

    /// Compose one sequence element, preserving the flow single-pair mapping
    /// form (`[a: b]` is `[{a: b}]`).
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
            self.state.check_key(&key, pair_span)?;
            return Ok(Some(
                YamlNode::new(YamlNodeKind::Mapping(vec![(key, val)]), pair_span)
                    .with_style(NodeStyle::Flow),
            ));
        }

        // An implicit single-pair mapping with an empty key (`[: v]`).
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

        let key_span = events.get(self.pos).map(|e| e.span).unwrap_or_default();
        let Some(key) = self.compose_node(events, false)? else {
            return Ok(None);
        };
        // An implicit single-pair mapping with no `Key` marker (`[&c c: d]`).
        if flow && self.pos < events.len() && matches!(events[self.pos].kind, EventKind::Value) {
            let pair_span = key.span;
            self.pos += 1;
            let val = self
                .compose_node(events, false)?
                .unwrap_or_else(|| null(pair_span));
            self.state.check_key(&key, key_span)?;
            return Ok(Some(
                YamlNode::new(YamlNodeKind::Mapping(vec![(key, val)]), pair_span)
                    .with_style(NodeStyle::Flow),
            ));
        }
        Ok(Some(key))
    }

    /// Compose the value of a block sequence entry whose `-` was just consumed.
    /// An empty entry (the next event is a sibling `-`, a terminator, or a
    /// sibling mapping key) is a null at the `-`.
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
                        self.state.record_detached_dash(&node, dash_span);
                        items.push(node);
                    }
                }
                // An implicit block sequence shares its parent mapping's
                // indent level, so the `BlockEnd` belongs to that mapping.
                EventKind::MappingEnd => {
                    self.pos += 1;
                    break;
                }
                _ => break,
            }
        }

        Ok(items)
    }
}
