//! The decoder: the [parser](crate::parser)'s events to one [`Value`] tree
//! per document.
//!
//! It reads the events one at a time, with nothing buffered: the grammar and
//! the stream rules are the parser's, and what is left here is building the
//! values. Pairing is implied by the order of the events, so a mapping is a
//! run of key and value nodes up to its end. It is the decoder behind `loads`
//! and `loads_all`, and behind the checks the round-trip and annotated paths
//! run next to the composer, which reads the same parser.
//!
//! # Which error wins
//!
//! A scanner error anywhere in the stream wins over an error the decoder
//! stops at earlier, as it does in the parser (see its module docs), so on
//! the error path the decoder asks the parser for the scanner error further
//! on ([`Parser::later_scan_error`]). A single-document load adds one more
//! rule: a second document that starts before such a scanner error still
//! wins, read with none of the opt-in key checks, the way PyYAML stops at a
//! second document before it reads into it. See [`Decoder::reported_error`].

#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::sync::Arc;

use crate::fallible;
use crate::limits::MAX_NODES;
use crate::parser::{
    expand_tag, node_start, Event, EventKind, NodeProperties, ParseOptions, Parser, TagHandles,
};
use crate::resolver::Schema;
use crate::scanner::{ScalarStyle, ScanErrorKind, Span};
use crate::version::declared_version;

use super::key_signature::{KeySigning, MappingBuilder, Node, SequenceBuilder};
use super::merge::apply_merge_keys;
use super::{
    extra_document, resolve_scalar, tagged_empty_node, too_many_nodes, unknown_alias,
    yaml_11_warning, Anchors, DecodeError, DecodeErrorKind, HandledTags, KeyRules, LoadWarning,
    Value, WarnOptions,
};

/// Decode YAML input into one value tree per document, with the non-fatal
/// diagnostics `warn` selects (duplicate keys, 1.1-only syntax) for the
/// caller to emit through Python logging. The warning list is empty unless a
/// `warn` field is set.
///
/// With `duplicate_keys_error` set, a mapping holding the same key twice is
/// rejected instead of keeping the last value; with `reject_complex_keys`, so
/// is a collection used as a key. With `single_document` set, a stream holding
/// more than one document is rejected at the start of the second one, the way
/// PyYAML's `safe_load` does, instead of the extra documents being decoded and
/// then silently ignored.
///
/// `schema` is the one the load's options select. A document with a `%YAML`
/// directive of its own reads under the schema that directive picks instead
/// (see [`Schema::for_document`]), and only that document does. The
/// `warn.yaml_1_1` diagnostic follows suit: it covers the documents that read
/// under a 1.1 schema.
///
/// `handled_tags` names the custom tags the caller turns into values of its
/// own. Any other custom tag is transparent: a merge source under one merges
/// as it would untagged, and a key under one repeats its untagged spelling
/// (see [`HandledTags`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_collecting<'input>(
    input: &'input str,
    schema: Schema,
    duplicate_keys_error: bool,
    reject_complex_keys: bool,
    resolve_timestamps: bool,
    single_document: bool,
    warn: WarnOptions,
    handled_tags: HandledTags<'_>,
) -> Result<(Vec<Value<'input>>, Vec<LoadWarning>), DecodeError> {
    let rules = Rules {
        schema,
        keys: KeyRules {
            reading: crate::key_text::Reading {
                schema,
                resolve_timestamps,
            },
            duplicate_keys_error,
            duplicate_keys_warn: warn.duplicate_keys,
            reject_complex_keys,
        },
        resolve_timestamps,
        single_document,
        yaml_11_warn: warn.yaml_1_1,
    };

    let mut decoder = Decoder::new(input, rules, handled_tags);
    match decoder.decode_stream() {
        Ok(mut documents) => {
            // The merge post-pass walks the whole tree; skip it unless a `<<`
            // was seen.
            if decoder.merge_markers > 0 {
                let merged = documents
                    .iter_mut()
                    .try_for_each(|document| apply_merge_keys(document, handled_tags));
                if let Err(error) = merged {
                    documents
                        .into_iter()
                        .for_each(crate::stack::drop_value_tree);
                    return Err(error.into());
                }
            }
            Ok((documents, decoder.warnings))
        }
        Err(error) => Err(decoder.reported_error(input, error)),
    }
}

/// Where the decoder stops reading `input` under the rules of the
/// extra-document check ([`Rules::extra_document_check`]), before a scanner
/// error further on can take its place. A single-document load reports the
/// second document this finds, when the scan fails.
fn extra_document_check(input: &str, schema: Schema) -> Option<DecodeError> {
    let rules = Rules::extra_document_check(schema);
    match Decoder::new(input, rules, HandledTags::None).decode_stream() {
        Err(error) => Some(error),
        // Only the error counts. A document read in full can be as deep as
        // the nesting cap, so it drops without recursing.
        Ok(documents) => {
            documents
                .into_iter()
                .for_each(crate::stack::drop_value_tree);
            None
        }
    }
}

/// What a decode does beyond building the values: the schema scalars resolve
/// under, and the opt-in checks and diagnostics.
#[derive(Clone, Copy)]
struct Rules {
    /// The schema of the document being read. It starts out as the one the
    /// load's options select and changes per document with its `%YAML`
    /// directive; see [`Rules::for_document`].
    schema: Schema,
    keys: KeyRules,
    /// Resolve a plain, untagged timestamp to a date or datetime.
    resolve_timestamps: bool,
    /// Reject a second document in the stream.
    single_document: bool,
    /// Collect a diagnostic for each scalar typed differently in 1.1 and 1.2,
    /// in the documents read under a 1.1 schema.
    yaml_11_warn: bool,
}

impl Rules {
    /// The rules a single-document stream is read with again when the scan
    /// failed: nothing opt-in, only the extra-document check.
    fn extra_document_check(schema: Schema) -> Self {
        Self {
            schema,
            keys: KeyRules::default(),
            resolve_timestamps: false,
            single_document: true,
            yaml_11_warn: false,
        }
    }

    /// These rules for a document that reads under `schema`. Keys compare by
    /// what they read as, so the duplicate-key check moves along with it.
    fn for_document(mut self, schema: Schema) -> Self {
        self.schema = schema;
        self.keys.reading.schema = schema;
        self
    }
}

struct Decoder<'input, 'tags> {
    parser: Parser<'input>,
    rules: Rules,
    /// The schema the load's options select, for a document without a
    /// `%YAML` directive of its own.
    options_schema: Schema,
    /// Each anchor of the current document.
    anchors: Anchors<'input>,
    /// The `%TAG` handles of the current document, to expand tags with.
    tag_handles: TagHandles,
    /// Signs the keys the duplicate-key check compares, as they are decoded.
    signing: KeySigning<'tags, 'input>,
    /// Non-fatal diagnostics, for the caller to log.
    warnings: Vec<LoadWarning>,
    /// How many merge key markers turned up, made from a `<<` or brought in
    /// by an alias, so the merge post-pass has work to do when there are
    /// any, and an anchor can tell whether its node holds one.
    merge_markers: usize,
    /// How many nodes deep the decoder is, to grow the native stack in time.
    depth: usize,
    /// How many nodes alias expansion has added, held to [`MAX_NODES`].
    nodes: usize,
}

impl<'input, 'tags> Decoder<'input, 'tags> {
    fn new(input: &'input str, rules: Rules, handled_tags: HandledTags<'tags>) -> Self {
        Self {
            parser: Parser::new(input).with_options(ParseOptions::for_schema(rules.schema)),
            rules,
            options_schema: rules.schema,
            anchors: Anchors::default(),
            tag_handles: TagHandles::new(),
            signing: KeySigning::new(rules.keys.checks_duplicates(), handled_tags),
            warnings: Vec::new(),
            merge_markers: 0,
            depth: 0,
            nodes: 0,
        }
    }

    /// The error to report for `input`, given `error`, the one this decoder
    /// stopped at.
    ///
    /// A scanner error further on wins (see the module docs). On a
    /// single-document load, a second document that starts before that
    /// scanner error wins over it in turn, found with none of the opt-in
    /// checks: reading `input` again under those rules stops at it, since it
    /// starts before the scanner error.
    fn reported_error(mut self, input: &'input str, error: DecodeError) -> DecodeError {
        // Running out of memory says nothing about the input, and reading the
        // rest of it would take more.
        if matches!(
            error.kind,
            DecodeErrorKind::ExtraDocument | DecodeErrorKind::OutOfMemory
        ) {
            return error;
        }
        let Some(scan_error) = self.parser.later_scan_error() else {
            return error;
        };
        // That too says nothing about the input, so no other error wins over it.
        if scan_error.kind == ScanErrorKind::OutOfMemory {
            return scan_error.into();
        }

        if self.rules.single_document {
            if let Some(error) = extra_document_check(input, self.options_schema) {
                if matches!(
                    error.kind,
                    DecodeErrorKind::ExtraDocument | DecodeErrorKind::OutOfMemory
                ) {
                    return error;
                }
            }
        }
        scan_error.into()
    }

    fn next_event(&mut self) -> Result<Event<'input>, DecodeError> {
        Ok(self.parser.next_event()?)
    }

    fn decode_stream(&mut self) -> Result<Vec<Value<'input>>, DecodeError> {
        let mut documents = Vec::new();
        match self.decode_documents(&mut documents) {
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
    fn decode_documents(&mut self, documents: &mut Vec<Value<'input>>) -> Result<(), DecodeError> {
        loop {
            // A second document is refused where it starts, before anything
            // in it, its directives included, is read.
            if self.rules.single_document && !documents.is_empty() {
                if let Some(span) = self.parser.next_document_start()? {
                    return Err(extra_document(span));
                }
            }

            let event = self.next_event()?;
            match event.kind {
                EventKind::StreamStart => {}
                EventKind::StreamEnd => return Ok(()),
                EventKind::DocumentStart { directives, .. } => {
                    // A `%YAML` directive picks the schema of its own document
                    // only, so each document starts from the options' schema.
                    let version = directives
                        .as_ref()
                        .and_then(|directives| declared_version(&directives.texts));
                    let schema = self.options_schema.for_document(version);
                    self.rules = self.rules.for_document(schema);

                    // The handles are empty here, cleared after the previous
                    // document. Most documents have no directives, and an
                    // empty map is not worth making anew for each one.
                    if let Some(directives) = directives {
                        self.tag_handles = directives.tag_handles;
                    }

                    let root = self.next_event()?;
                    fallible::make_room(documents)?;
                    documents.push(self.decode_node(root)?.value);

                    let end = self.next_event()?;
                    debug_assert!(matches!(end.kind, EventKind::DocumentEnd { .. }));

                    // Anchors and `%TAG` handles do not span documents.
                    self.anchors.clear();
                    self.tag_handles.clear();
                }
                other => unreachable!("a {other:?} event between documents"),
            }
        }
    }

    /// Decode the node `event` starts. Every eighth level grows the native
    /// stack if it runs low: the parser caps the
    /// nesting depth, but a thread with a small stack would overflow before
    /// the cap.
    fn decode_node(&mut self, event: Event<'input>) -> Result<Node<'input>, DecodeError> {
        self.depth += 1;
        let result = if self.depth & 7 == 1 {
            crate::stack::guard(|| self.decode_node_inner(event))
        } else {
            self.decode_node_inner(event)
        };
        self.depth -= 1;
        result
    }

    fn decode_node_inner(&mut self, event: Event<'input>) -> Result<Node<'input>, DecodeError> {
        let span = event.span;
        let merge_markers = self.merge_markers;
        let (mut node, anchor, start) = match event.kind {
            EventKind::Scalar {
                value,
                style,
                properties,
                ..
            } => {
                // The common case first: no anchor, no tag.
                let Some(properties) = properties else {
                    let value = self.scalar(value, style, None, span);
                    return Ok(self.signing.node(value)?);
                };

                let tag = properties
                    .tag
                    .map(|tag| expand_tag(&tag, &self.tag_handles));
                let value = self.scalar(value, style, tag.as_deref(), span);
                (
                    self.signing.node(value)?,
                    properties.anchor,
                    properties.span,
                )
            }

            EventKind::MappingStart {
                properties,
                single_pair,
                ..
            } => {
                let start = properties
                    .as_ref()
                    .map_or(span, |properties| properties.span);
                let (anchor, tag) = self.properties(properties);
                // A single pair (`[a: b]`) can only hold one key, so there is
                // nothing to repeat. Its key is checked where the pair starts.
                let single_pair_key = single_pair.then_some(span);
                let outer = self.signing.start_tagged(tag.as_deref());
                let mapping = self.decode_mapping(single_pair_key);
                self.signing.end_tagged(outer);
                (
                    self.signing.tagged(tag.as_deref(), mapping?)?,
                    anchor,
                    start,
                )
            }

            EventKind::SequenceStart { properties, .. } => {
                let start = properties
                    .as_ref()
                    .map_or(span, |properties| properties.span);
                let (anchor, tag) = self.properties(properties);
                let outer = self.signing.start_tagged(tag.as_deref());
                let sequence = self.decode_sequence();
                self.signing.end_tagged(outer);
                (
                    self.signing.tagged(tag.as_deref(), sequence?)?,
                    anchor,
                    start,
                )
            }

            EventKind::Alias { name, .. } => return self.alias(&name, span),

            other => unreachable!("a {other:?} event where a node starts"),
        };

        if let Value::Tagged(_, tagged) = &mut node.value {
            tagged.start = Some(start);
        }

        // An anchor binds once its node is complete, so a collection cannot
        // hold an alias to itself. The node moves into a shared node, which
        // the tree and the anchor table both hold, so nothing is copied.
        if let Some(anchor) = anchor {
            let has_merge = self.merge_markers != merge_markers;
            let value = std::mem::replace(&mut node.value, Value::Null);
            node.value = self.anchors.bind(anchor, value, has_merge);
        }
        Ok(node)
    }

    /// A node's anchor, and its tag expanded against the document's handles.
    fn properties(&self, properties: NodeProperties) -> (Option<String>, Option<String>) {
        match properties {
            Some(properties) => (
                properties.anchor,
                properties
                    .tag
                    .map(|tag| expand_tag(&tag, &self.tag_handles)),
            ),
            None => (None, None),
        }
    }

    /// Resolve a scalar written in `style` under the expanded `tag`. An empty
    /// plain scalar is an empty node, which the scanner never produces as a
    /// scalar of its own: it is null, or an empty scalar under its tag, and
    /// never warned about.
    fn scalar(
        &mut self,
        text: Cow<'input, str>,
        style: ScalarStyle,
        tag: Option<&str>,
        span: Span,
    ) -> Value<'input> {
        let mut is_merge_key = false;
        if text.is_empty() && style == ScalarStyle::Plain {
            return match tag {
                Some(tag) => {
                    let value = tagged_empty_node(self.rules.schema, tag, &mut is_merge_key);
                    self.merge_markers += usize::from(is_merge_key);
                    value
                }
                None => Value::Null,
            };
        }

        // Only a document read as 1.1 has anything to warn about, so one read
        // as 1.2 skips classifying each scalar a second time.
        if self.rules.yaml_11_warn && self.rules.schema.is_yaml_11() {
            if let Some(warning) = yaml_11_warning(self.rules.schema, &text, style, tag, span) {
                self.warnings.push(warning);
            }
        }
        let value = resolve_scalar(
            self.rules.schema,
            self.rules.resolve_timestamps,
            text,
            style,
            tag,
            &mut is_merge_key,
        );
        self.merge_markers += usize::from(is_merge_key);
        value
    }

    /// The node an alias names, shared. It is charged to the node budget for
    /// every node it expands to, so an alias bomb is refused all the same.
    fn alias(&mut self, name: &str, span: Span) -> Result<Node<'input>, DecodeError> {
        let Some(shared) = self.anchors.get(name) else {
            return Err(unknown_alias(name, span));
        };

        self.nodes = self.nodes.saturating_add(shared.nodes());
        if self.nodes > MAX_NODES {
            return Err(too_many_nodes(span));
        }
        // The shared node's merge key markers count here too, so the anchors
        // around the alias see them.
        self.merge_markers += usize::from(shared.has_merge());
        let value = Value::Shared(Arc::clone(shared));
        Ok(self.signing.node(value)?)
    }

    /// A mapping, up to its end, as a node. `single_pair_key` is where a
    /// flow sequence's single pair starts, for one; a mapping of its own
    /// checks each key where the key starts, at its `?` if it has one.
    fn decode_mapping(
        &mut self,
        single_pair_key: Option<Span>,
    ) -> Result<Node<'input>, DecodeError> {
        let mut mapping = MappingBuilder::new();

        loop {
            let event = self.next_event()?;
            if matches!(event.kind, EventKind::MappingEnd) {
                return Ok(mapping.finish(&mut self.signing)?);
            }

            let key_span = single_pair_key.unwrap_or_else(|| key_start(&event));
            let mut key = match single_pair_key {
                Some(_) => self.decode_node(event)?,
                None => self.decode_key(event)?,
            };
            let value = self.decode_next();
            let mut value = crate::stack::release_on_error(value, [&mut key.value])?;

            // Checked once the value is read, so an error inside the value
            // wins.
            let rules = self.rules.keys;
            rules.reject_complex_key(&mut key.value, &mut value.value, key_span)?;
            match single_pair_key {
                Some(_) => mapping.push_unchecked(key, value)?,
                None => mapping.push_checked(
                    rules,
                    &self.signing,
                    key,
                    value,
                    key_span,
                    &mut self.warnings,
                )?,
            }
        }
    }

    /// Decode a mapping key the duplicate-key check compares, signed for it.
    #[inline]
    fn decode_key(&mut self, event: Event<'input>) -> Result<Node<'input>, DecodeError> {
        let outer = self.signing.start_key();
        let key = self.decode_node(event);
        self.signing.end_key(outer);
        key
    }

    /// Decode the node the next event starts, as one fallible step for a
    /// caller holding a key to release when it fails.
    #[inline]
    fn decode_next(&mut self) -> Result<Node<'input>, DecodeError> {
        let event = self.next_event()?;
        self.decode_node(event)
    }

    /// The items of a sequence, up to its end. A flow collection item that
    /// turns out to be the key of a single pair (`[[a]: b]`) is followed by
    /// a [`EventKind::RetroactivePair`], its value and the pair's end, and
    /// becomes that pair.
    fn decode_sequence(&mut self) -> Result<Node<'input>, DecodeError> {
        let mut sequence = SequenceBuilder::new();
        let mut last_item_start = Span::default();

        loop {
            let event = self.next_event()?;
            match event.kind {
                EventKind::SequenceEnd => return Ok(sequence.finish(&mut self.signing)?),
                EventKind::RetroactivePair => {
                    let mut key = sequence.pop().expect("a retroactive pair follows its key");
                    let value = self.decode_next();
                    let mut value = crate::stack::release_on_error(value, [&mut key.value])?;

                    let end = self.next_event();
                    let end =
                        crate::stack::release_on_error(end, [&mut key.value, &mut value.value])?;
                    debug_assert!(matches!(end.kind, EventKind::MappingEnd));

                    self.rules.keys.reject_complex_key(
                        &mut key.value,
                        &mut value.value,
                        last_item_start,
                    )?;
                    sequence.push(self.signing.single_pair(key, value)?)?;
                }
                _ => {
                    last_item_start = node_start(&event);
                    sequence.push(self.decode_node(event)?)?;
                }
            }
        }
    }
}

/// Where a mapping key starts, for a problem with it: at its `?` when it was
/// written after one, otherwise where the node starts, its properties
/// included.
fn key_start(event: &Event<'_>) -> Span {
    let indicators = match &event.kind {
        EventKind::Scalar { indicators, .. }
        | EventKind::Alias { indicators, .. }
        | EventKind::MappingStart { indicators, .. }
        | EventKind::SequenceStart { indicators, .. } => indicators.as_deref(),
        _ => None,
    };
    indicators
        .and_then(|indicators| indicators.explicit_key)
        .unwrap_or_else(|| node_start(event))
}
