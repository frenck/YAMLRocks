//! The rules the fast decoder applies to a document's data, for the composer.
//!
//! The grammar and the stream rules are the same for both readers, since
//! both read the one [parser](crate::parser). Two more rules belong to the data a document
//! holds rather than to its text, and only the decoder kept them: the budget on
//! how far aliases may expand, and the opt-in rejection of a collection used as
//! a mapping key. A round-trip document keeps an alias as a reference and a
//! complex key as written, so it needs neither. A load that hands the document
//! over as Python data (the annotated path, and an include, secret or env-var
//! load with `OPT_REJECT_COMPLEX_KEYS`) must refuse what `loads` refuses, with
//! the same error at the same position. The composer applies these rules for
//! such a load, at the point its walk reaches the construct, as the decoder
//! does.

use std::collections::HashMap;

use crate::decode::{self, is_custom_tag, DecodeError, MAX_NODES};
use crate::roundtrip::ast::{YamlNode, YamlNodeKind};
use crate::roundtrip::value::is_written_merge_key;
use crate::scanner::Span;

/// The data rules a composed document must follow, beyond its grammar.
///
/// Composing under any `DataRules` holds the document to the decoder's alias
/// expansion budget ([`MAX_NODES`]); the fields add the opt-in rules.
#[derive(Debug, Clone, Copy, Default)]
pub struct DataRules {
    /// Refuse a collection used as a mapping key (`OPT_REJECT_COMPLEX_KEYS`).
    pub reject_complex_keys: bool,
}

/// What a node holds once its aliases are expanded, as the decoder's value
/// tree would have it.
#[derive(Debug, Clone, Copy)]
struct Measure {
    /// The nodes of the decoder's value, aliases expanded. A custom tag wraps
    /// its node in one more.
    nodes: usize,
    /// The collection the value is, when it is one a key may not be: "a
    /// mapping" or "a sequence". A custom tag makes it a tagged value, which
    /// the decoder lets through as a key.
    collection: Option<&'static str>,
}

/// The composer's running account of the data rules over one stream.
#[derive(Debug, Default)]
pub(crate) struct DataReading {
    rules: DataRules,
    /// What each anchor of the current document holds. An alias names the
    /// nearest definition before it, which is the one in here when it is read.
    anchors: HashMap<String, Measure>,
    /// What each alias read so far stood for, by its source offset. A name can
    /// be defined again later in the document, so measuring a node that holds
    /// an alias must use what the alias meant when it was read, not what its
    /// name means now.
    aliases: HashMap<usize, Measure>,
    /// The nodes every alias read so far expands to, over the whole stream.
    /// The decoder charges this one budget for every document, so this does
    /// too.
    expanded: usize,
}

impl DataReading {
    /// A fresh account for one stream, under `rules`.
    pub(crate) fn new(rules: DataRules) -> Self {
        Self {
            rules,
            ..Self::default()
        }
    }

    /// Forget the anchors of the previous document: an alias cannot reach
    /// across a document boundary.
    pub(crate) fn start_document(&mut self) {
        self.anchors.clear();
        self.aliases.clear();
    }

    /// Record `node`, just composed with the anchor `name`, as what that name
    /// now stands for.
    pub(crate) fn define_anchor(&mut self, name: &str, node: &YamlNode) {
        let measure = Measure {
            nodes: self.count_nodes(node),
            collection: self.collection(node),
        };
        self.anchors.insert(name.to_owned(), measure);
    }

    /// Charge the alias `*name` at `span` against the expansion budget. The
    /// composer has already checked that `name` is defined.
    pub(crate) fn read_alias(&mut self, name: &str, span: Span) -> Result<(), DecodeError> {
        let Some(&measure) = self.anchors.get(name) else {
            return Ok(());
        };
        self.aliases.insert(span.offset, measure);

        // Saturating, as the decoder counts: past the budget is past it.
        self.expanded = self.expanded.saturating_add(measure.nodes);
        if self.expanded > MAX_NODES {
            return Err(decode::too_many_nodes(span));
        }
        Ok(())
    }

    /// Refuse `key`, whose mapping entry starts at `span`, when it is a
    /// collection and complex keys are rejected.
    pub(crate) fn check_key(&self, key: &YamlNode, span: Span) -> Result<(), DecodeError> {
        if !self.rules.reject_complex_keys {
            return Ok(());
        }

        match self.collection(key) {
            Some(collection) => Err(decode::complex_key(collection, span)),
            None => Ok(()),
        }
    }

    /// The nodes `node` expands to in the decoder's value tree. Mirrors the
    /// decoder's own count, which walks the value an anchor holds. The tree is
    /// bounded by the nesting cap, but a small thread stack could still run out
    /// at that depth, so each level grows the stack on demand.
    fn count_nodes(&self, node: &YamlNode) -> usize {
        crate::stack::guard(|| {
            // An alias carries no tag of its own; it is what it expanded to
            // when it was read.
            if let YamlNodeKind::Alias(_) = &node.kind {
                return self.alias_measure(node).map_or(1, |measure| measure.nodes);
            }

            let children: usize = match &node.kind {
                YamlNodeKind::Mapping(pairs) => pairs
                    .iter()
                    .map(|(key, value)| self.count_nodes(key) + self.count_nodes(value))
                    .sum(),
                YamlNodeKind::Sequence(items) => {
                    items.iter().map(|item| self.count_nodes(item)).sum()
                }
                _ => 0,
            };
            // A merge marker (a plain `<<`, or a scalar tagged `!!merge`) is a
            // tagged value in the decoder's tree, so it counts as two nodes.
            1 + usize::from(has_custom_tag(node))
                + usize::from(is_written_merge_key(node))
                + children
        })
    }

    /// The collection `node` is as a key, if it is one: the alias case reads
    /// what the alias stood for.
    fn collection(&self, node: &YamlNode) -> Option<&'static str> {
        if has_custom_tag(node) {
            return None;
        }

        match &node.kind {
            YamlNodeKind::Mapping(_) => Some("a mapping"),
            YamlNodeKind::Sequence(_) => Some("a sequence"),
            YamlNodeKind::Alias(_) => self
                .alias_measure(node)
                .and_then(|measure| measure.collection),
            _ => None,
        }
    }

    /// What the alias node `alias` stood for when it was read.
    fn alias_measure(&self, alias: &YamlNode) -> Option<Measure> {
        self.aliases.get(&alias.span.offset).copied()
    }
}

/// Whether the decoder would wrap `node` in a tagged value: its tag, once the
/// document's `%TAG` handles apply, is an application tag.
fn has_custom_tag(node: &YamlNode) -> bool {
    node.resolved_tag().is_some_and(is_custom_tag)
}
