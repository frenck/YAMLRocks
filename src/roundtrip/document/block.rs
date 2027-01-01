//! Setting `node.style = "block"`: a flow collection written over lines of
//! its own.
//!
//! Every flow collection inside it goes along, so `{a: [1, 2]}` leaves no
//! brackets behind. What is written of the entries stays: their tags, quotes,
//! number text, comments, anchors and aliases. Four things keep their own
//! form:
//!
//! - An empty `[]` or `{}`, which has no other.
//! - A template placeholder: `{{ name }}` is two mappings to YAML, and would no
//!   longer be a placeholder in block style.
//! - A flow collection used as a key: `[a, b]: 1` stays one line.
//! - The content of an include, which is written in another file.
//!
//! The result is laid out as any collection an edit adds: indented as the
//! document's own are.
//!
//! A block collection takes the style as well, for the flow collections inside
//! it. Each of those is an edit of its own, so what is around them stays as it
//! is in the source.

use super::change_place_comments;
use crate::roundtrip::ast::{
    FootPlace, HeadComment, NodeStyle, SourcePlace, YamlNode, YamlNodeKind,
};
use crate::roundtrip::emit::written_comments;
use crate::scanner::Span;

/// Whether `node` is a flow collection to write in block style: an empty one
/// has no block form, and a template placeholder stays one.
fn has_block_form(node: &YamlNode) -> bool {
    node.is_flow_collection() && !keeps_brackets(node)
}

/// Whether `node`, a mapping or a sequence, is written with its brackets in
/// either style: an empty one, or a template placeholder.
pub(super) fn keeps_brackets(node: &YamlNode) -> bool {
    match &node.kind {
        YamlNodeKind::Mapping(pairs) => pairs.is_empty() || is_placeholder(node),
        YamlNodeKind::Sequence(items) => items.is_empty(),
        _ => false,
    }
}

/// Whether the flow mapping `node` is written as `{{ ... }}`: its one entry is
/// a flow mapping as key, without a `:`, and nothing parts the brackets.
fn is_placeholder(node: &YamlNode) -> bool {
    let YamlNodeKind::Mapping(pairs) = &node.kind else {
        return false;
    };
    let [(key, value)] = pairs.as_slice() else {
        return false;
    };

    let is_mapping = matches!(key.kind, YamlNodeKind::Mapping(_)) && key.is_flow_collection();
    let is_bare = key.anchor().is_none() && key.tag().is_none() && !key.explicit_key;
    let brackets_touch = node.blanks_inside_brackets(true) == ("", "")
        && key.blanks_before_indicator().is_empty()
        && !node.has_trailing_comma();
    is_mapping && is_bare && value.colon_left_out() && brackets_touch
}

/// Write `node` in block style, and every flow collection inside it. It is not
/// in a flow collection itself. `is_root` is whether it is the root of a
/// document.
pub(super) fn set_block_style(node: &mut YamlNode, is_root: bool) {
    if has_block_form(node) {
        let place = match node.source_place() {
            Some(SourcePlace::Added) => Some(SourcePlace::Added),
            _ => node.replaced_text().map(SourcePlace::Replacing),
        };
        write_in_block(node, is_root);
        node.set_source_place(place.map(Box::new));
        return;
    }

    for_each_entry(node, |entry| set_block_style(entry, false));
}

/// Call `change` on each value or item of the collection `node` that is
/// written in the same file: what is inside an include is not. Any other node
/// has none.
fn for_each_entry(node: &mut YamlNode, mut change: impl FnMut(&mut YamlNode)) {
    let mut change_written_here = |entry: &mut YamlNode| {
        if entry.source().is_none() {
            change(entry);
        }
    };

    // Grow the native stack on demand: this recurses once per level the input
    // nests. See [`crate::stack`].
    crate::stack::guard(|| match &mut node.kind {
        YamlNodeKind::Mapping(pairs) => {
            for (_, value) in pairs {
                change_written_here(value);
            }
        }
        YamlNodeKind::Sequence(items) => items.iter_mut().for_each(change_written_here),
        _ => {}
    });
}

/// Write the flow collection `node` in block style, with every one inside it,
/// and mark each as changed.
fn write_in_block(node: &mut YamlNode, is_root: bool) {
    match &mut node.kind {
        YamlNodeKind::Mapping(pairs) => {
            for (key, value) in pairs {
                leave_flow(key);
                leave_flow(value);
            }
        }
        YamlNodeKind::Sequence(items) => items.iter_mut().for_each(leave_flow),
        _ => {}
    }
    for_each_entry(node, write_entry_in_block);

    // With a serial, the emitter takes it for a collection an edit added,
    // which follows the layout of the document. The one that says which item
    // it is keeps a cursor on it where it was.
    let id = node.item_id();
    node.take_over_item_id(id);
    node.mark_modified();
    node.style = NodeStyle::Block;
    node.forget_flow_layout();
    node.set_blanks_behind_value(Box::default());
    node.set_starts_below_introducer(false);
    node.value_pad = 0;
    node.set_blanks_before_value(Box::default());
    node.set_blanks_at_line_start(Box::default());

    let mut foot = node.take_foot_comments();
    for comment in &mut foot {
        if comment.is_in_brackets() {
            comment.place = FootPlace::Below;
            comment.column_offset = 0;
        }
    }
    node.set_foot_comments(foot);

    if is_root {
        move_inline_comment_above(node);
        return;
    }

    // The comment behind the brackets goes behind the key or the dash, as the
    // entries start on the line below.
    let comments = node.comments();
    let has_inline = comments.inline.is_some();
    let has_lines_above = !comments.head.is_empty();
    node.inline_before_value |= has_inline;

    // In a list, the first entry goes on the line of the dash (`- a: 1`),
    // unless something has to stand between the two.
    node.compact = !has_inline && !has_lines_above && !starts_with_comment(node);
}

/// Write `node`, an entry of what was a flow collection, in block style, and
/// what is inside it. One assigned there says it is in block style already,
/// but can hold others that are not.
fn write_entry_in_block(node: &mut YamlNode) {
    if has_block_form(node) {
        write_in_block(node, false);
    } else {
        for_each_entry(node, write_entry_in_block);
    }
}

/// Take the layout off `node` that it had for its place in a flow collection.
fn leave_flow(node: &mut YamlNode) {
    node.take_flow_place_of(&YamlNode::new(YamlNodeKind::Null, Span::default()));
    node.set_colon_left_out(false);

    // Where a comment stood on its line says nothing about the new lines.
    let has_head = !written_comments(node).head.is_empty();
    if has_head {
        change_place_comments(node, |comments| {
            for comment in &mut comments.head {
                comment.column_offset = 0;
            }
        });
    }
}

/// Whether the first entry of the collection `node` has comment lines above
/// it, which need a line between the dash and that entry.
fn starts_with_comment(node: &YamlNode) -> bool {
    let first = match &node.kind {
        YamlNodeKind::Mapping(pairs) => pairs.first().map(|(key, _)| key),
        YamlNodeKind::Sequence(items) => items.first(),
        _ => None,
    };
    first.is_some_and(|entry| !written_comments(entry).head.is_empty())
}

/// Make the comment behind the closing bracket of the document root `node` a
/// line above it: a block collection has no key or dash to put it behind.
fn move_inline_comment_above(node: &mut YamlNode) {
    let mut comments = node.take_comments();
    if let Some(text) = comments.inline.take() {
        let mut line = HeadComment::above(text);
        line.unspaced = std::mem::take(&mut comments.inline_unspaced);
        line.line_end_blanks = std::mem::take(&mut comments.blanks_behind_inline);
        comments.inline_spaces = 0;
        comments.blanks_before_inline = Box::default();
        comments.head.push(line);
    }
    node.set_comments(comments);
}
