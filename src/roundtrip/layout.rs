//! How a document lays out its block collections, for the ones an edit adds.
//!
//! A collection built from a Python value has no columns of its own. Written
//! with fixed ones, it stands out in a file that indents by four, or that puts
//! the dashes of a list a step in under its key. So the emitter writes it the
//! way the document already does: the first nested mapping and the first list
//! under a key, in source order, say how.

use super::ast::{NodeStyle, SourcePlace, YamlNode, YamlNodeKind};

/// A key, and the column of the block mapping it is in.
#[derive(Clone, Copy)]
struct Entry<'a> {
    key: &'a YamlNode,
    column: usize,
}

/// The columns a document's block collections sit at, relative to their key.
/// `None` where the document has no example; the emitter's own default holds
/// there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Layout {
    /// How far a mapping under a key is indented past that key.
    pub step: Option<usize>,
    /// How far the dashes of a list under a key are indented past that key:
    /// zero when they sit in its column.
    pub sequence_offset: Option<usize>,
}

impl Layout {
    /// The layout of the documents `roots`, read from the collections they
    /// were loaded with.
    ///
    /// Those that were deleted count where no other is left: a file whose only
    /// list was moved to another key still indents that list as it did.
    pub fn of(roots: &[YamlNode]) -> Self {
        let mut layout = Self::default();

        // Walked with a stack of its own, as the depth is the input's. Each
        // node comes with the mapping it is a value in, and is learned from as
        // it is reached, so the first example in source order counts.
        let mut pending: Vec<(Option<Entry<'_>>, &YamlNode)> =
            roots.iter().rev().map(|root| (None, root)).collect();
        let mut deleted: Vec<(Option<Entry<'_>>, &YamlNode)> = Vec::new();
        while let Some((entry, node)) = pending.pop().or_else(|| deleted.pop()) {
            if layout.step.is_some() && layout.sequence_offset.is_some() {
                break;
            }
            // A new node, or an included file's, says nothing about this one.
            if node.serial() != 0 || node.source().is_some() || node.style != NodeStyle::Block {
                continue;
            }
            if let Some(entry) = entry {
                layout.learn_from(entry, node);
            }

            let column = node.span.column as usize;
            if let Some(SourcePlace::WithoutEntries { removed, .. }) = node.source_place() {
                deleted.extend(removed.iter().rev().map(|gone| {
                    let entry = gone.key.as_ref().map(|key| Entry { key, column });
                    (entry, &gone.node)
                }));
            }

            match &node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    pending.extend(
                        pairs
                            .iter()
                            .rev()
                            .map(|(key, value)| (Some(Entry { key, column }), value)),
                    );
                }
                YamlNodeKind::Sequence(items) => {
                    pending.extend(items.iter().rev().map(|item| (None, item)));
                }
                _ => {}
            }
        }
        layout
    }

    /// Take what `value`, a loaded block collection in `entry`, shows, if it
    /// is the first of its kind.
    fn learn_from(&mut self, entry: Entry<'_>, value: &YamlNode) {
        if entry.key.explicit_key {
            return;
        }

        // Measured from the mapping rather than the key, which starts past
        // its anchor or tag.
        let indented = (value.span.column as usize).checked_sub(entry.column);
        match &value.kind {
            YamlNodeKind::Mapping(pairs) if !pairs.is_empty() && self.step.is_none() => {
                self.step = indented.filter(|&step| step > 0);
            }
            YamlNodeKind::Sequence(items)
                if !items.is_empty() && self.sequence_offset.is_none() =>
            {
                self.sequence_offset = indented;
            }
            _ => {}
        }
    }
}
