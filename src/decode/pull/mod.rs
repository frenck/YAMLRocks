//! The fast decoder on the pull parser.
//!
//! The old decoder ([`super::decode_collecting`]) reads the old parser's
//! events from a vector holding the whole stream, and carries the grammar the
//! old parser leaves to its readers. This one reads the
//! [pull parser](crate::parser::pull)'s well-formed events one at a time, with
//! nothing buffered: the grammar and the stream rules are the parser's, and
//! what is left here is building the values. Pairing is implied by the order
//! of the events, so a mapping is a run of key and value nodes up to its end.
//!
//! It builds the same values, warnings and errors as the old decoder for every
//! option `loads` passes, which [`compare_with_decoder`] checks. Only the
//! constructs the pull parser rejects and the old decoder reads past differ
//! (see [`crate::parser::pull::is_stricter`]).
//!
//! It is the decoder behind `loads` and `loads_all`. The old decoder stays as
//! the oracle the differential tests and the `decode_differential` fuzz
//! target compare this one against, and for the checks the round-trip and
//! annotated paths run next to the composer, which still reads the old
//! parser. [`decode_collecting`] takes the same arguments as the old one, so
//! switching a caller over is a change of path only.
//!
//! # Errors in the same order as the old pipeline
//!
//! The old pipeline scans the whole stream before decoding any of it, so a
//! scanner error anywhere wins over a decoder error earlier in the stream.
//! Reading as it goes, this decoder stops at the first problem instead, and
//! on the error path asks the parser for the scanner error further on
//! ([`Parser::later_scan_error`]). A single-document load adds one more rule:
//! the old decoder still reports a second document that starts before such a
//! scanner error, read with none of the opt-in key checks. See
//! [`Decoder::reported_error`].

mod differential;

#[cfg(test)]
mod tests;

pub(crate) use differential::{compare_with_decoder, options_at, Comparison, DecodeOptions};

use std::borrow::Cow;

use crate::parser::pull::{node_start, Event, EventKind, NodeProperties, Parser};
use crate::parser::ParseOptions;
use crate::resolver::Schema;
use crate::scanner::{ScalarStyle, Span};

use super::key_signature::{KeySigning, MappingBuilder, Node, SequenceBuilder};
use super::merge::apply_merge_keys;
use super::{
    expand_tag, extra_document, resolve_scalar, tagged_empty_node, too_many_nodes, unknown_alias,
    yaml_11_warning, Anchors, DecodeError, DecodeErrorKind, KeyRules, TagHandles, Value,
    WarnOptions, MAX_NODES,
};

/// Decode YAML input into one value tree per document, with the non-fatal
/// diagnostics `warn` selects, the way [`super::decode_collecting`] does and
/// with the same arguments, but on the pull parser.
pub(crate) fn decode_collecting(
    input: &str,
    schema: Schema,
    duplicate_keys_error: bool,
    reject_complex_keys: bool,
    resolve_timestamps: bool,
    single_document: bool,
    warn: WarnOptions,
) -> Result<(Vec<Value<'_>>, Vec<String>), DecodeError> {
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

    let mut decoder = Decoder::new(input, rules);
    match decoder.decode_stream() {
        Ok(mut documents) => {
            // The merge post-pass walks the whole tree; skip it unless a `<<`
            // was seen.
            if decoder.saw_merge {
                for document in &mut documents {
                    apply_merge_keys(document);
                }
            }
            Ok((documents, decoder.warnings))
        }
        Err(error) => Err(decoder.reported_error(input, error)),
    }
}

/// Where the pull decoder stops reading `input` under the rules of the old
/// decoder's extra-document check ([`Rules::extra_document_check`]), as it stops, before
/// a scanner error further on can take its place. A single-document load
/// reports the second document this finds, when the scan fails.
fn extra_document_check(input: &str, schema: Schema) -> Option<DecodeError> {
    match Decoder::new(input, Rules::extra_document_check(schema)).decode_stream() {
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
    schema: Schema,
    keys: KeyRules,
    /// Resolve a plain, untagged timestamp to a date or datetime.
    resolve_timestamps: bool,
    /// Reject a second document in the stream.
    single_document: bool,
    /// Collect a diagnostic for each scalar typed differently in 1.1 and 1.2.
    yaml_11_warn: bool,
}

impl Rules {
    /// The rules the old decoder reads a single-document stream with when the
    /// scan failed: nothing opt-in, only the extra-document check.
    fn extra_document_check(schema: Schema) -> Self {
        Self {
            schema,
            keys: KeyRules::default(),
            resolve_timestamps: false,
            single_document: true,
            yaml_11_warn: false,
        }
    }
}

struct Decoder<'input> {
    parser: Parser<'input>,
    rules: Rules,
    /// Each anchor of the current document.
    anchors: Anchors<'input>,
    /// The `%TAG` handles of the current document, to expand tags with.
    tag_handles: TagHandles,
    /// Signs the keys the duplicate-key check compares, as they are decoded.
    signing: KeySigning,
    /// Non-fatal diagnostics, for the caller to log.
    warnings: Vec<String>,
    /// Whether a merge key turned up, so the merge post-pass has work to do.
    saw_merge: bool,
    /// How many nodes deep the decoder is, to grow the native stack in time.
    depth: usize,
    /// How many nodes alias expansion has added, held to [`MAX_NODES`].
    nodes: usize,
}

impl<'input> Decoder<'input> {
    fn new(input: &'input str, rules: Rules) -> Self {
        Self {
            parser: Parser::new(input).with_options(ParseOptions::for_schema(rules.schema)),
            rules,
            anchors: Anchors::default(),
            tag_handles: TagHandles::new(),
            signing: KeySigning::new(rules.keys.checks_duplicates()),
            warnings: Vec::new(),
            saw_merge: false,
            depth: 0,
            nodes: 0,
        }
    }

    /// The error the old decoder reports for `input`, given `error`, the one
    /// this decoder stopped at.
    ///
    /// A scanner error further on wins, since the old pipeline scans the whole
    /// stream first. On a single-document load, the old decoder then reads
    /// what scanned cleanly, with none of the opt-in checks, and reports a
    /// second document that starts in it. Reading `input` again under those
    /// rules finds that document the same way, since it starts before the
    /// scanner error.
    fn reported_error(mut self, input: &'input str, error: DecodeError) -> DecodeError {
        if error.kind == DecodeErrorKind::ExtraDocument {
            return error;
        }
        let Some(scan_error) = self.parser.later_scan_error() else {
            return error;
        };

        if self.rules.single_document {
            if let Some(error) = extra_document_check(input, self.rules.schema) {
                if error.kind == DecodeErrorKind::ExtraDocument {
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
                    // The handles are empty here, cleared after the previous
                    // document. Most documents have no directives, and an
                    // empty map is not worth making anew for each one.
                    if let Some(directives) = directives {
                        self.tag_handles = directives.tag_handles;
                    }

                    let root = self.next_event()?;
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
    /// stack if it runs low, as the old decoder does: the parser caps the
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
        let (node, anchor) = match event.kind {
            EventKind::Scalar {
                value,
                style,
                properties,
                ..
            } => {
                // The common case first: no anchor, no tag.
                let Some(properties) = properties else {
                    let value = self.scalar(value, style, None, span);
                    return Ok(self.signing.node(value));
                };

                let tag = properties
                    .tag
                    .map(|tag| expand_tag(&tag, &self.tag_handles));
                let value = self.scalar(value, style, tag.as_deref(), span);
                (self.signing.node(value), properties.anchor)
            }

            EventKind::MappingStart {
                properties,
                single_pair,
                ..
            } => {
                let (anchor, tag) = self.properties(properties);
                // A single pair (`[a: b]`) can only hold one key, so there is
                // nothing to repeat. Its key is checked where the pair starts.
                let single_pair_key = single_pair.then_some(span);
                let mapping = self.decode_mapping(single_pair_key)?;
                (self.signing.tagged(tag.as_deref(), mapping), anchor)
            }

            EventKind::SequenceStart { properties, .. } => {
                let (anchor, tag) = self.properties(properties);
                let sequence = self.decode_sequence()?;
                (self.signing.tagged(tag.as_deref(), sequence), anchor)
            }

            EventKind::Alias { name, .. } => return self.alias(&name, span),

            other => unreachable!("a {other:?} event where a node starts"),
        };

        // An anchor binds once its node is complete, so a collection cannot
        // hold an alias to itself.
        if let Some(anchor) = anchor {
            self.anchors.bind(anchor, &node.value);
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
    /// never warned about, as in the old decoder.
    fn scalar(
        &mut self,
        text: Cow<'input, str>,
        style: ScalarStyle,
        tag: Option<&str>,
        span: Span,
    ) -> Value<'input> {
        if text.is_empty() && style == ScalarStyle::Plain {
            return match tag {
                Some(tag) => tagged_empty_node(self.rules.schema, tag, &mut self.saw_merge),
                None => Value::Null,
            };
        }

        if self.rules.yaml_11_warn {
            if let Some(warning) = yaml_11_warning(self.rules.schema, &text, style, tag, span) {
                self.warnings.push(warning);
            }
        }
        resolve_scalar(
            self.rules.schema,
            self.rules.resolve_timestamps,
            text,
            style,
            tag,
            &mut self.saw_merge,
        )
    }

    /// A copy of the node an alias names, charged to the node budget before
    /// it is made, so an alias bomb is refused without allocating it.
    fn alias(&mut self, name: &str, span: Span) -> Result<Node<'input>, DecodeError> {
        let Some(size) = self.anchors.size(name) else {
            return Err(unknown_alias(name, span));
        };

        self.nodes = self.nodes.saturating_add(size);
        if self.nodes > MAX_NODES {
            return Err(too_many_nodes(span));
        }
        let value = self.anchors.copy(name).expect("anchor present");
        Ok(self.signing.node(value))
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
                return Ok(mapping.finish(&mut self.signing));
            }

            let key_span = single_pair_key.unwrap_or_else(|| key_start(&event));
            let mut key = match single_pair_key {
                Some(_) => self.decode_node(event)?,
                None => self.decode_key(event)?,
            };
            let value = self.decode_next();
            let mut value = crate::stack::release_on_error(value, [&mut key.value])?;

            // Checked once the value is read, as the old decoder does, so an
            // error inside the value wins.
            let rules = self.rules.keys;
            rules.reject_complex_key(&mut key.value, &mut value.value, key_span)?;
            match single_pair_key {
                Some(_) => mapping.push_unchecked(key, value),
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
                EventKind::SequenceEnd => return Ok(sequence.finish(&mut self.signing)),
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
                    sequence.push(self.signing.single_pair(key, value));
                }
                _ => {
                    last_item_start = node_start(&event);
                    sequence.push(self.decode_node(event)?);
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
