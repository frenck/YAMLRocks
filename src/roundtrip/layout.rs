//! How a document lays out its block collections, for the ones an edit adds.
//!
//! A collection built from a Python value has no columns of its own. Written
//! with fixed ones, it stands out in a file that indents by four, or that puts
//! the dashes of a list a step in under its key. So the emitter writes it the
//! way the document already does: the first nested mapping and the first list
//! under a key, in source order, say how.

use super::ast::{NodeStyle, YamlNode, YamlNodeKind};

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
    pub fn of(roots: &[YamlNode]) -> Self {
        let mut layout = Self::default();

        // Walked with a stack of its own, as the depth is the input's.
        let mut pending: Vec<&YamlNode> = roots.iter().rev().collect();
        while let Some(node) = pending.pop() {
            if layout.step.is_some() && layout.sequence_offset.is_some() {
                break;
            }
            // A new node, or an included file's, says nothing about this one.
            if node.serial != 0 || node.source.is_some() || node.style != NodeStyle::Block {
                continue;
            }

            match &node.kind {
                YamlNodeKind::Mapping(pairs) => {
                    for (key, value) in pairs {
                        layout.learn_from(key, value);
                    }
                    pending.extend(pairs.iter().rev().map(|(_, value)| value));
                }
                YamlNodeKind::Sequence(items) => pending.extend(items.iter().rev()),
                _ => {}
            }
        }
        layout
    }

    /// Take what the entry `key: value` shows, if it is the first of its kind.
    fn learn_from(&mut self, key: &YamlNode, value: &YamlNode) {
        let is_loaded_block = value.serial == 0
            && value.source.is_none()
            && value.style == NodeStyle::Block
            && !key.explicit_key;
        if !is_loaded_block {
            return;
        }

        let past_key = (value.span.column as usize).checked_sub(key.span.column as usize);
        match &value.kind {
            YamlNodeKind::Mapping(pairs) if !pairs.is_empty() && self.step.is_none() => {
                self.step = past_key.filter(|&step| step > 0);
            }
            YamlNodeKind::Sequence(items)
                if !items.is_empty() && self.sequence_offset.is_none() =>
            {
                self.sequence_offset = past_key;
            }
            _ => {}
        }
    }
}
