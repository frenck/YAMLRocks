//! Writing an edited document as its source, with only the replaced values
//! written anew.
//!
//! A value an edit replaced remembers the piece of source it took over (see
//! [`ReplacedText`]). When such values are all that changed, the source around
//! them is copied as it was typed and each new value goes in the place of the
//! old one, so nothing else in the file moves.
//!
//! Any other change, and any place where a new value does not fit as it is,
//! gives `None`. The caller then rebuilds the document from its tree, which is
//! always possible but also normalizes the layout around the edit.

use std::ops::Range;

use super::ast::{Comments, NodeStyle, ReplacedText, YamlNode, YamlNodeKind};
use super::emit::{self, local_modified, place_modified};
use crate::encode::NullStyle;
use crate::scanner::ScalarStyle;

/// Not a character of the first line: columns are counted without it.
const BYTE_ORDER_MARK: char = '\u{feff}';

/// `source`, the text `nodes` were read from, with the values that were
/// replaced written in their place. `None` when that cannot hold every change.
///
/// `source` starts at `source_start` in the text the nodes count their offsets
/// from, which for one document of a stream is the whole stream.
pub fn replace_in_source(
    nodes: &[YamlNode],
    source: &str,
    source_start: usize,
    null_style: NullStyle,
) -> Option<Vec<u8>> {
    let mut splicer = Splicer {
        source,
        source_start,
        null_style,
        line_break: first_line_break(source),
        output: Vec::with_capacity(source.len()),
        copied: 0,
    };
    for root in nodes {
        // A replaced root has no entry around it to be written in.
        if root.source.is_none() && root.comments.modified {
            return None;
        }
        splicer.visit(root, Place::Root, false)?;
    }

    splicer.copy_up_to(source.len())?;
    Some(splicer.output)
}

/// Where a node sits in the collection that holds it.
#[derive(Clone, Copy)]
enum Place<'a> {
    Root,
    /// The value of `key`, in a mapping whose keys start at `column`.
    Value {
        key: &'a YamlNode,
        column: usize,
    },
    /// An item of a sequence. In a block sequence, `column` is that of its
    /// dashes.
    Item {
        column: usize,
    },
}

struct Splicer<'a> {
    source: &'a str,
    /// Where `source` starts in the text the nodes count their offsets from.
    source_start: usize,
    null_style: NullStyle,
    /// The line break the source uses, which new lines get as well.
    line_break: &'static str,
    output: Vec<u8>,
    /// How far the source has been copied or replaced.
    copied: usize,
}

impl Splicer<'_> {
    /// Write the changes in `node` and below it, in source order.
    fn visit(&mut self, node: &YamlNode, place: Place<'_>, in_flow: bool) -> Option<()> {
        // The content of a directive is in the file it reads, which is
        // written on its own.
        if node.source.is_some() {
            return (!place_modified(node)).then_some(());
        }
        if node.comments.modified {
            let replaced = node.replaced.as_deref()?;
            return self.write_replacement(node, replaced, place, in_flow);
        }

        let in_flow = in_flow || node.style == NodeStyle::Flow;
        let column = node.span.column as usize;
        // Grow the native stack on demand: this recurses once per nesting
        // level over attacker-controlled depth. See [`crate::stack`].
        match &node.kind {
            YamlNodeKind::Mapping(pairs) => crate::stack::guard(|| {
                for (key, value) in pairs {
                    if local_modified(key) {
                        return None;
                    }
                    self.visit(value, Place::Value { key, column }, in_flow)?;
                }
                Some(())
            }),
            YamlNodeKind::Sequence(items) => crate::stack::guard(|| {
                for item in items {
                    self.visit(item, Place::Item { column }, in_flow)?;
                }
                Some(())
            }),
            _ => Some(()),
        }
    }

    fn write_replacement(
        &mut self,
        node: &YamlNode,
        replaced: &ReplacedText,
        place: Place<'_>,
        in_flow: bool,
    ) -> Option<()> {
        let old = self.old_value(node, replaced, place, in_flow)?;

        // Its body would have to be laid out for where it sits.
        let is_block_scalar = matches!(
            node.kind,
            YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded)
        );
        if is_block_scalar && !in_flow {
            return None;
        }
        if !in_flow && reads_on_behind_it(node) {
            return None;
        }

        // A block scalar can start below its key in a column no other value
        // can (`key:\n|\n  text`).
        let new_is_block = !in_flow && node.is_filled_block_collection();
        let needs_own_lines = match old.form {
            OldForm::Empty | OldForm::Inline => false,
            OldForm::BlockScalar => starts_line(self.source, old.range.start),
            OldForm::BlockCollection => true,
        };
        // Its line would be left with nothing on it.
        let empties_line = old.form == OldForm::Inline
            && !in_flow
            && first_line(&self.source[old.range.end..]).trim().is_empty()
            && emit::emit_inline_value(node, self.null_style, false, false).is_empty();
        if (needs_own_lines || empties_line) && !new_is_block {
            if let Some(column) = self.column_below_comments(&old, place) {
                return self.write_below_comments(node, &old, column);
            }
        }
        if new_is_block || needs_own_lines {
            self.write_lines(node, &old, place)
        } else {
            self.write_inline(node, &old, place, in_flow)
        }
    }

    /// Write `node` on the line of the old value, around which nothing
    /// changes.
    fn write_inline(
        &mut self,
        node: &YamlNode,
        old: &OldValue,
        place: Place<'_>,
        in_flow: bool,
    ) -> Option<()> {
        let Range { start, end } = old.range;
        let opens_line = start == 0 || self.source[..start].ends_with(['\n', '\r']);
        let text = emit::emit_inline_value(node, self.null_style, in_flow, opens_line);

        // Comments set inside a new flow collection spread it over lines.
        if text.contains(&b'\n') {
            return None;
        }

        // Another entry on the line of an empty one (`: &x ? a: b`) can have
        // been told apart by there being nothing in front of it.
        let after = self.source[start..].trim_start_matches([' ', '\t']);
        if old.form == OldForm::Empty
            && !in_flow
            && !after.is_empty()
            && !after.starts_with(['#', '\n', '\r'])
        {
            return None;
        }

        self.copy_up_to(start)?;
        match old.form {
            OldForm::Empty if text.is_empty() => return Some(()),
            OldForm::Empty => {
                self.output.push(b' ');
                self.output.extend_from_slice(&text);

                // Blanks that separated the empty value from what follows it
                // are only still needed ahead of a comment.
                let blanks = blanks_at(self.source, start);
                if !self.source[start + blanks..].starts_with('#') {
                    self.copied += blanks;
                }
                return Some(());
            }
            // A comment can follow the indicator (`key: | # note`), and is
            // not part of the value.
            OldForm::BlockScalar => {
                self.output.extend_from_slice(&text);
                let header = first_line(&self.source[start..end]);
                let indicator_end = header.find([' ', '\t']).unwrap_or(header.len());
                let mut comment = &header[indicator_end..];
                if !comment.contains('#') {
                    comment = "";
                }
                if text.is_empty() {
                    self.drop_blanks_before_nothing()?;
                }
                self.output.extend_from_slice(comment.as_bytes());
            }
            OldForm::Inline | OldForm::BlockCollection => {
                if !text.starts_with(b"[")
                    && !text.starts_with(b"{")
                    && self.needs_blank(start, place)
                {
                    self.output.push(b' ');
                }
                self.output.extend_from_slice(&text);
                // Inside a flow collection the blank has to stay: an anchor or
                // a tag would run on into the `,` after it.
                if text.is_empty() && !in_flow {
                    self.drop_blanks_before_nothing()?;
                }
            }
        }
        self.copied = end;
        Some(())
    }

    /// The column for a value on a line of its own, below the comments that
    /// stand between its key or dash and the old value. `None` when there are
    /// none.
    fn column_below_comments(&self, old: &OldValue, place: Place<'_>) -> Option<usize> {
        let start = old.range.start;
        let line_start = start - blanks_before(self.source, start);
        let (introducer, column) = match place {
            Place::Root => return None,
            Place::Value { key, column } => (self.in_source(key.end_offset)?, column),
            Place::Item { column } => (find_dash(self.source, start, column)?, column),
        };

        // An anchor or a tag can be in front of the old value.
        if !starts_line(self.source, start) {
            return None;
        }
        let between = self.source.get(introducer..line_start)?;
        let has_comment = between
            .split(['\n', '\r'])
            .skip(1)
            .any(|line| line.trim_start().starts_with('#'));

        // A sequence can sit in the column of its key, where nothing else can.
        let old_column = start - line_start;
        has_comment.then_some(if old_column > column {
            old_column
        } else {
            column + 2
        })
    }

    /// Write `node` at `column` on the first line of the old value, and
    /// nothing on the rest of its lines.
    fn write_below_comments(
        &mut self,
        node: &YamlNode,
        old: &OldValue,
        column: usize,
    ) -> Option<()> {
        let Range { start, end } = old.range;
        let text = emit::emit_inline_value(node, self.null_style, false, false);
        let has_header_comment =
            old.form == OldForm::BlockScalar && first_line(&self.source[start..end]).contains('#');
        if text.contains(&b'\n') || has_header_comment {
            return None;
        }

        let indentation = blanks_before(self.source, start);
        self.copy_up_to(start - indentation)?;
        if !text.is_empty() {
            self.output.resize(self.output.len() + column, b' ');
            self.output.extend_from_slice(&text);
        }

        // A comment behind the last entry goes with it, and so does the line
        // itself when nothing is on it.
        self.copied = end + first_line(&self.source[end..]).len();
        if text.is_empty() {
            self.copied += line_break_at(self.source, self.copied).len();
        }
        Some(())
    }

    /// Write `node` as the emitter lays out a whole entry, over the lines of
    /// the old value: from behind its `key:`, or from its dash, through the
    /// end of its last line.
    fn write_lines(&mut self, node: &YamlNode, old: &OldValue, place: Place<'_>) -> Option<()> {
        let source = self.source;
        let (start, column) = match place {
            Place::Root => return None,
            Place::Value { key, column } => {
                if key.explicit_key || key.source.is_some() {
                    return None;
                }
                let key_end = self.in_source(key.end_offset)?;
                let colon = key_end + blanks_at(source, key_end);
                if !source[colon..].starts_with(':') {
                    return None;
                }
                (colon + 1, column)
            }
            Place::Item { column } => {
                let dash = find_dash(source, old.range.start, column)?;
                // A comment between the two that is not on the dash's line is
                // written above the dash, which is out of reach here.
                let comments = &node.comments;
                if !comments.inline_before_value
                    && !comments.head.is_empty()
                    && source[dash..old.range.start].contains('#')
                {
                    return None;
                }
                (dash, column)
            }
        };

        let rest_of_line = first_line(&source[old.range.end..]);
        let follows = rest_of_line.trim_start_matches([' ', '\t']);
        if !follows.is_empty() && !follows.starts_with('#') {
            return None;
        }

        // The comments below the last entry stay in the source.
        let mut entry = node.clone();
        entry.comments.foot.clear();

        // One block collection for another: the lines between the key and the
        // first entry stay as well.
        let keeps_lines_between = matches!(place, Place::Value { .. })
            && old.form == OldForm::BlockCollection
            && node.is_filled_block_collection()
            && starts_line(source, old.range.start);
        if keeps_lines_between {
            entry.comments.head.clear();
            let text = emit::emit_mapping_value(&entry, self.null_style, column);
            let key_line_end = text.iter().position(|&byte| byte == b'\n')?;
            let first_entry = old.range.start - blanks_before(source, old.range.start);
            return self.write_over_lines(&text[key_line_end + 1..], first_entry, old.range.end);
        }

        // A comment behind the `:` or the dash can also be one the tree gave
        // to the key (`[a]: # note`).
        let introducer_line = first_line(&source[start..old.range.start]);
        keep_comment_of(introducer_line, &mut entry.comments)?;
        let commented_line = match old.form {
            OldForm::BlockCollection => "",
            OldForm::BlockScalar => first_line(&source[old.range.clone()]),
            OldForm::Empty | OldForm::Inline => rest_of_line,
        };
        keep_comment_of(commented_line, &mut entry.comments)?;

        let text = match place {
            Place::Item { .. } => emit::emit_item(&entry, self.null_style, column),
            _ => emit::emit_mapping_value(&entry, self.null_style, column),
        };

        self.write_over_lines(&text, start, old.range.end)
    }

    /// Write the lines of `text` over the source from `start` through the end
    /// of the line that `end` is on.
    fn write_over_lines(&mut self, text: &[u8], start: usize, end: usize) -> Option<()> {
        self.copy_up_to(start)?;
        let line_end = end + first_line(&self.source[end..]).len();
        let line_break = line_break_at(self.source, line_end);
        self.push_lines(text, line_break);
        self.copied = line_end + line_break.len();
        Some(())
    }

    /// Write `text`, whose lines all end in `\n`, with the line breaks of the
    /// source, and `last_line_break` at its end: the one the old text had
    /// there, which is none at the end of some files.
    fn push_lines(&mut self, text: &[u8], last_line_break: &str) {
        let text = text.strip_suffix(b"\n").unwrap_or(text);
        for line in text.split_inclusive(|&byte| byte == b'\n') {
            match line.strip_suffix(b"\n") {
                // A scalar copied from a `\r\n` source has its own.
                Some(content) if !content.ends_with(b"\r") => {
                    self.output.extend_from_slice(content);
                    self.output.extend_from_slice(self.line_break.as_bytes());
                }
                _ => self.output.extend_from_slice(line),
            }
        }
        self.output.extend_from_slice(last_line_break.as_bytes());
    }

    /// Whether a scalar at `start` needs a blank in front of it to stay apart
    /// from its key. A collection can follow a plain key without one
    /// (`{a:[]}`), where `{a:5}` is the key `a:5`. After a quoted key or a
    /// collection, the `:` ends the key by itself (`{"a":5}`).
    fn needs_blank(&self, start: usize, place: Place<'_>) -> bool {
        let Place::Value { key, .. } = place else {
            return false;
        };
        if !self.source[..start].ends_with(':') {
            return false;
        }

        let ends_at_colon = match &key.kind {
            YamlNodeKind::Scalar(_, style) => {
                matches!(style, ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted)
            }
            YamlNodeKind::Sequence(_) | YamlNodeKind::Mapping(_) => true,
            YamlNodeKind::Alias(_) | YamlNodeKind::Null => false,
        };
        !ends_at_colon || self.in_source(key.end_offset) != Some(start - 1)
    }

    /// Drop the blanks written last, ahead of a value that is written as
    /// nothing at all (`key:`). Not when that value has a line of its own.
    fn drop_blanks_before_nothing(&mut self) -> Option<()> {
        while matches!(self.output.last(), Some(b' ' | b'\t')) {
            self.output.pop();
        }
        (!matches!(self.output.last(), None | Some(b'\n' | b'\r'))).then_some(())
    }

    /// Where the node offset `offset` is in the source.
    fn in_source(&self, offset: usize) -> Option<usize> {
        offset.checked_sub(self.source_start)
    }

    /// The text of the value `node` replaced, as `replaced` recorded it.
    fn old_value(
        &self,
        node: &YamlNode,
        replaced: &ReplacedText,
        place: Place<'_>,
        in_flow: bool,
    ) -> Option<OldValue> {
        let start = self.in_source(replaced.range.start)?;
        let end = self.in_source(replaced.range.end)?;
        let text = self.source.get(start..end)?;

        if text.is_empty() {
            let at = self.empty_value_position(start, node, place)?;
            return Some(OldValue {
                form: OldForm::Empty,
                range: at..at,
            });
        }

        let form = if in_flow {
            OldForm::Inline
        } else if replaced.is_block_collection {
            OldForm::BlockCollection
        } else if text.starts_with(['|', '>']) {
            OldForm::BlockScalar
        } else {
            OldForm::Inline
        };
        let length = length_without_last_line_break(text, replaced.keeps_line_breaks);
        Some(OldValue {
            form,
            range: start..start + length,
        })
    }

    /// Where a value goes that the source left out, given where its node is.
    fn empty_value_position(
        &self,
        position: usize,
        node: &YamlNode,
        place: Place<'_>,
    ) -> Option<usize> {
        if node.anchor.is_some() || node.tag.is_some() {
            return Some(position);
        }

        match place {
            // An entry without its `:` (`{a}`, `? a`) has no place for a value.
            Place::Value { key, .. } => {
                let key_end = self.in_source(key.end_offset)?;
                let after_key = self.source.get(key_end..position)?;
                (after_key.trim() == ":").then_some(position)
            }
            Place::Item { .. } => self.source[position..]
                .starts_with('-')
                .then_some(position + 1),
            Place::Root => None,
        }
    }

    /// Copy the source up to `offset`. `None` when that part was written
    /// already, so the changes are not in source order.
    fn copy_up_to(&mut self, offset: usize) -> Option<()> {
        let text = self.source.get(self.copied..offset)?;
        self.output.extend_from_slice(text.as_bytes());
        self.copied = offset;
        Some(())
    }
}

/// Have `comments` hold the comment at the end of `line`, which is about to be
/// rewritten.
///
/// Usually they do, as a new value takes over the comment of the old one. A
/// comment the tree keeps as part of the old value's own text (`key: | # note`)
/// is added. `None` when there is another comment already: the two were on
/// lines of their own, and only one place is left.
fn keep_comment_of(line: &str, comments: &mut Comments) -> Option<()> {
    // An anchor or a tag can hold a `#`: only one behind a blank opens a
    // comment.
    let opens_comment = |at: &usize| line[..*at].ends_with([' ', '\t']);
    let mut signs = line.match_indices('#').map(|(at, _)| at);
    let Some(at) = signs.find(opens_comment) else {
        return Some(());
    };
    let (before, comment) = (&line[..at], &line[at + 1..]);

    let comment = comment.strip_prefix(' ').unwrap_or(comment).trim_end();
    if let Some(kept) = &comments.inline {
        return (kept == comment).then_some(());
    }
    comments.inline_spaces = (before.len() - before.trim_end_matches(' ').len()) as u32;
    comments.inline = Some(comment.to_owned());
    Some(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OldForm {
    /// Nothing was written there, as in `key:`.
    Empty,
    /// Text within its line or lines: a plain or quoted scalar, an alias, or
    /// a flow collection.
    Inline,
    BlockScalar,
    BlockCollection,
}

/// The text of a value that was replaced.
struct OldValue {
    form: OldForm,
    /// Without its anchor and tag, which the new value keeps, and without the
    /// line break that ends it. An empty value has its range where a value
    /// would go.
    range: Range<usize>,
}

/// The length of `text` up to the line break that ends its last line, when it
/// ends with one: only a block scalar does. Blank lines below that scalar are
/// spacing, and stay, unless `keeps_line_breaks` says they are in its value.
fn length_without_last_line_break(text: &str, keeps_line_breaks: bool) -> usize {
    // It can run on into the indentation of the line below it.
    let through_line_break = text.trim_end_matches(' ');
    if !through_line_break.ends_with(['\n', '\r']) {
        return text.len();
    }

    if !keeps_line_breaks {
        // Spaces at the end of its last line are part of the text.
        let content = text.trim_end_matches([' ', '\n', '\r']).len();
        return content + first_line(&text[content..]).len();
    }
    let without = through_line_break
        .strip_suffix("\r\n")
        .unwrap_or(&through_line_break[..through_line_break.len() - 1]);
    without.len()
}

/// Whether the text of `node` ends in a block scalar that reads the line
/// breaks behind it as its own. Those are the source's, not the new value's.
fn reads_on_behind_it(node: &YamlNode) -> bool {
    let mut last = node;
    loop {
        last = match &last.kind {
            YamlNodeKind::Mapping(pairs) if !pairs.is_empty() => &pairs[pairs.len() - 1].1,
            YamlNodeKind::Sequence(items) if !items.is_empty() => &items[items.len() - 1],
            YamlNodeKind::Scalar(text, ScalarStyle::Literal | ScalarStyle::Folded) => {
                return text.is_empty() || text.ends_with('\n');
            }
            _ => return false,
        };
    }
}

/// The dash of the block sequence item whose value starts at `value_start`,
/// given the column of the sequence's dashes. The two can be lines apart.
fn find_dash(source: &str, value_start: usize, column: usize) -> Option<usize> {
    let mut line_end = value_start;
    loop {
        let line_start = source[..line_end]
            .rfind(['\n', '\r'])
            .map_or(0, |at| at + 1);
        let line = &source[line_start..value_start];
        let line = line.strip_prefix(BYTE_ORDER_MARK).unwrap_or(line);
        // Other dashes can come first on the line, as in `- - 1`.
        let opens_item = line.as_bytes().get(column) == Some(&b'-')
            && line
                .bytes()
                .take(column)
                .all(|byte| matches!(byte, b' ' | b'-' | b'?' | b':'));
        if opens_item {
            return Some(value_start - line.len() + column);
        }
        line_end = line_start.checked_sub(1)?;
    }
}

/// Whether only blanks stand in front of `offset` on its line.
fn starts_line(source: &str, offset: usize) -> bool {
    let before = source[..offset].trim_end_matches([' ', '\t']);
    before.is_empty() || before.ends_with(['\n', '\r'])
}

/// `text` up to its first line break.
fn first_line(text: &str) -> &str {
    &text[..text.find(['\n', '\r']).unwrap_or(text.len())]
}

/// How many spaces and tabs `source` has at `offset`.
fn blanks_at(source: &str, offset: usize) -> usize {
    source.as_bytes()[offset..]
        .iter()
        .take_while(|&&byte| matches!(byte, b' ' | b'\t'))
        .count()
}

/// How many spaces and tabs `source` has in front of `offset`.
fn blanks_before(source: &str, offset: usize) -> usize {
    let before = &source[..offset];
    before.len() - before.trim_end_matches([' ', '\t']).len()
}

/// The line break `source` has at `offset`, or nothing.
fn line_break_at(source: &str, offset: usize) -> &'static str {
    let rest = &source[offset..];
    ["\r\n", "\n", "\r"]
        .into_iter()
        .find(|line_break| rest.starts_with(line_break))
        .unwrap_or("")
}

fn first_line_break(source: &str) -> &'static str {
    match source.find(['\n', '\r']) {
        Some(offset) => line_break_at(source, offset),
        None => "\n",
    }
}
