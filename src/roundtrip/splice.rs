//! Writing an edited document as its source, with only what the edits touched
//! written anew.
//!
//! A value an edit replaced remembers the piece of source it took over, a
//! collection that lost or gained entries remembers that, and so does a node
//! whose comment, anchor or key changed (see [`SourcePlace`]). The source
//! around them is copied as it was typed: a new value goes in the place of the
//! old one, the lines of a deleted entry are skipped, an added entry gets lines
//! of its own, so nothing else in the file moves.
//!
//! A change it cannot write this way, or a place where the new text does not
//! fit as it is, gives `None`. The caller then rebuilds that document from its
//! tree, which is always possible but also normalizes the layout around the
//! edit.

use std::cell::{Cell, OnceCell};
use std::collections::HashMap;
use std::ops::Range;

use super::ast::{
    blank_above_foot, pair_end, same_foot_lines, same_head_lines, BlankRun, Comments, CommentsView,
    FlowGap, FootComment, HeadComment, NodeStyle, NodeTag, RemovedEntry, ReplacedText, SourcePlace,
    YamlNode, YamlNodeKind,
};
use super::document::set_blank_above_first_entry;
use super::emit::{self, local_modified, place_modified};
use super::layout::Layout;
use crate::encode::NullStyle;
use crate::fallible::{OutOfMemory, Output};
use crate::limits::MAX_IMPLICIT_KEY_CHARS;
use crate::scanner::{CommentText, ScalarStyle};

/// Not a character of the first line: columns are counted without it.
const BYTE_ORDER_MARK: char = '\u{feff}';

/// `source`, the text `nodes` were read from, with the edits written into it.
/// `None` when that cannot hold every change.
///
/// `source` starts at `source_start` in the text the nodes count their offsets
/// from, which for one document of a stream is the whole stream.
pub fn replace_in_source(
    nodes: &[YamlNode],
    source: &str,
    source_start: usize,
    null_style: NullStyle,
) -> Result<Option<Vec<u8>>, OutOfMemory> {
    let mut splicer = Splicer {
        roots: nodes,
        layout: OnceCell::new(),
        source,
        source_start,
        null_style,
        line_break: first_line_break(source),
        output: Output::with_capacity(source.len()),
        out_of_memory: Cell::new(false),
        copied: 0,
        skipped_last: false,
        blank_lines_found: None,
        properties_due: Vec::new(),
    };
    let written = splicer.write_roots();

    // Checked first: a write that got lost can also be why the splicer gave up,
    // and the rebuild that follows then would lay the document out anew.
    if splicer.out_of_memory.get() {
        return Err(OutOfMemory);
    }
    let output = splicer.output.into_bytes()?;
    Ok(written.map(|()| output))
}

/// An entry of a collection: a pair of a mapping, or an item of a sequence.
#[derive(Clone, Copy)]
struct Entry<'a> {
    key: Option<&'a YamlNode>,
    node: &'a YamlNode,
    /// Whether an edit deleted it.
    removed: bool,
}

/// Whether the comment lines above an item an edit added are in the source
/// already, above the place it is written at.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HeadInSource {
    Yes,
    No,
}

/// The comments of a deleted entry, and the text of its scalars.
#[derive(Default)]
struct OwnComments<'a> {
    texts: Vec<&'a str>,
    /// Quoted and block scalars, where a `#` is part of the text.
    in_scalars: Vec<Range<usize>>,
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

impl Place<'_> {
    /// Whether this is the value of a key written as `? key`.
    fn has_explicit_key(self) -> bool {
        matches!(self, Place::Value { key, .. } if key.explicit_key)
    }
}

struct Splicer<'a> {
    /// The documents written.
    roots: &'a [YamlNode],
    /// How they lay out their block collections, read once a new one is
    /// written (see [`Layout`]).
    layout: OnceCell<Layout>,
    source: &'a str,
    /// Where `source` starts in the text the nodes count their offsets from.
    source_start: usize,
    null_style: NullStyle,
    /// The line break the source uses, which new lines get as well.
    line_break: &'static str,
    output: Output,
    /// Whether the emitter ran out of memory for a part (see
    /// [`Splicer::emitted`]).
    out_of_memory: Cell<bool>,
    /// How far the source has been copied or replaced.
    copied: usize,
    /// Whether the last thing done was leaving out the lines of an entry.
    skipped_last: bool,
    /// The blank lines found last below an offset, so the new entries written
    /// there one after the other do not each read them again (see
    /// [`Splicer::blank_lines_below`]).
    blank_lines_found: Option<BlankLines>,
    /// New anchors and tags to write over ranges of the source, once the
    /// copy gets there (see [`Splicer::copy_up_to`]). The last one is the
    /// first in the source.
    properties_due: Vec<PropertyEdit>,
}

/// A text to write over a range of the source: an anchor or a tag, new, in
/// the place of the old one, or nothing in the place of a removed one.
type PropertyEdit = (Range<usize>, String);

/// Where the anchor and tag a node was loaded with are in the source.
#[derive(Default)]
struct PropertyTokens {
    anchor: Option<Range<usize>>,
    tag: Option<Range<usize>>,
}

/// Where an item of a flow sequence, one it was loaded with, is in the
/// source.
struct FlowItem {
    /// Its first character: that of its anchor or tag, when it has one.
    start: usize,
    /// Past its last character.
    end: usize,
    /// The comma behind it, which the last item can do without.
    comma: Option<usize>,
}

/// How a flow sequence lays out its items, which new ones follow.
struct FlowLayout<'a> {
    /// What stands between two items, from the end of one to the start of the
    /// next, like `, ` or `,`. It holds a line break only where every item is
    /// on a line of its own.
    separator: &'a str,
    /// The blanks its last item has between it and the comma behind it, or
    /// `None` without such a comma.
    trailing_comma: Option<&'a str>,
    /// For a list with an item to a line, the column of those items.
    indentation: Option<usize>,
}

impl<'a> FlowLayout<'a> {
    /// How the flow sequence with `items`, in `source`, whose closing
    /// bracket is at `close`, lays them out.
    ///
    /// The separator is [`the_one_gap`] between them. It is `, `, as the
    /// emitter writes it, when they differ, or when a new item cannot stand
    /// behind it: it holds a comment, or ends in a line that opens with a tab.
    fn of(source: &'a str, items: &[FlowItem], close: usize) -> Self {
        let gaps = items
            .windows(2)
            .map(|pair| &source[pair[0].end..pair[1].start]);
        let separator = the_one_gap(gaps, |gap| gap.contains(['\n', '\r']))
            .filter(|gap| !gap.contains('#') && !opens_line_with_tab(gap))
            .unwrap_or(", ");

        Self {
            separator,
            trailing_comma: items
                .last()
                .and_then(|last| Some(&source[last.end..last.comma?])),
            indentation: an_item_to_a_line(source, items, close),
        }
    }

    /// The blanks its items have between them and their comma (`1 ,`).
    fn blanks_before_comma(&self) -> &'a str {
        let comma = self.separator.find(',').unwrap_or_default();
        &self.separator[..comma]
    }
}

/// The gap a new entry of the flow collection `node` gets, read from the blanks
/// the tree recorded: what [`FlowLayout::of`] reads from the source. It is
/// [`the_one_gap`] between the entries it was loaded with, the ones an edit
/// removed among them, or the default when there is none.
pub(super) fn flow_gap_for_added(node: &YamlNode) -> FlowGap<'_> {
    let removed = match node.source_place() {
        Some(SourcePlace::WithoutEntries { removed, .. }) => removed.as_slice(),
        _ => &[],
    };
    let Some(mut entries) = entries_in_source_order(node, removed) else {
        return FlowGap::DEFAULT;
    };
    entries.retain(|entry| !is_added_entry(*entry));

    let gaps = entries.windows(2).map(|pair| {
        let next = pair[1].key.unwrap_or(pair[1].node);
        FlowGap::between(node, pair[0].node, next)
    });
    if let Some(gap) = the_one_gap(gaps, FlowGap::breaks_line) {
        return gap;
    }

    // The only entry of a collection can be on a line of its own as well.
    let (behind_opener, before_closer) = node.blanks_inside_brackets(true);
    match behind_opener.rfind('\n') {
        Some(last_break) if entries.len() == 1 && before_closer.contains('\n') => FlowGap {
            before_comma: "",
            behind_comma: &behind_opener[last_break..],
        },
        _ => FlowGap::DEFAULT,
    }
}

/// The one gap among `gaps`, those between the entries of a flow collection,
/// that a new entry gets: the one that every two entries on one line have
/// between them, or without such entries, the one all of them have, line break
/// included. `None` when they differ, or when there are none.
fn the_one_gap<G: PartialEq + Copy>(
    gaps: impl Iterator<Item = G>,
    breaks_line: impl Fn(&G) -> bool,
) -> Option<G> {
    let mut found: Option<G> = None;
    let mut differs = false;
    for gap in gaps {
        let on_other_line = breaks_line(&gap);
        match found {
            Some(first) if breaks_line(&first) == on_other_line => differs |= gap != first,
            // One within a line counts over any line break.
            Some(_) if on_other_line => {}
            _ => {
                found = Some(gap);
                differs = false;
            }
        }
    }
    found.filter(|_| !differs)
}

/// The column of the items of a flow sequence laid out an item to a line, in
/// `source`, its closing bracket at `close`: each item first on its line, in
/// the same column and indented with spaces, its comma on its line behind it
/// and nothing but a comment after that, and the bracket on a line of its own.
/// `None` for any other layout.
fn an_item_to_a_line(source: &str, items: &[FlowItem], close: usize) -> Option<usize> {
    // Whether an item starts its line is asked first: that looks no further
    // back than its indentation, where the line in front of an item of a
    // list written on one line can be as long as the list.
    let first = items.first()?;
    if !starts_line(source, close) || !starts_line(source, first.start) {
        return None;
    }
    let indentation = first_line_before(source, first.start);
    if indentation.bytes().any(|byte| byte != b' ') {
        return None;
    }

    for item in items {
        if !starts_line(source, item.start) || first_line_before(source, item.start) != indentation
        {
            return None;
        }
        let tail = match item.comma {
            Some(comma) if source[item.end..comma].contains(['\n', '\r']) => return None,
            Some(comma) => comma + 1,
            None => item.end,
        };
        let rest = first_line(&source[tail..]).trim_start_matches([' ', '\t']);
        if !rest.is_empty() && !rest.starts_with('#') {
            return None;
        }
    }
    Some(indentation.len())
}

/// The blank lines below an offset of the source.
#[derive(Clone, Copy)]
struct BlankLines {
    /// The offset they are below.
    at: usize,
    /// Where they end: at the end of the source, for blanks it ends in
    /// without a line break.
    end: usize,
    /// Whether one of them has spaces or tabs on it.
    has_blanks: bool,
}

impl Splicer<'_> {
    /// Write every document, with its changes.
    fn write_roots(&mut self) -> Option<()> {
        for root in self.roots {
            // A replaced root has no entry around it to be written in. One that
            // lost entries, or got a new comment, is still where it was.
            let keeps_its_place = matches!(
                root.source_place(),
                Some(SourcePlace::WithoutEntries { .. } | SourcePlace::Retouched { .. })
            );
            if root.source().is_none() && root.modified && !keeps_its_place {
                return None;
            }
            self.visit(root, Place::Root, false)?;
        }

        self.copy_up_to(self.source.len())
    }

    /// The text of a part written by the emitter. Without memory for it the
    /// splicer stops, and remembers that this is why.
    fn emitted(&self, text: Result<Vec<u8>, OutOfMemory>) -> Option<Vec<u8>> {
        if text.is_err() {
            self.out_of_memory.set(true);
        }
        text.ok()
    }

    /// Make room in `text` for `additional` more bytes. Without memory for it
    /// the splicer stops, and remembers that this is why.
    fn room_for(&self, text: &mut Vec<u8>, additional: usize) -> Option<()> {
        if text.try_reserve(additional).is_err() {
            self.out_of_memory.set(true);
            return None;
        }
        Some(())
    }

    /// Write the changes in `node` and below it, in source order.
    fn visit(&mut self, node: &YamlNode, place: Place<'_>, in_flow: bool) -> Option<()> {
        // The content of a directive is in the file it reads, which is
        // written on its own.
        if node.source().is_some() {
            return (!place_modified(node)).then_some(());
        }
        if node.modified {
            return match node.source_place()? {
                SourcePlace::Replacing(replaced) => {
                    self.write_replacement(node, replaced, place, in_flow)
                }
                // Grow the native stack on demand: it recurses once per
                // nesting level, as `visit` does. See [`crate::stack`].
                SourcePlace::WithoutEntries { removed, .. } => {
                    crate::stack::guard(|| self.visit_without(node, removed, in_flow))
                }
                // A new key or item is written by the collection it is in.
                SourcePlace::Added => None,
                SourcePlace::Retouched { text, comments } => crate::stack::guard(|| {
                    self.write_retouched(node, text, comments, place, in_flow)
                }),
                // Neither its text nor its comments are those of the source.
                SourcePlace::Rewritten { .. } => None,
            };
        }
        self.visit_entries(node, in_flow)
    }

    /// Write the changes in the entries of `node`, a collection that is
    /// written as its source around them.
    fn visit_entries(&mut self, node: &YamlNode, in_flow: bool) -> Option<()> {
        // A new item of a flow sequence goes between its commas.
        if let YamlNodeKind::Sequence(items) = &node.kind {
            if node.style == NodeStyle::Flow && items.iter().any(YamlNode::is_added) {
                return crate::stack::guard(|| self.write_flow_sequence(node, &[]));
            }
        }

        let in_flow = in_flow || node.style == NodeStyle::Flow;
        let column = node.span.column as usize;
        // Grow the native stack on demand: this recurses once per nesting
        // level over attacker-controlled depth. See [`crate::stack`].
        match &node.kind {
            YamlNodeKind::Mapping(pairs) => crate::stack::guard(|| {
                // New pairs in front of the first one go above it together.
                let leading = pairs.iter().take_while(|(key, _)| key.is_added()).count();
                if leading > 0 {
                    if in_flow || node.style != NodeStyle::Block {
                        return None;
                    }
                    let first = pair_entry(pairs.get(leading)?);
                    let added: Vec<Entry<'_>> = pairs[..leading].iter().map(pair_entry).collect();
                    self.write_added_first_pairs(first, &added, column)?;
                }

                let mut before = pairs[..leading].last().map(pair_entry);
                let mut last_loaded = None;
                for pair in &pairs[leading..] {
                    let (key, value) = pair;
                    let entry = pair_entry(pair);
                    if key.is_added() {
                        if in_flow || node.style != NodeStyle::Block {
                            return None;
                        }
                        self.write_added(before?, before, entry, column)?;
                    } else {
                        if !in_flow {
                            self.move_out_comments_below(before, last_loaded, column)?;
                        }
                        if local_modified(key) {
                            self.write_modified_key(key, in_flow)?;
                        }
                        self.visit(value, Place::Value { key, column }, in_flow)?;
                        last_loaded = Some(entry);
                    }
                    before = Some(entry);
                }
                if in_flow {
                    return Some(());
                }
                self.move_out_comments_below(before, last_loaded, column)
            }),
            YamlNodeKind::Sequence(items) => crate::stack::guard(|| {
                let mut before = None;
                let mut last_loaded = None;
                for (position, item) in items.iter().enumerate() {
                    let entry = Entry {
                        key: None,
                        node: item,
                        removed: false,
                    };
                    if item.is_added() {
                        if in_flow || node.style != NodeStyle::Block {
                            return None;
                        }
                        match before {
                            Some(before) => {
                                self.write_added(before, Some(before), entry, column)?
                            }
                            None => {
                                let first =
                                    items[position + 1..].iter().find(|item| !item.is_added())?;
                                let first = Entry {
                                    key: None,
                                    node: first,
                                    removed: false,
                                };
                                self.write_added_first(first, entry, column)?;
                            }
                        }
                    } else {
                        if !in_flow {
                            self.move_out_comments_below(before, last_loaded, column)?;
                        }
                        self.visit(item, Place::Item { column }, in_flow)?;
                        last_loaded = Some(entry);
                    }
                    before = Some(entry);
                }
                if in_flow {
                    return Some(());
                }
                self.move_out_comments_below(before, last_loaded, column)
            }),
            _ => Some(()),
        }
    }

    /// Write the collection `node` as its source, without the lines of the
    /// entries in `removed`.
    fn visit_without(
        &mut self,
        node: &YamlNode,
        removed: &[RemovedEntry],
        in_flow: bool,
    ) -> Option<()> {
        if matches!(node.kind, YamlNodeKind::Sequence(_)) && node.style == NodeStyle::Flow {
            return self.write_flow_sequence(node, removed);
        }
        if in_flow || node.style != NodeStyle::Block {
            return None;
        }

        let column = node.span.column as usize;
        let mut entries = entries_in_source_order(node, removed)?;
        // Emptied, it is written as `{}` or `[]`.
        if entries.iter().all(|entry| entry.removed) {
            return None;
        }
        // A `:` with nothing in front of it gives a `?` before it its value,
        // once the entries between the two are gone.
        if entries
            .iter()
            .filter_map(|entry| entry.key)
            .any(|key| key.explicit_key || is_left_out(key))
        {
            return None;
        }
        removed_before_added(&mut entries);

        let mut before: Option<Entry<'_>> = None;
        let mut kept_before: Option<Entry<'_>> = None;
        let mut last_loaded: Option<Entry<'_>> = None;
        // New pairs in front of the first pair are written together.
        let mut written_up_to = 0;
        for (position, &entry) in entries.iter().enumerate() {
            if position < written_up_to {
                before = Some(entry);
                kept_before = Some(entry);
                continue;
            }
            if entry.removed {
                let mut lines = self.lines_of_removed(before, kept_before, entry, column)?;
                // The blank lines below a first entry go with it, as the next
                // one opens the collection then. A new item that takes its
                // place opens it instead, and the blank lines stay below that.
                // Only the first entry looks ahead: for every removed one, the
                // search would cost time quadratic in a run of them.
                if before.is_none() && is_followed_by_added(&entries[position + 1..]) {
                    lines.end = self.entry_end(entry, column)?;
                }
                self.holds_only_comments_of(lines.clone(), entry)?;
                self.skip(lines)?;
                last_loaded = Some(entry);
            } else if is_added_entry(entry) {
                if kept_before.is_some() {
                    self.write_added(before?, kept_before, entry, column)?;
                } else if before.is_some() {
                    // The old first entry is gone, and the copy stops where its
                    // lines were: the new one takes its place there, so the
                    // comments above the next entry stay with it.
                    self.write_added_in_place(entry, column)?;
                } else {
                    // A new first entry goes above the first entry that stays.
                    // Nothing went in front of it, so every entry up to that
                    // one is a new one.
                    let first = entries[position + 1..]
                        .iter()
                        .position(|entry| !entry.removed && !is_added_entry(*entry))?
                        + position
                        + 1;
                    if entry.key.is_some() {
                        self.write_added_first_pairs(
                            entries[first],
                            &entries[position..first],
                            column,
                        )?;
                        written_up_to = first;
                    } else {
                        self.write_added_first(entries[first], entry, column)?;
                    }
                }
                kept_before = Some(entry);
            } else {
                self.move_out_comments_below(kept_before, last_loaded, column)?;
                let place = match entry.key {
                    Some(key) => {
                        if local_modified(key) {
                            self.write_modified_key(key, false)?;
                        }
                        Place::Value { key, column }
                    }
                    None => Place::Item { column },
                };
                self.visit(entry.node, place, false)?;
                kept_before = Some(entry);
                last_loaded = Some(entry);
            }
            before = Some(entry);
        }
        self.move_out_comments_below(kept_before, last_loaded, column)
    }

    /// Write the flow sequence `node` as its source, without the items in
    /// `removed`, and with the items an edit added between its commas.
    ///
    /// A list laid out an item to a line gets a new item on a line of its
    /// own, in the column of the others, and loses the lines of a deleted
    /// one. Any other list gets a new item within the line, next to the item
    /// before or after it, with the separator its items have between them;
    /// a deleted item goes with the separator next to it. A list that keeps
    /// none of its own items is written anew between its brackets.
    fn write_flow_sequence(&mut self, node: &YamlNode, removed: &[RemovedEntry]) -> Option<()> {
        let source = self.source;
        let text = self.text_of(node)?;
        let open = self.in_source(text.range.start)?;
        let end = self.in_source(text.range.end)?;
        if !source.get(open..end)?.starts_with('[') || !source[..end].ends_with(']') {
            return None;
        }
        let inner = open + 1..end - 1;

        let mut entries = entries_in_source_order(node, removed)?;
        removed_before_added(&mut entries);
        let loaded: Vec<Entry<'_>> = entries
            .iter()
            .copied()
            .filter(|entry| !is_added_entry(*entry))
            .collect();
        let items = self.flow_items(&loaded, inner.clone())?;
        let layout = FlowLayout::of(source, &items, inner.end);

        // An item that stays can read differently once what stands around it
        // changes: a `---` that a cut moves to column 0, or a `?` that gets
        // a blank behind it where the bracket was. A list with such an item
        // is not written here.
        let reads_by_its_surroundings = |item: &FlowItem| {
            let text = &source.as_bytes()[item.start..item.end];
            has_marker_line(text) || has_indicator_at_an_edge(text)
        };
        let stays_fragile = loaded
            .iter()
            .zip(&items)
            .any(|(entry, item)| !entry.removed && reads_by_its_surroundings(item));
        if stays_fragile {
            return None;
        }

        // Which loaded item each entry is, and from the back: the first item
        // after an entry that stays, and whether anything stays after it.
        let mut loaded_index = Vec::with_capacity(entries.len());
        let mut count = 0;
        for entry in &entries {
            if is_added_entry(*entry) {
                loaded_index.push(None);
            } else {
                loaded_index.push(Some(count));
                count += 1;
            }
        }
        let mut kept_after = vec![None; entries.len()];
        let mut stays_after = vec![false; entries.len()];
        let (mut next_kept, mut stays) = (None, false);
        for position in (0..entries.len()).rev() {
            kept_after[position] = next_kept;
            stays_after[position] = stays;
            if !entries[position].removed {
                stays = true;
                next_kept = loaded_index[position].or(next_kept);
            }
        }

        // A list left without items, or without any of its own to write the
        // new ones next to, is written anew between its brackets. One laid
        // out an item to a line keeps its lines for the new items instead.
        let keeps_an_item = entries
            .iter()
            .any(|entry| !entry.removed && !is_added_entry(*entry));

        // Without an item of its own left, the comments that opened the list
        // are above the first new item, or without any item above its closing
        // bracket, unless an edit took them off. The source has them behind
        // its opening bracket, and is only kept while that reads the same.
        if !keeps_an_item {
            let held = match entries.iter().find(|entry| !entry.removed) {
                Some(first) => emit::written_comments(first.node).head,
                None => &[],
            };
            self.opens_as_the_source_does(held, None, &items, &inner)?;
            self.closes_as_the_source_does(node, &items, &inner)?;
        }

        if !stays || !keeps_an_item && layout.indentation.is_none() {
            let gone: Vec<Entry<'_>> = entries
                .iter()
                .copied()
                .filter(|entry| entry.removed)
                .collect();
            let only_their_comments = self
                .holds_only_comments_of_all(inner.clone(), &gone)
                .is_some();
            if only_their_comments || items.is_empty() {
                return self.write_flow_sequence_anew(
                    &entries,
                    &items,
                    inner,
                    &layout,
                    only_their_comments,
                );
            }
            // Other comments stay: a list with an item to a line loses the
            // lines of its items, and keeps them.
            layout.indentation?;
        }

        // The comments that open the list are the first entry's. Another
        // entry that is first now took them over, and the source still has
        // them where they were: the list is written here while the two are
        // the same. An edit that changed them since is for a rebuild.
        //
        // The first entry loaded with the list can have them back from one an
        // edit put in front of it and took out again. It is checked as well.
        // With an edit of its own comments on record, that edit is written
        // with it, over the comments the record says the source holds. Those
        // are checked then: a record made while a new entry in front of it
        // had the opening comments does not have them.
        let first = entries.iter().position(|entry| !entry.removed);
        if let Some(first) = first {
            let entry = entries[first];
            let held = match entry.node.source_place() {
                Some(
                    SourcePlace::Retouched { comments, .. }
                    | SourcePlace::Rewritten { comments, .. },
                ) if loaded_index[first] == Some(0) => &comments.head[..],
                _ => emit::written_comments(entry.node).head,
            };
            self.opens_as_the_source_does(held, loaded_index[first], &items, &inner)?;
        }

        let column = node.span.column as usize;
        let mut kept_before: Option<usize> = None;
        for (position, &entry) in entries.iter().enumerate() {
            let Some(index) = loaded_index[position] else {
                // A new item in front of all that stay, or in a list with
                // items that share a line, is written right in front of the
                // next one that stays. Comment lines above that one, which
                // are its own, would end up above the new item.
                let lands_at_next = kept_before.is_none() || layout.indentation.is_none();
                if let Some(next) = kept_after[position].filter(|_| lands_at_next) {
                    if !self.comment_lines_above_item(&items, next)?.is_empty() {
                        return None;
                    }
                }

                let next = kept_after[position].map(|next| &items[next]);
                let before = kept_before.map(|kept| &items[kept]);
                // A new first item took over the comments that open the
                // list, which the source has above it already.
                let head = match first == Some(position) {
                    true => HeadInSource::Yes,
                    false => HeadInSource::No,
                };
                let followed = stays_after[position];
                self.write_flow_item(entry, before, next, followed, head, &layout)?;
                continue;
            };

            let item = &items[index];
            if entry.removed {
                let cut = match layout.indentation {
                    // Its lines, and the blank and comment lines above it.
                    // Those above the first item stay: they open the list.
                    Some(_) => {
                        let start = match index.checked_sub(1) {
                            Some(before) => self.flow_line_end(&items[before]),
                            None => line_start_of(source, item.start),
                        };
                        start..self.flow_line_end(item)
                    }
                    // With the separator behind it, up to the next item, when
                    // an item that stays comes after it. The last ones go with
                    // the separator in front of them instead.
                    // The comment behind the last item of the list is its
                    // own, and goes with it.
                    None => match kept_after[position] {
                        Some(_) => item.start..items.get(index + 1)?.start,
                        None => {
                            let is_last = index + 1 == items.len();
                            let end = match is_last {
                                true => self.end_with_comment_behind(item, inner.end)?,
                                false => item.end,
                            };
                            items[index.checked_sub(1)?].end..end
                        }
                    },
                };
                // An item on a line with others, with one that stays behind
                // it, can have comment lines above it that are not in that
                // cut, but go with it: those lines are cut out as well.
                if layout.indentation.is_none() && kept_after[position].is_some() {
                    let above = self.comment_lines_above_item(&items, index)?;
                    if !above.is_empty() {
                        self.holds_only_comments_of(above.clone(), entry)?;
                        self.skip(above)?;
                    }
                }
                // The comments above the first item stay, unless an edit took
                // them off it.
                if index == 0 && lost_loaded_head(entry.node) {
                    return None;
                }

                // A comment runs to the end of its line, so only a cut over
                // lines can take one along.
                if source[cut.clone()].contains(['\n', '\r']) {
                    self.holds_only_comments_of(cut.clone(), entry)?;
                }
                self.skip(cut)?;
                continue;
            }

            self.visit(entry.node, Place::Item { column }, true)?;
            // An item to a line: every item but the last has its comma, and
            // the last one as the list had it.
            if layout.indentation.is_some() {
                let last = !stays_after[position];
                match item.comma {
                    None if !last => {
                        self.copy_up_to(item.end)?;
                        self.output
                            .extend_from_slice(layout.blanks_before_comma().as_bytes());
                        self.output.push(b',');
                    }
                    Some(comma) if last && layout.trailing_comma.is_none() => {
                        self.copy_up_to(comma)?;
                        self.copied = comma + 1;
                    }
                    _ => {}
                }
            }
            kept_before = Some(index);
        }
        Some(())
    }

    /// Write `entry`, an item an edit added to a flow sequence laid out as
    /// `layout`, given the item that stays `before` it and the first one
    /// that stays after it, `next`, among those loaded with the list.
    /// `followed` says that anything at all stays after it, and `head`
    /// whether its comment lines are in the source above it already.
    fn write_flow_item(
        &mut self,
        entry: Entry<'_>,
        before: Option<&FlowItem>,
        next: Option<&FlowItem>,
        followed: bool,
        head: HeadInSource,
        layout: &FlowLayout<'_>,
    ) -> Option<()> {
        let source = self.source;
        match layout.indentation {
            Some(indentation) => {
                // Below the line of the item before it, and below the ones a
                // delete left out there; a new first item right above the
                // line of the old first.
                let at = match (before, next) {
                    (Some(before), _) => self.copied.max(self.flow_line_end(before)),
                    (None, Some(next)) => line_start_of(source, next.start),
                    (None, None) => self.copied,
                };
                let text = self.flow_item_text(entry, indentation == 0, head)?;
                self.copy_up_to(at)?;
                self.output.push_spaces(indentation);
                self.output.extend_from_slice(&text);
                // The last item gets the comma the list ends with.
                let before_comma = match layout.trailing_comma {
                    _ if followed => Some(layout.blanks_before_comma()),
                    trailing => trailing,
                };
                if let Some(before_comma) = before_comma {
                    self.output.extend_from_slice(before_comma.as_bytes());
                    self.output.push(b',');
                }
                self.output.extend_from_slice(self.line_break.as_bytes());
            }
            None => match next {
                // In front of the item after it, which keeps the separator
                // in front of it.
                Some(next) => {
                    let opens_line = source[..next.start]
                        .chars()
                        .next_back()
                        .is_none_or(|before| matches!(before, '\n' | '\r'));
                    let text = self.flow_item_text(entry, opens_line, head)?;
                    if stands_behind_line_tab(source, next.start) {
                        return None;
                    }
                    self.copy_up_to(next.start)?;
                    self.output.extend_from_slice(&text);
                    self.output.extend_from_slice(layout.separator.as_bytes());
                }
                // Behind the item before it, and behind the items a delete
                // left out there.
                None => {
                    let opens_line = layout.separator.ends_with(['\n', '\r']);
                    let text = self.flow_item_text(entry, opens_line, head)?;
                    self.copy_up_to(self.copied.max(before?.end))?;
                    self.output.extend_from_slice(layout.separator.as_bytes());
                    self.output.extend_from_slice(&text);
                }
            },
        }
        Some(())
    }

    /// Write the flow sequence that none of `items`, the ones it was loaded
    /// with, stay in anew between its brackets, at `inner`: the items an
    /// edit added in `entries` within one line, or nothing at all.
    ///
    /// Unless `replaces_inner`, the brackets hold comments that stay, of a
    /// list that had no items: the new ones go right behind its `[` then.
    fn write_flow_sequence_anew(
        &mut self,
        entries: &[Entry<'_>],
        items: &[FlowItem],
        inner: Range<usize>,
        layout: &FlowLayout<'_>,
        replaces_inner: bool,
    ) -> Option<()> {
        let source = self.source;
        let ends_line = |text: &str| text.ends_with(['\n', '\r']);

        // The spaces inside the brackets stay around the new items (`[ a ]`),
        // and so do the line breaks. An empty list has the same spaces on both
        // sides of a new item (`[ ]`), and one that is emptied keeps those
        // behind its opening bracket. Neither has its line breaks.
        let (lead, trail) = match (items.first(), items.last()) {
            (Some(first), Some(last)) => {
                let last_end = last.comma.map_or(last.end, |comma| comma + 1);
                (inner.start..first.start, last_end..inner.end)
            }
            _ => (inner.clone(), inner.clone()),
        };
        let (lead, trail) = (&source[lead], &source[trail]);
        let is_emptied = entries.iter().all(|entry| entry.removed);
        let keeps_line_breaks = !is_emptied && !items.is_empty();
        let is_padding = |text: &str| {
            text.bytes().all(|byte| match byte {
                b' ' | b'\t' => true,
                b'\n' | b'\r' => keeps_line_breaks,
                _ => false,
            })
        };
        let is_padded = replaces_inner
            && is_padding(lead)
            && is_padding(trail)
            && (is_emptied || !opens_line_with_tab(lead));
        // New items behind a tab that opens a line: the tree lays that out.
        let behind_tab = replaces_inner && !is_emptied && opens_line_with_tab(lead);
        if behind_tab && is_padding(lead) && is_padding(trail) {
            return None;
        }
        let (lead, trail) = if is_padded { (lead, trail) } else { ("", "") };

        let mut text = Vec::new();
        for entry in entries.iter().filter(|entry| !entry.removed) {
            let in_front = if text.is_empty() {
                lead
            } else {
                layout.separator
            };
            let item = self.flow_item_text(*entry, ends_line(in_front), HeadInSource::No)?;
            self.room_for(&mut text, in_front.len() + item.len())?;
            text.extend_from_slice(in_front.as_bytes());
            text.extend_from_slice(&item);
        }

        if is_emptied {
            self.room_for(&mut text, lead.len())?;
            text.extend_from_slice(lead.as_bytes());
        } else {
            if let Some(before_comma) = layout.trailing_comma {
                self.room_for(&mut text, before_comma.len() + 1)?;
                text.extend_from_slice(before_comma.as_bytes());
                text.push(b',');
            }
            self.room_for(&mut text, trail.len())?;
            text.extend_from_slice(trail.as_bytes());
        }

        self.copy_up_to(inner.start)?;
        self.output.extend_from_slice(&text);
        if replaces_inner {
            self.copied = inner.end;
        }
        Some(())
    }

    /// The text of `entry`, an item an edit added to a flow sequence, as
    /// written between its commas. `None` for one that would not fit within
    /// a line, or has comments of its own, which need lines of their own.
    /// Comment lines above it that are in the source already (`head`) are
    /// left out of the text.
    fn flow_item_text(
        &self,
        entry: Entry<'_>,
        opens_line: bool,
        head: HeadInSource,
    ) -> Option<Vec<u8>> {
        let comments = entry.node.comments();
        if entry.key.is_some()
            || (!comments.head.is_empty() && head == HeadInSource::No)
            || comments.inline.is_some()
            || !comments.foot.is_empty()
        {
            return None;
        }

        let without_head;
        let node = match comments.head.is_empty() {
            true => entry.node,
            false => {
                let mut copy = entry.node.clone();
                copy.set_head_comments(Vec::new());
                without_head = copy;
                &without_head
            }
        };

        // What opens with a document marker is written as if it opens a
        // line, which quotes it: where the item lands can differ from where
        // the source had its neighbours, once others were cut.
        let mut text = self.emitted(emit::emit_flow_item(node, self.null_style, opens_line))?;
        if !opens_line && has_marker_line(&text) {
            text = self.emitted(emit::emit_flow_item(node, self.null_style, true))?;
        }
        if has_marker_line(&text) {
            return None;
        }
        (!text.is_empty() && !text.contains(&b'\n') && !text.contains(&b'\r')).then_some(text)
    }

    /// Whether `held`, the comment lines above the first entry of a flow
    /// sequence now, are the ones the source has for it: those between the
    /// opening bracket and the first of `items`, which open the list, and
    /// for an entry loaded with the list, as the item at `loaded` of `items`,
    /// the lines above that item as well. `inner` is what the brackets hold.
    fn opens_as_the_source_does(
        &self,
        held: &[HeadComment],
        loaded: Option<usize>,
        items: &[FlowItem],
        inner: &Range<usize>,
    ) -> Option<()> {
        let Some(first) = items.first() else {
            return Some(());
        };

        let opening = comments_in(&self.source[inner.start..first.start]);
        let own = match loaded {
            Some(index) => {
                let lines = self.comment_lines_above_item(items, index)?;
                comments_in(&self.source[lines])
            }
            None => comments_in(""),
        };

        let same = opening
            .chain(own)
            .map(|comment| (comment.text, comment.unspaced))
            .eq(held
                .iter()
                .map(|comment| (&*comment.text, comment.unspaced)));
        same.then_some(())
    }

    /// Whether the comment lines above the closing bracket of `node`, a flow
    /// sequence, are the ones the source has there: those below the line of
    /// the last of `items`, or with none, below the line of the opening
    /// bracket. `inner` is what the brackets hold.
    ///
    /// A list that lost every item it was loaded with keeps the comments that
    /// opened it there, which the source has elsewhere.
    fn closes_as_the_source_does(
        &self,
        node: &YamlNode,
        items: &[FlowItem],
        inner: &Range<usize>,
    ) -> Option<()> {
        let last_end = match items.last() {
            Some(last) => last.comma.map_or(last.end, |comma| comma + 1),
            None => inner.start,
        };
        let trail = &self.source[last_end..inner.end];
        let below = &trail[first_line(trail).len()..];

        let held = emit::written_comments(node).foot;
        let same = comments_in(below)
            .map(|comment| (comment.text, comment.unspaced))
            .eq(held
                .iter()
                .filter(|comment| comment.is_in_brackets())
                .map(|comment| (&*comment.text, comment.unspaced)));
        same.then_some(())
    }

    /// Where the items `loaded` of a flow sequence, those it was loaded with,
    /// are in the source, between its brackets at `inner`. `None` when
    /// anything but blanks, comments and a comma stands between two of them.
    fn flow_items(&self, loaded: &[Entry<'_>], inner: Range<usize>) -> Option<Vec<FlowItem>> {
        let source = self.source;
        let mut items = Vec::with_capacity(loaded.len());
        let mut at = inner.start;
        for (index, entry) in loaded.iter().enumerate() {
            let start = skip_flow_blanks(source, at);
            let text = self.text_of(entry.node)?;
            let content = self.in_source(text.range.start)?;
            let end = self.in_source(text.range.end)?;
            // Only its anchor and tag can stand in front of its text.
            let properties = source.get(start..content)?;
            if end < content
                || !properties
                    .split_whitespace()
                    .all(|token| token.starts_with(['&', '!']))
            {
                return None;
            }

            let behind = skip_flow_blanks(source, end);
            let comma = match source.as_bytes().get(behind) {
                Some(b',') => Some(behind),
                Some(b']') if behind == inner.end && index + 1 == loaded.len() => None,
                _ => return None,
            };
            at = comma.map_or(behind, |comma| comma + 1);
            items.push(FlowItem { start, end, comma });
        }

        // Nothing but blanks and comments is left for the brackets to hold.
        (skip_flow_blanks(source, at) == inner.end).then_some(items)
    }

    /// The comment lines above the deleted item at `index` of `items`, which
    /// go with it, for a list with items that share a line and an item that
    /// stays behind this one: from the first of those lines up to the line of
    /// the item. Empty without any, and for the first item, whose comments
    /// open the list.
    fn comment_lines_above_item(&self, items: &[FlowItem], index: usize) -> Option<Range<usize>> {
        let item = &items[index];
        let Some(before) = index.checked_sub(1).map(|before| &items[before]) else {
            return Some(item.start..item.start);
        };

        // Only the gap between the two is looked at: a list on one long line
        // has none of these, and is not read to its end for every item.
        let tail = before.comma.map_or(before.end, |comma| comma + 1);
        let gap = self.source.get(tail..item.start)?;
        let above = &gap[first_line(gap).len()..];
        if !above.contains('#') {
            return Some(item.start..item.start);
        }

        let line_break = match above.starts_with("\r\n") {
            true => 2,
            false => 1,
        };
        let first_line_above = item.start - above.len() + line_break;

        Some(first_line_above..line_start_of(self.source, item.start))
    }

    /// Where the cut of `item`, the last item of a flow sequence with items
    /// that share a line, ends: behind the comment on its line, in front of
    /// the `closing_bracket`, or behind the item without one. `None` with a
    /// comma between the two, which stays while the comment goes.
    fn end_with_comment_behind(&self, item: &FlowItem, closing_bracket: usize) -> Option<usize> {
        let behind = first_line(&self.source[item.end..closing_bracket]);
        if !behind.contains('#') {
            return Some(item.end);
        }

        item.comma.is_none().then_some(item.end + behind.len())
    }

    /// Where the lines of `item`, an item of a flow sequence on lines of its
    /// own, end: past the line break of the line its comma, or its last
    /// character, is on.
    fn flow_line_end(&self, item: &FlowItem) -> usize {
        let tail = item.comma.map_or(item.end, |comma| comma + 1);
        let line_end = tail + first_line(&self.source[tail..]).len();
        line_end + line_break_at(self.source, line_end).len()
    }

    /// Write the entry `entry` an edit added, below the lines of the entry
    /// `before` it, in the column of the mapping's keys or the sequence's
    /// dashes. `kept_before` is the last entry before it that stays, which
    /// the new lines follow.
    fn write_added(
        &mut self,
        before: Entry<'_>,
        kept_before: Option<Entry<'_>>,
        entry: Entry<'_>,
        column: usize,
    ) -> Option<()> {
        let source = self.source;

        // Right below another new entry, where that one ended the copy.
        let at = if is_added_entry(before) {
            self.copied
        } else {
            if before
                .key
                .is_some_and(|key| key.explicit_key || is_left_out(key))
            {
                return None;
            }
            let at = self.entry_end(before, column)?;
            // A new block scalar above can have taken the blank and comment
            // lines below it along: the new entry follows those.
            if self.copied > at {
                if !only_blank_and_comment_lines(&source[at..self.copied]) {
                    return None;
                }
                self.copied
            } else {
                at
            }
        };

        // The blank lines below a text that keeps its line breaks are its own.
        if let Some(kept) = kept_before.filter(|kept| !is_added_entry(*kept)) {
            if self.text_of(kept.node)?.keeps_line_breaks {
                return None;
            }
        }
        // A line of only blanks below a block scalar can be text of its own,
        // that of the entry above or of the new one. The new lines go below
        // those, so the lines of the scalar above stay together.
        // A new text that reads the line breaks behind it as its own would
        // take any blank line below it along: it goes below them all then.
        let below = self.blank_lines_below(at);
        let ends_in_block_scalar = kept_before
            .is_some_and(|kept| may_end_in_block_scalar(kept.node))
            || may_end_in_block_scalar(entry.node);
        let at = if below.has_blanks && ends_in_block_scalar || reads_on_behind_it(entry.node) {
            below.end
        } else {
            at
        };

        // An indented comment line below a new block scalar would read as
        // more of its text. The lines up to `below.end` are blank, so the
        // search starts there. Comment lines right below the new entry move
        // out to its column; any other such line refuses the edit.
        let mut comments = below.end..below.end;
        if may_end_in_block_scalar(entry.node)
            && comment_indented_past(&source[below.end..], column)
        {
            comments = self.deeper_comment_lines(below.end, column);
            if comments.is_empty() || at != below.end {
                return None;
            }
        }

        self.copy_up_to(at)?;

        // A file can end without a line break: the new entry then comes on a
        // line of its own, which ends the file the same way.
        let ends_without_break = at == source.len() && !source.ends_with(['\n', '\r']);
        // Without its last line break, a block scalar that reads the line
        // breaks behind it as its own would lose one: the file ends in a line
        // break then.
        let keeps_last_line_break = ends_without_break && reads_on_behind_it(entry.node);
        if ends_without_break && !self.output.ends_with(b"\n") && !self.output.ends_with(b"\r") {
            self.output.extend_from_slice(self.line_break.as_bytes());
        }
        let text = self.added_text(entry, column)?;
        // A `|+` text copied from the end of its file can come without its
        // last line break, which the line break written here would add to it.
        // One copied from a `\r` source ends in its own `\r`.
        if !text.ends_with(b"\n") && !text.ends_with(b"\r") {
            return None;
        }
        let last_line_break = if ends_without_break && !keeps_last_line_break {
            ""
        } else {
            self.line_break
        };
        self.push_lines(&text, last_line_break);
        self.write_comment_lines_at(comments, column)
    }

    /// Move the comment lines below `last`, the entry written last, out to
    /// `column`, that of the entries, when they would read as comments that end
    /// it. That is so for lines further in than the entries, below a new block
    /// collection where none was: they are above the entry that follows, or
    /// end the collection the entries are in. `last_loaded` is the last entry
    /// up to there that the source holds.
    fn move_out_comments_below(
        &mut self,
        last: Option<Entry<'_>>,
        last_loaded: Option<Entry<'_>>,
        column: usize,
    ) -> Option<()> {
        let (Some(last), Some(last_loaded)) = (last, last_loaded) else {
            return Some(());
        };
        let is_new = match last.node.source_place() {
            Some(SourcePlace::Replacing(text)) => !text.is_block_collection,
            _ => is_added_entry(last),
        };
        if !is_new || !last.node.is_filled_block_collection() {
            return Some(());
        }

        // A block scalar at its end has moved them out already.
        let Some(end) = self.entry_end(last_loaded, column) else {
            return Some(());
        };
        if self.copied > end {
            return self.no_deeper_comments_below_blank_lines(self.copied, column);
        }
        let comments_start = end + blank_lines_at(self.source, end);
        let comments = self.deeper_comment_lines(comments_start, column);

        self.no_deeper_comments_below_blank_lines(comments.end, column)?;
        self.write_comment_lines_at(comments, column)
    }

    /// `None` when more comment lines further in than `column` follow the run
    /// that ends at `run_end`, below blank lines. Only that run is moved out:
    /// the others would stay where they are, and read as comments that end the
    /// new collection. The rebuild moves them all.
    fn no_deeper_comments_below_blank_lines(&self, run_end: usize, column: usize) -> Option<()> {
        let next_start = run_end + blank_lines_at(self.source, run_end);
        let more_follow =
            next_start > run_end && !self.deeper_comment_lines(next_start, column).is_empty();

        (!more_follow).then_some(())
    }

    /// Write the item `entry` an edit added to a sequence in front of all of
    /// its items, on lines of its own right above the dash of `first`, the
    /// first item that stays. The comments and blank lines above that dash
    /// open the sequence, and stay above the new item.
    fn write_added_first(
        &mut self,
        first: Entry<'_>,
        entry: Entry<'_>,
        column: usize,
    ) -> Option<()> {
        if entry.key.is_some() {
            return None;
        }

        let start = self.entry_start(first, column)?;
        let line_start = start - blanks_before(self.source, start);
        let text = self.added_text(entry, column)?;
        // A `|+` text copied from the end of its file can come without its
        // last line break; the dash line below would read on into it.
        if !text.ends_with(b"\n") && !text.ends_with(b"\r") {
            return None;
        }

        self.copy_up_to(line_start)?;
        self.push_lines(&text, self.line_break);
        Some(())
    }

    /// Write the pairs `added` an edit added to a mapping in front of all of
    /// its pairs, right above the key of `first`, the first pair that stays.
    ///
    /// The comments and blank lines above that key open the mapping, and
    /// stay above the new pairs. A key that shares its line with the dash of
    /// a sequence item (`- a: 1`) gives that place to the first new pair,
    /// and goes on a line of its own below the new ones, in the column the
    /// keys are in.
    fn write_added_first_pairs(
        &mut self,
        first: Entry<'_>,
        added: &[Entry<'_>],
        column: usize,
    ) -> Option<()> {
        let key = first.key?;
        let mut text = Vec::new();
        for &entry in added {
            let pair = self.added_text(entry, column)?;
            // A block scalar copied from the end of its file can come without
            // its last line break; the next line would read on into it. Each
            // pair is checked, as the next one would hide it in the whole.
            if !pair.ends_with(b"\n") && !pair.ends_with(b"\r") {
                return None;
            }
            self.room_for(&mut text, pair.len())?;
            text.extend(pair);
        }

        if let Some(start) = self.entry_start(first, column) {
            let line_start = start - blanks_before(self.source, start);
            self.copy_up_to(line_start)?;
            self.push_lines(&text, self.line_break);
            return Some(());
        }

        // The first line of the new text, its indentation left out, goes
        // where the old key starts, behind the dash.
        let start = self.key_start_behind_dash(key, column)?;
        let indentation = " ".repeat(column);
        let text = text.strip_prefix(indentation.as_bytes())?;
        if text.starts_with(b"#") {
            // A comment above the new key has no place on the dash line.
            return None;
        }
        self.copy_up_to(start)?;
        self.push_lines(text, self.line_break);
        self.output.extend_from_slice(indentation.as_bytes());
        Some(())
    }

    /// Where `key`, the first key of a mapping whose keys are in `column`,
    /// starts on the line of the dash of the sequence item the mapping is:
    /// at its anchor or tag, when it has one, as in `- &k a: 1`. Only dashes
    /// and spaces may come before it on that line, so that a line of
    /// `column` spaces in front of the key reads the same.
    fn key_start_behind_dash(&self, key: &YamlNode, column: usize) -> Option<usize> {
        if key.explicit_key || key.modified {
            return None;
        }

        let source = self.source;
        let key_offset = self.in_source(key.span.offset)?;
        let line_start = line_start_of(source, key_offset);
        let line = &source[line_start..key_offset];
        // Columns are counted without a byte order mark.
        let line = line.strip_prefix(BYTE_ORDER_MARK).unwrap_or(line);

        // The dashes come first, each with a blank behind it, as in `- - a`.
        // What follows them is the key, or its own anchor or tag, which can
        // hold a `-` of its own (`&x-y`).
        let mut opens = line.trim_start_matches(' ');
        let mut dashes = 0;
        while let Some(rest) = opens.strip_prefix('-') {
            if !rest.starts_with(' ') {
                break;
            }
            opens = rest.trim_start_matches(' ');
            dashes += 1;
        }
        let has_properties = key.anchor().is_some() || key.tag().is_some();
        if dashes == 0 || !(opens.is_empty() || has_properties && opens.starts_with(['&', '!'])) {
            return None;
        }

        let start_column = line.len() - opens.len();
        (start_column == column).then_some(key_offset - opens.len())
    }

    /// Write the entry `entry` an edit added where the copy of the source
    /// stopped, the place of the first entries an edit deleted.
    fn write_added_in_place(&mut self, entry: Entry<'_>, column: usize) -> Option<()> {
        // What follows the deleted items is what `write_added` finds below
        // an entry, and is guarded the same way: a new block scalar would
        // read blank lines or an indented comment below it as more of its
        // text. The new lines go below the blank lines, or are not written.
        let source = self.source;
        let below = self.blank_lines_below(self.copied);
        let ends_in_block_scalar = may_end_in_block_scalar(entry.node);
        let at = if below.has_blanks && ends_in_block_scalar || reads_on_behind_it(entry.node) {
            below.end
        } else {
            self.copied
        };
        if ends_in_block_scalar && comment_indented_past(&source[below.end..], column) {
            return None;
        }

        // A file can end without a line break, in the place of the deleted
        // entries: the new entry then ends the file the same way.
        let ends_without_break = at == source.len() && !source.ends_with(['\n', '\r']);
        // Blanks behind the last line break of such a file are no line to
        // write below: copied in front of the new entry, they would indent
        // it. Without its last line break, a block scalar that reads the line
        // breaks behind it as its own would lose one.
        if ends_without_break && (at > self.copied || reads_on_behind_it(entry.node)) {
            return None;
        }

        let text = self.added_text(entry, column)?;
        // The lines of the item that follows come right below it.
        if !text.ends_with(b"\n") && !text.ends_with(b"\r") {
            return None;
        }
        self.copy_up_to(at)?;
        // A byte order mark is no line of its own: the first line starts
        // right behind it.
        let opens_output = self.output.is_empty() || *self.output == *"\u{feff}".as_bytes();
        if ends_without_break
            && !opens_output
            && !self.output.ends_with(b"\n")
            && !self.output.ends_with(b"\r")
        {
            self.output.extend_from_slice(self.line_break.as_bytes());
        }
        let last_line_break = if ends_without_break {
            ""
        } else {
            self.line_break
        };
        self.push_lines(&text, last_line_break);
        Some(())
    }

    /// The text of `entry`, an entry an edit added, as the emitter lays it
    /// out at `column`: a pair, or an item with its dash, with the comments
    /// above it.
    fn added_text(&self, entry: Entry<'_>, column: usize) -> Option<Vec<u8>> {
        self.emitted(match entry.key {
            Some(key) => emit::emit_pair(key, entry.node, self.null_style, self.layout(), column),
            None => emit::emit_added_item(entry.node, self.null_style, self.layout(), column),
        })
    }

    /// The lines of the deleted entry `entry`, given the entry `before` it
    /// and the last one before it that stays, `kept_before`.
    ///
    /// They are its own lines, and the comments and blank lines above it that
    /// are its own. Those above the first entry stay, as they open the
    /// collection: the blank lines below it go instead, as the entry after it
    /// now opens it.
    fn lines_of_removed(
        &self,
        before: Option<Entry<'_>>,
        kept_before: Option<Entry<'_>>,
        entry: Entry<'_>,
        column: usize,
    ) -> Option<Range<usize>> {
        let source = self.source;
        let start = self.entry_start(entry, column)?;
        let line_start = start - blanks_before(source, start);
        let end = self.entry_end(entry, column)?;
        // A value that replaced a block took over the comments that ended
        // it, and not those that ended a block further in: such a line is
        // still below it, and went with the old value.
        let replaced_other = matches!(entry.node.source_place(), Some(SourcePlace::Replacing(_)));
        if replaced_other && indented_comment_lines(source, end, column + 1, 1) > 0 {
            return None;
        }

        let Some(before) = before else {
            return Some(line_start..end + blank_lines_at(source, end));
        };
        // The entry that stays above is what the lines below it now follow,
        // however many entries in between go.
        let kept_node = kept_before.map(|kept| kept.node);

        // What follows would read on into a text that keeps its line breaks.
        // The source only says so for its own text: a block scalar an edit
        // added at the end of the entry, at any depth, has none there.
        if let Some(node) = kept_node {
            if self.text_of(node)?.keeps_line_breaks || ends_in_added_block_scalar(node) {
                return None;
            }
        }
        let gap_start = self.entry_end(before, column)?;
        let gap = source.get(gap_start..line_start)?;
        let only_comments = gap
            .split(['\n', '\r'])
            .map(str::trim)
            .all(|line| line.is_empty() || line.starts_with('#'));
        if !only_comments {
            return None;
        }

        // A line of only blanks below a block scalar can be text of its own,
        // when it is indented further than the scalar's text. So can the
        // blanks a file ends in, with no line break after them.
        let mut below_end = end + blank_lines_at(source, end);
        if source[below_end..].trim_matches([' ', '\t']).is_empty() {
            below_end = source.len();
        }
        let blank_lines_below = &source[end..below_end];
        let has_blanks = |text: &str| {
            text.split(['\n', '\r'])
                .any(|line| !line.is_empty() && line.trim().is_empty())
        };
        if kept_node.is_some_and(may_end_in_block_scalar)
            && (has_blanks(gap) || has_blanks(blank_lines_below))
        {
            return None;
        }
        // So can a comment line that then comes right below it, indented
        // further than the entries.
        if kept_node.is_some_and(may_end_in_block_scalar)
            && comment_indented_past(&source[end..], column)
        {
            return None;
        }
        // A comment line that then comes right below a block collection,
        // indented further than the entries, would read as one that ends it.
        // It is a comment above the entry after the deleted one.
        if kept_node.is_some_and(YamlNode::is_filled_block_collection)
            && indented_comment_lines(source, end, column + 1, 1) > 0
        {
            return None;
        }
        Some(gap_start..end)
    }

    /// Whether every comment in `lines` is one of `entry`'s own, which go
    /// along with it. Any other would be lost with those lines.
    fn holds_only_comments_of(&self, lines: Range<usize>, entry: Entry<'_>) -> Option<()> {
        self.holds_only_comments_of_all(lines, &[entry])
    }

    /// Whether every comment in `lines` is the own of one of `entries`, which
    /// all go, their comments along with them.
    fn holds_only_comments_of_all(&self, lines: Range<usize>, entries: &[Entry<'_>]) -> Option<()> {
        let mut own = OwnComments::default();
        for entry in entries {
            for node in entry.key.into_iter().chain([entry.node]) {
                self.collect_own_comments(node, &mut own)?;
            }
        }
        let mut left: HashMap<&str, usize> = HashMap::new();
        for text in own.texts {
            *left.entry(text).or_default() += 1;
        }
        let in_scalars = merged(own.in_scalars);

        let text = &self.source[lines.clone()];
        let mut line_start = lines.start;
        for line in text.split_inclusive(['\n', '\r']) {
            if let Some(comment) = comment_in(line, line_start, &in_scalars) {
                let count = left.get_mut(comment.trim()).filter(|count| **count > 0)?;
                *count -= 1;
            }
            line_start += line.len();
        }
        Some(())
    }

    /// Gather the comments of `node` and of everything in it, and where its
    /// scalars hold text that a `#` in is no comment.
    fn collect_own_comments<'n>(
        &self,
        node: &'n YamlNode,
        own: &mut OwnComments<'n>,
    ) -> Option<()> {
        // A directive's content is in the file it reads. Here there is only
        // the directive, with the comments around it.
        if let Some(directive) = node.source() {
            if let Some(comments) = directive.comments.as_deref() {
                push_comment_texts(own, comments.view());
            }
            return Some(());
        }

        // A new entry has no text in the source, comments and all.
        if node.is_added() {
            return Some(());
        }

        // The source holds the comments it was loaded with.
        let comments = match node.source_place() {
            Some(
                SourcePlace::Retouched {
                    comments: loaded, ..
                }
                | SourcePlace::Rewritten {
                    comments: loaded, ..
                },
            ) => loaded.view(),
            _ => node.comments(),
        };
        push_comment_texts(own, comments);

        match node.source_place() {
            // What it holds now was never in the source; what was there went.
            // A `#` in that text can be a comment the tree gave to another
            // node, which no longer says where its own text ended.
            Some(SourcePlace::Replacing(text) | SourcePlace::Rewritten { text, .. }) => {
                let replaced = self.in_source(text.range.start)?..self.in_source(text.range.end)?;
                if self.source.get(replaced.clone())?.contains('#') {
                    return None;
                }
                own.in_scalars.push(replaced);
                return Some(());
            }
            Some(SourcePlace::WithoutEntries { removed, .. }) => {
                for entry in removed.iter() {
                    for gone in entry.key.iter().chain([&entry.node]) {
                        crate::stack::guard(|| self.collect_own_comments(gone, own))?;
                    }
                }
            }
            // An added entry is never kept once deleted: it has no lines.
            Some(SourcePlace::Added | SourcePlace::Retouched { .. }) | None => {}
        }

        match &node.kind {
            YamlNodeKind::Mapping(pairs) => {
                for (key, value) in pairs {
                    // A new pair has no text in the source, its value
                    // included: the mark is on its key.
                    if key.is_added() {
                        continue;
                    }
                    crate::stack::guard(|| self.collect_own_comments(key, own))?;
                    crate::stack::guard(|| self.collect_own_comments(value, own))?;
                }
            }
            YamlNodeKind::Sequence(items) => {
                for item in items {
                    crate::stack::guard(|| self.collect_own_comments(item, own))?;
                }
            }
            YamlNodeKind::Scalar(_, ScalarStyle::Plain) => {}
            YamlNodeKind::Scalar(..) => {
                let text = self.text_of(node)?;
                own.in_scalars
                    .push(self.in_source(text.range.start)?..self.in_source(text.range.end)?);
            }
            YamlNodeKind::Alias(_) | YamlNodeKind::Null => {}
        }
        Some(())
    }

    /// Where `entry` starts: its key or its dash, first on its line.
    fn entry_start(&self, entry: Entry<'_>, column: usize) -> Option<usize> {
        let source = self.source;
        let start = match entry.key {
            Some(key) => {
                if key.modified {
                    return None;
                }
                self.key_start(key)?
            }
            None => {
                let text = self.text_of(entry.node)?;
                let mut value_start = self.in_source(text.range.start)?;
                // An empty item sits at its dash.
                if text.range.is_empty() && source[value_start..].starts_with('-') {
                    value_start += 1;
                }
                find_dash(source, value_start, column)?
            }
        };
        starts_line(source, start).then_some(start)
    }

    /// Where the line of `key` starts to hold more than blanks: at the key,
    /// or at an anchor or tag in front of it.
    fn key_start(&self, key: &YamlNode) -> Option<usize> {
        if key.explicit_key {
            return None;
        }

        let source = self.source;
        let start = self.in_source(key.span.offset)?;
        // The key's own anchor or tag can stand in front of it. A byte order
        // mark opening the text is no part of the line, and stays first.
        let mut line_start = start - first_line_before(source, start).len();
        if source[line_start..start].starts_with(BYTE_ORDER_MARK) {
            line_start += BYTE_ORDER_MARK.len_utf8();
        }
        let before = source[line_start..start].trim();
        let has_properties = key.anchor().is_some() || key.tag().is_some();
        if !(before.is_empty() || has_properties && before.starts_with(['&', '!'])) {
            return None;
        }

        let start = line_start + blanks_at(source, line_start);
        starts_line(source, start).then_some(start)
    }

    /// Where the lines of `entry` end: past the line break of its last line,
    /// and past the comment lines below that which end the block collection
    /// it holds. `column` is that of the entries of the collection it is in.
    fn entry_end(&self, entry: Entry<'_>, column: usize) -> Option<usize> {
        let end = self.entry_content_end(entry)?;
        Some(end + self.foot_lines_below(entry, end, column))
    }

    /// The length of the comment lines from `end` on, where the content of
    /// `entry` ends, that are indented into the block collection it holds.
    /// The composer reads those as comments that end that collection, or one
    /// that ends in it (see `claim_foot_comments`): they follow its last
    /// entry, at its column or further in, and further in than the entries
    /// around it, at `column`. The blank lines above them are theirs too.
    ///
    /// A value that replaced another has no column to go by. It took over the
    /// comments that ended the old one, which stand below it as the emitter
    /// writes them, or it is not written here (see
    /// [`foot_comments_stay`](Self::foot_comments_stay)).
    fn foot_lines_below(&self, entry: Entry<'_>, end: usize, column: usize) -> usize {
        let node = entry.node;
        if matches!(node.source_place(), Some(SourcePlace::Replacing(_))) {
            let own = below_foot_comments(node).count();
            return indented_comment_lines(self.source, end, column, own);
        }
        if !node.is_filled_block_collection() {
            return 0;
        }

        // A list at the column of its key (`a:` above `- 1`) takes no comment
        // itself: only a block its last item holds does, from its own column on.
        let node_column = node.span.column as usize;
        let floor = if node_column > column {
            node_column
        } else {
            match node.last_block_entry() {
                Some(inner) => inner.span.column as usize,
                None => return 0,
            }
        };
        indented_comment_lines(self.source, end, floor, usize::MAX)
    }

    /// Where the content of `entry` ends: past the line break of its last
    /// line, the comments that end it left out.
    fn entry_content_end(&self, entry: Entry<'_>) -> Option<usize> {
        let source = self.source;
        let text = self.text_of(entry.node)?;
        let start = self.in_source(text.range.start)?;
        let end = self.in_source(text.range.end)?;
        let mut content_end =
            start + length_without_last_line_break(source.get(start..end)?, text.keeps_line_breaks);
        if let Some(key) = entry.key {
            content_end = content_end.max(self.in_source(key.end_offset)?);
        }

        // Only a comment can follow it on its line.
        let rest = first_line(&source[content_end..]);
        let follows = rest.trim_start_matches([' ', '\t']);
        if !follows.is_empty() && !follows.starts_with('#') {
            return None;
        }
        let line_end = content_end + rest.len();
        Some(line_end + line_break_at(source, line_end).len())
    }

    /// The source text of `node`. `None` when an edit changed it in a way
    /// that leaves its text unknown, and for the content of a directive: the
    /// place it keeps is in the file the directive reads, not in this one.
    fn text_of(&self, node: &YamlNode) -> Option<ReplacedText> {
        if node.source().is_some() {
            return None;
        }
        match node.source_place() {
            Some(place) => place.text().cloned(),
            None => node.unedited_text(),
        }
    }

    /// Write the comments, anchor and tag of `node`, whose `text` is as it
    /// was loaded, in the place of the `loaded` comments and the anchor and
    /// tag of `text`, which the source still holds. Those that did not change
    /// stay as they are written.
    fn write_retouched(
        &mut self,
        node: &YamlNode,
        text: &ReplacedText,
        loaded: &Comments,
        place: Place<'_>,
        in_flow: bool,
    ) -> Option<()> {
        let comments = node.comments();
        let head_changed = !same_head_lines(comments.head, &loaded.head);
        let inline_changed = comments.inline != loaded.inline.as_deref();
        let foot_changed = !same_foot_lines(comments.foot, &loaded.foot);

        // A comment above a closing bracket spreads the collection over
        // lines, which it may not be written on.
        let mut feet = comments.foot.iter().chain(&loaded.foot);
        if foot_changed && feet.any(|comment| comment.is_in_brackets()) {
            return None;
        }

        // In a flow collection, what follows on a line can be more of it.
        // An empty value has no line of its own to write them around.
        if (head_changed || inline_changed || foot_changed) && (in_flow || text.range.is_empty()) {
            return None;
        }
        self.schedule_property_edits(node, text, place, in_flow)?;
        // A block collection, and a value below a comment on the line of
        // its key (`key: # note`), have that comment on the line above them.
        let on_line_above = node.is_filled_block_collection() || loaded.inline_before_value;

        // An item's comment lines are above its dash, a collection's are
        // below the line of its key: write them in the order of the source.
        let head_first = matches!(place, Place::Item { .. });
        if inline_changed && on_line_above && !head_first {
            self.write_comment_above(node, text, loaded, place)?;
        }
        if head_changed {
            let line_start = self.head_line(node, place)?;
            self.write_comment_lines_above(line_start, &loaded.head, comments.head)?;
        }
        if inline_changed && on_line_above && head_first {
            self.write_comment_above(node, text, loaded, place)?;
        }
        self.visit_entries(node, in_flow)?;
        if inline_changed && !on_line_above {
            self.write_comment_behind(node, text)?;
        }
        if foot_changed {
            self.write_foot(node, loaded, place)?;
        }
        self.write_properties_due()
    }

    /// Write the changes to `key`, which stays the key of its entry: a new
    /// text, which only the upgrade gives a key, or new comments above it.
    fn write_modified_key(&mut self, key: &YamlNode, in_flow: bool) -> Option<()> {
        match key.source_place() {
            Some(SourcePlace::Replacing(replaced)) => {
                self.write_replaced_key(key, replaced, in_flow)
            }
            _ => self.write_key_comments(key, in_flow),
        }
    }

    /// Write `key`, a scalar in the place of the one it was loaded as, over
    /// that one's text. Its anchor, tag, comments and `:` stay as they are.
    fn write_replaced_key(
        &mut self,
        key: &YamlNode,
        replaced: &ReplacedText,
        in_flow: bool,
    ) -> Option<()> {
        if !matches!(key.kind, YamlNodeKind::Scalar(..)) {
            return None;
        }
        let start = self.in_source(replaced.range.start)?;
        let end = self.in_source(replaced.range.end)?;
        let text = self.emitted(emit::emit_key_text(key, self.null_style, in_flow))?;

        // An empty key has no text to write over, and a key on more than
        // one line, old or new, would have to be laid out anew. A block
        // scalar's text holds the line break that ends it.
        let old_text = &self.source[start..end];
        let multiline = old_text.contains(['\n', '\r']) || text.contains(&b'\n');
        if start == end || text.is_empty() || multiline {
            return None;
        }

        // A quoted key can touch a `:` with text behind it (`{"a":1}`,
        // `{"a" :1}`). Any other key would run on into it, and is rebuilt
        // with a space. A plain scalar never starts with a quote.
        let after_key = self.source[end..].trim_start_matches([' ', '\t']);
        let after_colon = after_key.strip_prefix(':');
        let touches_colon = after_colon
            .is_some_and(|rest| !rest.is_empty() && !rest.starts_with([' ', '\t', '\n', '\r']));
        if touches_colon && !matches!(text.first(), Some(b'"' | b'\'')) {
            return None;
        }

        // A longer key, like one the upgrade quotes, can grow past what an
        // implicit key may be. The rebuild writes such a key as an explicit
        // `? key`.
        if !key.explicit_key {
            let new_length = String::from_utf8_lossy(&text).chars().count();
            if self.implicit_key_length(key, start..end, new_length)? > MAX_IMPLICIT_KEY_CHARS {
                return None;
            }
        }

        self.copy_up_to(start)?;
        self.output.extend_from_slice(&text);
        self.copied = end;
        Some(())
    }

    /// How long the implicit key `key`, its text at `range` in the source, is
    /// with a text `new_length` characters long, as the scanner counts it:
    /// from its first property through the blanks before its `:`, line
    /// breaks included, as a flow key can spread over lines. `None` when its
    /// properties are not found right in front of it.
    fn implicit_key_length(
        &self,
        key: &YamlNode,
        range: Range<usize>,
        new_length: usize,
    ) -> Option<usize> {
        let source = self.source;
        let mut properties = Vec::with_capacity(2);
        if let Some(anchor) = key.anchor() {
            properties.push(format!("&{anchor}"));
        }
        if let Some(tag) = key.tag() {
            properties.push(tag.written().to_owned());
        }

        // The properties stand in front of the key in either order.
        let mut key_start = range.start;
        while !properties.is_empty() {
            let before = source[..key_start].trim_end_matches([' ', '\t', '\n', '\r']);
            let found = properties
                .iter()
                .position(|property| before.ends_with(property.as_str()))?;
            key_start = before.len() - properties.swap_remove(found).len();
        }

        let after = &source[range.end..];
        let blanks = after.len() - after.trim_start_matches([' ', '\t', '\n', '\r']).len();
        let around =
            source[key_start..range.start].chars().count() + after[..blanks].chars().count();
        Some(around + new_length)
    }

    /// Write the comments above `key`, the only ones of a key that are
    /// written anew. Any other change to its comments rebuilds the document.
    fn write_key_comments(&mut self, key: &YamlNode, in_flow: bool) -> Option<()> {
        let Some(SourcePlace::Retouched {
            comments: loaded,
            text,
        }) = key.source_place()
        else {
            return None;
        };
        let comments = key.comments();
        if in_flow
            || comments.inline != loaded.inline.as_deref()
            || !same_foot_lines(comments.foot, &loaded.foot)
            || key.anchor() != text.anchor.as_deref()
            || key.tag() != text.tag.as_ref()
        {
            return None;
        }

        let start = self.key_start(key)?;
        let line_start = start - blanks_before(self.source, start);
        self.write_comment_lines_above(line_start, &loaded.head, comments.head)
    }

    /// Where the line starts that the comments above `node` are written
    /// above: that of its dash in a sequence, or of its first entry.
    fn head_line(&self, node: &YamlNode, place: Place<'_>) -> Option<usize> {
        let start = match place {
            Place::Item { column } => {
                let dash = self.entry_start(
                    Entry {
                        key: None,
                        node,
                        removed: false,
                    },
                    column,
                )?;
                // Those below its dash are its own as well, and only the
                // ones above are written anew.
                if has_comment_lines_below_introducer(self.source, dash + 1) {
                    return None;
                }
                dash
            }
            // The value of a key has its comments above that key, but for a
            // collection, whose first entry has them.
            Place::Value { .. } | Place::Root if node.is_filled_block_collection() => {
                let column = node.span.column as usize;
                let first = match &node.kind {
                    YamlNodeKind::Mapping(pairs) => {
                        let (key, value) = pairs.first()?;
                        Entry {
                            key: Some(key),
                            node: value,
                            removed: false,
                        }
                    }
                    YamlNodeKind::Sequence(items) => Entry {
                        key: None,
                        node: items.first()?,
                        removed: false,
                    },
                    _ => return None,
                };
                self.entry_start(first, column)?
            }
            Place::Root => {
                let start = self.in_source(self.text_of(node)?.range.start)?;
                if !starts_line(self.source, start) {
                    return None;
                }
                start
            }
            Place::Value { .. } => return None,
        };
        Some(start - blanks_before(self.source, start))
    }

    /// Write `new`, comment lines in place of `old`, the ones right above
    /// `line_start`, which are in the source as loaded. Blank lines around
    /// them stay.
    fn write_comment_lines_above(
        &mut self,
        line_start: usize,
        old: &[HeadComment],
        new: &[HeadComment],
    ) -> Option<()> {
        if old
            .iter()
            .chain(new)
            .any(|comment| comment.below_introducer)
        {
            return None;
        }

        // Its own are the ones closest to it. Above them can be the comments
        // that end the collection of the entry before.
        let mut lines = comment_lines_above(self.source, line_start);
        let others = lines.len().saturating_sub(old.len());
        lines.drain(..others);
        let old_texts = old.iter().map(|comment| &*comment.text);
        let lines_texts = lines.iter().map(|(_, text)| *text);
        if !old_texts.map(str::trim).eq(lines_texts) {
            return None;
        }

        let indentation = self.indentation_at(line_start)?;
        let comments: Vec<_> = new.iter().map(HeadComment::written).collect();
        let written = match (lines.first(), lines.last()) {
            (Some((first, _)), Some((last, _))) => first.start..last.end,
            _ => line_start..line_start,
        };
        // Without the comments, the blank lines below them would follow what
        // is above, and a block scalar there would read them as its own.
        if new.is_empty() && written.end < line_start {
            return None;
        }
        self.copy_up_to(written.start)?;
        self.push_comment_lines(&comments, indentation, self.line_break);
        self.copied = written.end;
        Some(())
    }

    /// Write the comment that ends the collection or document `node` in the
    /// place of the `loaded` one, below its last line.
    fn write_foot(&mut self, node: &YamlNode, loaded: &Comments, place: Place<'_>) -> Option<()> {
        let text = self.text_of(node)?;
        // Its last line breaks would read on into the comment.
        if text.keeps_line_breaks {
            return None;
        }

        let source = self.source;
        let end = self.entry_content_end(Entry {
            key: None,
            node,
            removed: false,
        })?;
        // In the middle of a document, the comments that end the block its
        // last entry holds come first, further in. Then its own, and then
        // the comments above the next entry.
        let mut lines = comment_lines_below(source, end);
        let mut own_start = end;
        if !place_is_root(place) {
            if let Some(inner) = node.last_block_entry() {
                // Where an edit left that block is not known.
                if inner.source_place().is_some() {
                    return None;
                }
                let inner_column = inner.span.column as usize;
                let deeper = lines
                    .iter()
                    .take_while(|(line, _)| blanks_at(source, line.start) >= inner_column)
                    .count();
                if let Some((last_deeper, _)) = lines.drain(..deeper).next_back() {
                    own_start = last_deeper.end;
                }
            }
            lines.truncate(loaded.foot.len());
        }
        let lines_texts = lines.iter().map(|(_, text)| *text);
        if !loaded
            .foot
            .iter()
            .map(|comment| comment.text.trim())
            .eq(lines_texts)
        {
            return None;
        }
        let below_end = lines.last().map_or(own_start, |(last, _)| last.end);
        let mut below_end = below_end + blank_lines_at(source, below_end);
        // So are the blanks a file ends in, with no line break after them.
        if source[below_end..].trim_matches([' ', '\t']).is_empty() {
            below_end = source.len();
        }
        // What follows the comment at the end of a document, like a `...`
        // and comments behind it, reads as more of it.
        if place_is_root(place) && !source[below_end..].trim().is_empty() {
            return None;
        }
        // A line of only blanks below a block scalar can be text of its own,
        // and a comment in its column can be, at the root.
        if may_end_in_block_scalar(node) {
            let has_blanks = source[end..below_end.max(end)]
                .split(['\n', '\r'])
                .any(|line| !line.is_empty() && line.trim().is_empty());
            let is_block_scalar = matches!(
                node.kind,
                YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded)
            );
            if has_blanks || is_block_scalar && place_is_root(place) {
                return None;
            }
        }

        let indentation = match place {
            Place::Root if !node.is_filled_block_collection() => 0,
            _ => node.span.column as usize,
        };
        let comments: Vec<_> = node
            .comments()
            .foot
            .iter()
            .map(FootComment::written)
            .collect();
        // Without the comments, the blank lines above them go as well, but for
        // those the source of a block scalar ends in.
        let blank_lines_go = comments.is_empty() && blank_above_foot(&loaded.foot).count > 0;

        // Those stay here, above the blank lines of whatever follows, where
        // the rebuild writes only the latter. So that writes this one.
        let ends_in_scalar_blanks = blank_lines_at(source, own_start) > 0 && !blank_lines_go;
        if comments.is_empty() && ends_in_scalar_blanks {
            return None;
        }
        let written = match (lines.first(), lines.last()) {
            (_, Some((last, _))) if blank_lines_go => own_start..last.end,
            (Some((first, _)), Some((last, _))) => first.start..last.end,
            _ => own_start..own_start,
        };
        // With its comments gone, what the node ends in has the line below
        // them right below it. Block scalar text takes in a comment there
        // that is indented further than the removed ones were.
        let bares_last_line = comments.is_empty() && !written.is_empty();
        if bares_last_line
            && may_end_in_block_scalar(node)
            && comment_indented_past(&source[written.end..], indentation)
        {
            return None;
        }
        self.copy_up_to(written.start)?;

        // A file can end without a line break: the comment then comes on a
        // line of its own, which ends the file the same way.
        let ends_without_break = written.end == source.len() && !source.ends_with(['\n', '\r']);
        if !ends_without_break {
            self.push_comment_lines(&comments, indentation, self.line_break);
        } else if lines.is_empty() {
            if !comments.is_empty() {
                self.output.extend_from_slice(self.line_break.as_bytes());
                self.push_comment_lines(&comments, indentation, "");
            }
        } else if comments.is_empty() {
            // The line break above the comment would end the file then.
            return None;
        } else {
            self.push_comment_lines(&comments, indentation, "");
        }
        self.copied = written.end;
        Some(())
    }

    /// Write the comment on the line above `node`: behind its key, or its
    /// dash, and their anchor or tag.
    fn write_comment_above(
        &mut self,
        node: &YamlNode,
        text: &ReplacedText,
        loaded: &Comments,
        place: Place<'_>,
    ) -> Option<()> {
        let source = self.source;
        let introducer_end = self.introducer_end(node, place)?;

        // Only the anchor and tag of the node can sit between the two.
        let rest = first_line(&source[introducer_end..]);
        let comment_start = comment_start_in(rest).unwrap_or(rest.len());
        let properties = &rest[..comment_start];
        if !properties
            .split_whitespace()
            .all(|token| token.starts_with(['&', '!']))
        {
            return None;
        }

        // A comment on the value's own line takes the place of this one
        // when read, so this one has to be the comment it was loaded with,
        // and the value's line must have none, even one with the same text.
        let on_line = comment_text(&rest[comment_start..]).flatten();
        if on_line != loaded.inline.as_deref().map(str::trim) {
            return None;
        }
        if !node.is_filled_block_collection() {
            let comment_at = self.comment_place(node, text)?;
            let behind_value = first_line(&source[comment_at..]);
            if behind_value
                .trim_start_matches([' ', '\t'])
                .starts_with('#')
            {
                return None;
            }
        }

        // Comment lines right below read as the node's own above it, or as
        // below its introducer when that has a comment: setting or clearing
        // the one on the line would hand them over.
        let line_end = introducer_end + rest.len();
        if on_line.is_some() != node.comments().inline.is_some()
            && has_comment_lines_below_introducer(source, introducer_end)
        {
            return None;
        }

        let comment_at = introducer_end + properties.trim_end_matches([' ', '\t']).len();
        self.copy_up_to(comment_at)?;
        self.push_comment_behind(node.comments().inline_written());
        self.copied = line_end;
        Some(())
    }

    /// Where the introducer of `node` ends: the `:` of its key, or its dash.
    /// `None` for a root, and for an introducer not found in the source.
    fn introducer_end(&self, node: &YamlNode, place: Place<'_>) -> Option<usize> {
        let source = self.source;
        match place {
            Place::Value { key, .. } => {
                if key.explicit_key {
                    return None;
                }
                let key_end = self.in_source(key.end_offset)?;
                let colon = key_end + blanks_at(source, key_end);
                if !source[colon..].starts_with(':') {
                    return None;
                }
                Some(colon + 1)
            }
            Place::Item { column } => {
                let dash = self.entry_start(
                    Entry {
                        key: None,
                        node,
                        removed: false,
                    },
                    column,
                )?;
                Some(dash + 1)
            }
            Place::Root => None,
        }
    }

    /// Have the anchor and tag of `node` written in the place of the ones its
    /// `text` was loaded with, once the copy gets there. `None` when the
    /// source has no safe place for them.
    fn schedule_property_edits(
        &mut self,
        node: &YamlNode,
        text: &ReplacedText,
        place: Place<'_>,
        in_flow: bool,
    ) -> Option<()> {
        let mut edits = self.property_edits(node, text, place, in_flow)?;
        if edits.is_empty() {
            return Some(());
        }

        // Those of a collection around it go first: they are further up.
        self.write_properties_due()?;
        edits.reverse();
        self.properties_due = edits;
        Some(())
    }

    /// The edits that write the anchor and tag of `node` (whose `text` is as
    /// it was loaded) over the ones `text` was loaded with, in source order:
    /// a new name or tag over the old, nothing for one that went, or a new
    /// one next to the value. A new tag goes in front of the anchor and a new
    /// anchor behind the tag, as the emitter writes them (`!t &a`).
    fn property_edits(
        &self,
        node: &YamlNode,
        text: &ReplacedText,
        place: Place<'_>,
        in_flow: bool,
    ) -> Option<Vec<PropertyEdit>> {
        let anchor_changed = node.anchor() != text.anchor.as_deref();
        let tag_changed = node.tag().map(NodeTag::written) != text.tag.as_deref();
        if !anchor_changed && !tag_changed {
            return Some(Vec::new());
        }

        let content = self.in_source(text.range.start)?;
        let tokens = self.property_tokens(node, text, place, in_flow, content)?;

        // A value written as nothing at all keeps a property to stand for it
        // in a flow collection (`[!t , a]`) or a document of its own: left
        // with none, it would be no entry, or no document.
        let bare = node.anchor().is_none() && node.tag().is_none();
        if bare && text.range.is_empty() && (in_flow || matches!(place, Place::Root)) {
            return None;
        }

        let mut edits = Vec::with_capacity(2);
        let mut new_properties = Vec::with_capacity(2);
        if tag_changed {
            match (&tokens.tag, node.tag().map(NodeTag::written)) {
                (Some(token), Some(tag)) => edits.push((token.clone(), tag.to_owned())),
                (Some(token), None) => edits.push(self.property_removal(token.clone())?),
                // In front of the anchor the source keeps.
                (None, Some(tag)) => match &tokens.anchor {
                    Some(anchor) if node.anchor().is_some() => {
                        edits.push((anchor.start..anchor.start, format!("{tag} ")));
                    }
                    _ => new_properties.push(tag.to_owned()),
                },
                (None, None) => {}
            }
        }
        if anchor_changed {
            let new = node.anchor().map(|name| format!("&{name}"));
            match (&tokens.anchor, new) {
                (Some(token), Some(new)) => edits.push((token.clone(), new)),
                (Some(token), None) => edits.push(self.property_removal(token.clone())?),
                (None, Some(new)) => new_properties.push(new),
                (None, None) => {}
            }
        }
        if !new_properties.is_empty() {
            edits.push(self.new_properties_edit(
                node,
                text,
                &tokens,
                &new_properties.join(" "),
                place,
                in_flow,
            )?);
        }

        // A new text right at a place goes in front of the one replaced
        // there, and no two may overlap.
        edits.sort_by_key(|(range, _)| (range.start, !range.is_empty()));
        let in_order = edits
            .windows(2)
            .all(|pair| pair[0].0.end <= pair[1].0.start);
        in_order.then_some(edits)
    }

    /// Where the anchor and tag `text` was loaded with are written, in front
    /// of its value at `content`. `None` when one of them is not found.
    fn property_tokens(
        &self,
        node: &YamlNode,
        text: &ReplacedText,
        place: Place<'_>,
        in_flow: bool,
        content: usize,
    ) -> Option<PropertyTokens> {
        let anchor = text.anchor.as_deref().map(|name| format!("&{name}"));
        let tag = text.tag.as_deref();
        if anchor.is_none() && tag.is_none() {
            return Some(PropertyTokens::default());
        }

        // In a block collection, only the anchor and tag, and comments, stand
        // between the key's `:` or the dash and the value.
        let introducer_end = match in_flow {
            true => None,
            false => self.introducer_end(node, place),
        };
        let Some(introducer_end) = introducer_end else {
            return self.properties_in_front(content, anchor.as_deref(), tag);
        };

        let source = self.source;
        let between = source.get(introducer_end..content)?;
        let mut found = PropertyTokens::default();
        for (line_start, line) in lines_with_offsets(between, introducer_end) {
            let comment = match line.trim_start_matches([' ', '\t']) {
                rest if rest.starts_with('#') => line.len() - rest.len(),
                _ => comment_start_in(line).unwrap_or(line.len()),
            };
            let mut at = line_start;
            for token in line[..comment].split([' ', '\t']) {
                if !token.is_empty() {
                    if !token.starts_with(['&', '!']) {
                        return None;
                    }
                    if anchor.as_deref() == Some(token) {
                        found.anchor = Some(at..at + token.len());
                    } else if tag == Some(token) {
                        found.tag = Some(at..at + token.len());
                    }
                }
                at += token.len() + 1;
            }
        }

        let complete =
            found.anchor.is_some() == anchor.is_some() && found.tag.is_some() == tag.is_some();
        complete.then_some(found)
    }

    /// Find `anchor` and `tag` (as written, `&a` and `!t`) right in front of
    /// `content`, with only blanks and line breaks between them, in either
    /// order: where a value has no `:` or dash in front of it, or is in a
    /// flow collection.
    fn properties_in_front(
        &self,
        content: usize,
        anchor: Option<&str>,
        tag: Option<&str>,
    ) -> Option<PropertyTokens> {
        let source = self.source;
        let mut found = PropertyTokens::default();
        let mut end = content;
        loop {
            let before = source[..end].trim_end_matches([' ', '\t', '\n', '\r']);
            let (is_anchor, text) = match (anchor, tag) {
                (Some(anchor), _) if found.anchor.is_none() && before.ends_with(anchor) => {
                    (true, anchor)
                }
                (_, Some(tag)) if found.tag.is_none() && before.ends_with(tag) => (false, tag),
                _ => break,
            };
            let start = before.len() - text.len();

            // A property stands apart from what is in front of it, and on a
            // line of its own above the value, it is not part of a comment.
            let apart = source[..start].chars().next_back().is_none_or(|in_front| {
                matches!(
                    in_front,
                    ' ' | '\t' | '\n' | '\r' | '[' | '{' | ',' | ':' | BYTE_ORDER_MARK
                )
            });
            let in_comment = source[before.len()..end].contains(['\n', '\r'])
                && first_line_before(source, start).contains('#');
            if !apart || in_comment {
                return None;
            }

            let token = Some(start..before.len());
            if is_anchor {
                found.anchor = token;
            } else {
                found.tag = token;
            }
            end = start;
        }

        let complete =
            found.anchor.is_some() == anchor.is_some() && found.tag.is_some() == tag.is_some();
        complete.then_some(found)
    }

    /// The edit that takes out the anchor or tag at `token`, with the blanks
    /// next to it: those behind it when more of the node follows on its
    /// line, those in front of it otherwise. Alone on its line, the line goes
    /// with it. `None` when it opens a line that holds a comment after it,
    /// which would be left as a line of its own.
    ///
    /// Only the characters right next to it are looked at, so taking out
    /// many in one long line stays quick.
    fn property_removal(&self, token: Range<usize>) -> Option<PropertyEdit> {
        let source = self.source;
        let behind = blanks_at(source, token.end);
        let follows = source[token.end + behind..].chars().next();
        if follows.is_some_and(|next| !matches!(next, '\n' | '\r' | '#')) {
            // Only properties in front of it, the value can end up first on
            // its line, where `---`, `...` and `%` read as stream syntax.
            if only_properties_before(source, token.start)
                && reads_as_stream_syntax(&source[token.end + behind..])
            {
                return None;
            }
            return Some((token.start..token.end + behind, String::new()));
        }

        let in_front = blanks_before(source, token.start);
        let line_start = token.start - in_front;
        let before = source[..line_start].chars().next_back();
        let opens_line =
            before.is_none_or(|before| matches!(before, '\n' | '\r' | BYTE_ORDER_MARK));
        if !opens_line {
            return Some((line_start..token.end, String::new()));
        }
        if follows == Some('#') {
            return None;
        }

        // Alone on its line: the line goes, with the line break that ends it,
        // or on the last line of the text, the one in front of it.
        let line_end = token.end + behind;
        let line_break = line_break_at(source, line_end).len();
        if line_break > 0 {
            return Some((line_start..line_end + line_break, String::new()));
        }
        let break_in_front = match before {
            Some('\n') if source[..line_start].ends_with("\r\n") => 2,
            Some('\n' | '\r') => 1,
            _ => return None,
        };
        Some((line_start - break_in_front..line_end, String::new()))
    }

    /// The edit that writes `properties`, an anchor or tag or both that
    /// `node` was not loaded with, next to its value (whose `text` is as it
    /// was loaded): right in front of a value on the line of its introducer,
    /// and for a block collection, which starts on a line below, on the line
    /// of its introducer behind the properties it keeps.
    fn new_properties_edit(
        &self,
        node: &YamlNode,
        text: &ReplacedText,
        tokens: &PropertyTokens,
        properties: &str,
        place: Place<'_>,
        in_flow: bool,
    ) -> Option<PropertyEdit> {
        let source = self.source;
        let content = self.in_source(text.range.start)?;
        let loaded_end = [&tokens.anchor, &tokens.tag]
            .into_iter()
            .flatten()
            .map(|token| token.end)
            .max();

        // Inside a flow collection, a new collection is written in flow,
        // whatever style it holds.
        let rewritten = matches!(node.source_place(), Some(SourcePlace::Replacing(_)));
        if in_flow || !node.is_filled_block_collection() {
            // An empty value has no place of its own on the line, but one it
            // was loaded with a property for ends where that one does.
            if text.range.is_empty() {
                if loaded_end == Some(content) {
                    return Some((content..content, format!(" {properties}")));
                }
                // One loaded with none goes right behind its key's `:` or its
                // dash, where nothing but a comment follows.
                if in_flow || loaded_end.is_some() {
                    return None;
                }
                let introducer_end = self.introducer_end(node, place)?;
                let blanks = blanks_at(source, introducer_end);
                let after = &source[introducer_end + blanks..];
                if after.starts_with('#') {
                    return Some((introducer_end..introducer_end, format!(" {properties}")));
                }
                if !(after.is_empty() || after.starts_with(['\n', '\r'])) {
                    return None;
                }
                // They take the place of the blanks that end the line, if the
                // value stays empty. A new value is written in front of those.
                let end = if rewritten {
                    introducer_end
                } else {
                    introducer_end + blanks
                };
                return Some((introducer_end..end, format!(" {properties}")));
            }

            // A pair in a flow sequence (`[k: v]`, `[[k]: v]`) has no brace
            // to put it in front of: it starts with its key, whose property
            // it would be. A new collection is written with its brackets.
            let collection = matches!(
                node.kind,
                YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_)
            );
            if collection && !rewritten && !source[content..].starts_with(['{', '[']) {
                return None;
            }
            let starts_with_key = !rewritten
                && match &node.kind {
                    YamlNodeKind::Mapping(pairs) => pairs.first().is_some_and(|(key, _)| {
                        self.in_source(key.span.offset)
                            .is_none_or(|key_start| key_start <= content)
                    }),
                    _ => false,
                };
            if starts_with_key {
                return None;
            }

            // A block value on a line below its introducer may sit in the
            // column of its key or dash (`b:\n|\n x`), where a property is
            // not allowed. In a flow collection, columns do not count, and
            // the line in front of a value can be as long as the list.
            if !in_flow {
                let column = first_line_before(source, content).len();
                if let Place::Value { column: key, .. } | Place::Item { column: key } = place {
                    if column <= key {
                        return None;
                    }
                }
            }

            // A value right behind the colon of a flow key (`{a:[]}`) needs a
            // blank in front of the property: `a:&new` would read as one
            // plain key.
            let separator = if source[..content].ends_with(':') {
                " "
            } else {
                ""
            };
            return Some((content..content, format!("{separator}{properties} ")));
        }

        // A block collection starts on a line below: its new properties go on
        // the line of its introducer, behind the ones it keeps. The root of a
        // document has none, so they go on a line of their own above it.
        if matches!(place, Place::Root) {
            if let Some(at) = loaded_end {
                return Some((at..at, format!(" {properties}")));
            }
            let line_start = content - blanks_before(source, content);
            let opens_line = source[..line_start]
                .chars()
                .next_back()
                .is_none_or(|before| matches!(before, '\n' | '\r' | BYTE_ORDER_MARK));
            return opens_line.then(|| (line_start..line_start, format!("{properties}\n")));
        }
        let introducer_end = self.introducer_end(node, place)?;
        if !source.get(introducer_end..content)?.contains(['\n', '\r']) {
            return None;
        }
        let at = loaded_end.unwrap_or(introducer_end);
        Some((at..at, format!(" {properties}")))
    }

    /// Write the anchors and tags due over their ranges of the source.
    /// `None` when the copy is past one of them already.
    fn write_properties_due(&mut self) -> Option<()> {
        while !self.properties_due.is_empty() {
            self.write_property_due()?;
        }
        Some(())
    }

    /// Write the first anchor or tag due over its range of the source.
    fn write_property_due(&mut self) -> Option<()> {
        let Some((range, text)) = self.properties_due.pop() else {
            return Some(());
        };
        self.copy_up_to(range.start)?;
        self.output.extend_from_slice(text.as_bytes());
        self.copied = range.end;
        Some(())
    }

    /// Write the comment behind `node`, whose `text` is as it was loaded, in
    /// the place of the one there.
    fn write_comment_behind(&mut self, node: &YamlNode, text: &ReplacedText) -> Option<()> {
        let source = self.source;
        let comment_at = self.comment_place(node, text)?;

        // Only a comment can follow it on its line, which goes with the
        // blanks in front of it.
        let rest = first_line(&source[comment_at..]);
        let follows = rest.trim_start_matches([' ', '\t']);
        if !follows.is_empty() && !follows.starts_with('#') {
            return None;
        }

        self.copy_up_to(comment_at)?;
        self.push_comment_behind(node.comments().inline_written());
        self.copied = comment_at + rest.len();
        Some(())
    }

    /// Where the comment behind `node`, whose `text` is as it was loaded,
    /// goes on its line: right behind the value, or behind the header of a
    /// block scalar. `None` for a value with no such place of its own.
    fn comment_place(&self, node: &YamlNode, text: &ReplacedText) -> Option<usize> {
        if text.range.is_empty() {
            return None;
        }

        let source = self.source;
        let start = self.in_source(text.range.start)?;
        let end = self.in_source(text.range.end)?;
        // A block scalar has its comment behind its header (`| # note`).
        let comment_at = match node.kind {
            YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded) => {
                let header = source.get(start..end)?;
                let indicators = header
                    .bytes()
                    .skip(1)
                    .take_while(|byte| matches!(byte, b'0'..=b'9' | b'+' | b'-'))
                    .count();
                start + 1 + indicators
            }
            // Its comment sits on the line of its key.
            YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_)
                if node.is_filled_block_collection() =>
            {
                return None;
            }
            _ => {
                let text = source.get(start..end)?;
                let value = &text[..length_without_last_line_break(text, false)];
                // A comment behind a value over more lines is no comment of
                // its own once read back.
                if value.contains(['\n', '\r']) {
                    return None;
                }
                start + value.len()
            }
        };
        Some(comment_at)
    }

    /// Write ` # comment` as the emitter does, or nothing for no comment.
    fn push_comment_behind(&mut self, comment: Option<CommentText<'_>>) {
        let Some(comment) = comment else {
            return;
        };
        self.output.push(b' ');
        emit::push_comment(&mut self.output, comment);
    }

    /// Write each of `comments` as a line indented by `indentation` spaces,
    /// each but the last ending in a line break, the last in `last_break`.
    fn push_comment_lines(
        &mut self,
        comments: &[CommentText<'_>],
        indentation: usize,
        last_break: &str,
    ) {
        for (position, comment) in comments.iter().enumerate() {
            self.output.push_spaces(indentation);
            emit::push_comment(&mut self.output, *comment);
            let line_break = if position + 1 == comments.len() {
                last_break
            } else {
                self.line_break
            };
            self.output.extend_from_slice(line_break.as_bytes());
        }
    }

    /// The spaces `line_start` starts its line with. `None` for a tab among
    /// them, which is no indentation.
    fn indentation_at(&self, line_start: usize) -> Option<usize> {
        let blanks = blanks_at(self.source, line_start);
        let indentation = &self.source[line_start..line_start + blanks];
        (!indentation.contains('\t')).then_some(blanks)
    }

    /// Leave out `lines` of the source. Those of two entries next to each
    /// other can overlap.
    fn skip(&mut self, lines: Range<usize>) -> Option<()> {
        if lines.start >= self.copied {
            self.copy_up_to(lines.start)?;
        } else if !self.skipped_last {
            return None;
        }
        self.copied = self.copied.max(lines.end);
        self.skipped_last = true;
        Some(())
    }

    fn write_replacement(
        &mut self,
        node: &YamlNode,
        replaced: &ReplacedText,
        place: Place<'_>,
        in_flow: bool,
    ) -> Option<()> {
        let old = self.old_value(node, replaced, place, in_flow)?;
        if self.ends_in_comment_of_entry(node, &old, place) {
            return None;
        }
        // Only the text of a value is written between the brackets. Comments a
        // copied one brings along have no place there.
        if in_flow && !has_comments_in_front(self.source, old.range.start, node.comments().head) {
            return None;
        }
        if !in_flow && self.needs_all_lines(node, &old, place) {
            return self.write_all_lines(node, &old, place);
        }
        if !self.foot_comments_stay(node, &old, place) {
            return None;
        }

        // Its body is laid out for where it sits, by the emitter, from the
        // key's `:` or the dash on.
        if let YamlNodeKind::Scalar(text, ScalarStyle::Literal | ScalarStyle::Folded) = &node.kind {
            if in_flow {
                return None;
            }
            let below = self.lines_below_block_scalar(text, &old, place)?;
            self.write_lines(node, replaced, &old, place)?;
            return self.write_lines_below(below, place);
        }
        // A block scalar can start below its key in a column no other value
        // can (`key:\n|\n  text`).
        let new_is_block = !in_flow && node.is_filled_block_collection();
        // A block collection is written over whole lines, which the check of
        // its last block scalar below covers.
        if !in_flow && !new_is_block && reads_on_behind_it(node) {
            return None;
        }
        let needs_own_lines = match old.form {
            OldForm::Empty | OldForm::Inline => false,
            OldForm::BlockScalar => starts_line(self.source, old.range.start),
            OldForm::BlockCollection => true,
        };
        // Its line would be left with nothing on it.
        let empties_line = old.form == OldForm::Inline
            && !in_flow
            && first_line(&self.source[old.range.end..]).trim().is_empty()
            && self
                .emitted(emit::emit_inline_value(node, self.null_style, false, false))?
                .is_empty();
        if (needs_own_lines || empties_line) && !new_is_block {
            if let Some(column) = self.column_below_comments(&old, place) {
                // An item with nothing written for it cannot keep comment
                // lines below its dash: read back, they would be the next
                // entry's. A rebuild puts them above the dash.
                let leaves_item_empty = matches!(place, Place::Item { .. })
                    && self
                        .emitted(emit::emit_inline_value(node, self.null_style, false, false))?
                        .is_empty();
                if leaves_item_empty {
                    return None;
                }

                self.schedule_property_edits(node, replaced, place, in_flow)?;
                self.write_below_comments(node, &old, column)?;
                return self.write_properties_due();
            }
        }
        if new_is_block || needs_own_lines {
            // Below a block scalar, comment lines move out to the column of the
            // entry, where they are read as the next one's. The rebuild keeps
            // the ones that end this value, also in a column of their own.
            let has_shifted_foot =
                below_foot_comments(node).any(|comment| comment.column_offset != 0);
            if has_shifted_foot && last_block_scalar_text(node).is_some() {
                return None;
            }

            // A block scalar at its end reads on through the lines below.
            let after = self.line_after(&old);
            let below = match last_block_scalar_text(node) {
                Some(text) => self.lines_below_block_scalar(text, &old, place)?,
                None => LinesBelow {
                    blanks: after..after,
                    blanks_go: false,
                    comments: after..after,
                    adds_last_line_break: false,
                },
            };

            // Written from its key's `:` or its dash on, anchor and tag too.
            self.write_lines(node, replaced, &old, place)?;
            self.write_lines_below(below, place)
        } else {
            // Its anchor and tag stay in front of it, unless they changed.
            self.schedule_property_edits(node, replaced, place, in_flow)?;
            self.write_inline(node, &old, place, in_flow)?;
            self.write_properties_due()
        }
    }

    /// Whether `node` brings what only a copy of a parsed node has: a text over
    /// several lines, or comment lines of its own above its start or below its
    /// end, further than those the source has around the old value. Or it
    /// leaves out comment lines the source has above the old value.
    fn needs_all_lines(&self, node: &YamlNode, old: &OldValue, place: Place<'_>) -> bool {
        if self.differs_in_lines_above(node, old, place) {
            return true;
        }
        if !node.is_filled_block_collection() {
            return emit::is_kept_over_lines(node);
        }
        let own = below_foot_comments(node).count();
        own > 0 && own > comment_lines_in(self.foot_lines_in_source(old, place))
    }

    /// Whether a comment that ends `node` is one the source has right below
    /// the old value, at the column of its entry. A list at the column of its
    /// key owns such a comment where it ends the document:
    ///
    /// ```yaml
    /// a:
    /// - 1
    /// # below the list
    /// ```
    ///
    /// Any other value has it further in. Left where it is, it would be there
    /// twice. A copied value has it below the comments it brought along.
    fn ends_in_comment_of_entry(&self, node: &YamlNode, old: &OldValue, place: Place<'_>) -> bool {
        if old.form != OldForm::BlockCollection || place_is_root(place) {
            return false;
        }

        // Those further in come first, and are written over.
        let further_in = self.foot_lines_in_source(old, place);
        let below = comment_lines_below(self.source, self.line_after(old) + further_in.len());
        let Some((_, first)) = below.first() else {
            return false;
        };
        below_foot_comments(node).any(|own| *first == own.text.trim())
    }

    /// Whether `node` has other comment lines between its key or dash and its
    /// start than the source has in front of the old value: more, which only
    /// a copy of a parsed node brings, or fewer, where the value that is
    /// replaced went into the new one with the lines above its first entry
    /// (`doc["k"] = [doc.node["k"]]`). Left where they are, those would be
    /// there twice.
    fn differs_in_lines_above(&self, node: &YamlNode, old: &OldValue, place: Place<'_>) -> bool {
        let own = match place {
            Place::Item { .. } => node.comments().head_below_introducer().count(),
            _ => node.comments().head_below_key().count(),
        };
        let Some((start, _)) = self.entry_text_start(old, place) else {
            return false;
        };
        own != comment_lines_below_first(&self.source[start..old.range.start])
    }

    /// Write `node` as a whole entry over all lines of the old value, with the
    /// comments that end it: `node` took those over.
    fn write_all_lines(&mut self, node: &YamlNode, old: &OldValue, place: Place<'_>) -> Option<()> {
        let (start, column) = self.entry_text_start(old, place)?;
        // A comment on the `:` of an explicit key is one the new value holds
        // above that `:`, and the line of the `:` stays: it would be there
        // twice.
        let behind_indicator = first_line(&self.source[start..old.range.start]);
        if place.has_explicit_key() && behind_indicator.trim_start().starts_with('#') {
            return None;
        }
        self.comments_above_stay(node, start, old, place)?;
        let mut entry = node.clone();
        self.keep_comments_around(start, old, place, &mut entry)?;

        let text = self.emitted_entry(&entry, place, column)?;
        let foot = self.foot_lines_in_source(old, place);
        if !self.ends_in_lines(old, foot, place) {
            return None;
        }
        let end = match foot.trim_end_matches(['\n', '\r']).len() {
            0 => old.range.end,
            foot_length => self.line_after(old) + foot_length,
        };
        // A block scalar at its end reads on through the lines below, which
        // stay as they are.
        let mut adds_last_line_break = false;
        if let Some(text) = last_block_scalar_text(node) {
            let source = self.source;
            let line_end = end + first_line(&source[end..]).len();
            let next_line = line_end + line_break_at(source, line_end).len();
            if !self.ends_block_scalar_alike_from(text, next_line, place) {
                return None;
            }
            // At the end of a file without a line break, a text ending in one
            // gives the file its last line break.
            adds_last_line_break =
                line_end == source.len() && !source.ends_with(['\n', '\r']) && text.ends_with('\n');
        }

        self.write_over_lines(&text, start, end)?;
        if adds_last_line_break {
            self.output.extend_from_slice(self.line_break.as_bytes());
        }
        Some(())
    }

    /// The text of a block entry that holds `node`, from behind its `key:` or
    /// from its dash on.
    fn emitted_entry(&self, node: &YamlNode, place: Place<'_>, column: usize) -> Option<Vec<u8>> {
        let layout = self.layout();
        self.emitted(match place {
            Place::Item { .. } => emit::emit_item(node, self.null_style, layout, column),
            _ => emit::emit_mapping_value(
                node,
                place.has_explicit_key(),
                self.null_style,
                layout,
                column,
            ),
        })
    }

    /// Where the line after the last line of `old` starts, or the end of the
    /// source when that is its last line, with no line break.
    fn line_after(&self, old: &OldValue) -> usize {
        let line_end = old.range.end + first_line(&self.source[old.range.end..]).len();
        line_end + line_break_at(self.source, line_end).len()
    }

    /// Whether the comments that ended the old value stand in the source
    /// where the emitter writes the ones the new value took over. They are not
    /// written here: the lines below a replaced value are left as they are.
    ///
    /// The new value took over the old one's own. Those of a block further in
    /// went with the old value, and a value laid out differently moves its own:
    /// a list whose dashes sit in another column, or a scalar, which has them
    /// at the column of its entry.
    fn foot_comments_stay(&self, node: &YamlNode, old: &OldValue, place: Place<'_>) -> bool {
        let (Place::Value { column, .. } | Place::Item { column }) = place else {
            return true;
        };

        // A comment is in place by its column and its text: the source can
        // write it without the blank behind its `#`. So is a blank line, by
        // where it stands between them.
        let placed = |line| {
            let content = comment_text(line);
            let column = match content {
                Some(Some(_)) => blanks_at(line, 0),
                _ => 0,
            };
            (column, content)
        };

        let in_source: Vec<_> = lines_of(self.foot_lines_in_source(old, place))
            .map(placed)
            .collect();

        let own = below_foot_comments(node).count();
        let comments_in_source = in_source
            .iter()
            .filter(|(_, content)| matches!(content, Some(Some(_))))
            .count();
        if own != comments_in_source {
            return false;
        }
        if own == 0 {
            return true;
        }

        let Some(text) = self.emitted_entry(node, place, column) else {
            return false;
        };
        let Ok(text) = std::str::from_utf8(&text) else {
            return false;
        };
        let written: Vec<_> = lines_of(text).map(placed).collect();
        written.ends_with(&in_source)
    }

    /// The lines of the source with the comments that end the old value: only
    /// a block collection has any.
    fn foot_lines_in_source(&self, old: &OldValue, place: Place<'_>) -> &str {
        let source = self.source;
        if old.form != OldForm::BlockCollection {
            return "";
        }
        let after = self.line_after(old);
        let line_start = source[..old.range.start]
            .rfind(['\n', '\r'])
            .map_or(0, |at| at + 1);
        let floor = (Self::entry_column(place) + 1).max(old.range.start - line_start);
        &source[after..after + indented_comment_lines(source, after, floor, usize::MAX)]
    }

    /// Whether the comment lines of `foot`, further in than the entry at
    /// `place`, are all ones that ended the old value. A list at the column of
    /// its key has none itself, only a block its last item holds does. Any
    /// other is a comment above the next entry:
    ///
    /// ```yaml
    /// a:
    /// - 1
    ///   # above b
    /// b: 2
    /// ```
    fn ends_in_lines(&self, old: &OldValue, foot: &str, place: Place<'_>) -> bool {
        let line_start = line_start_of(self.source, old.range.start);
        if old.range.start - line_start > Self::entry_column(place) {
            return true;
        }

        lines_of(foot)
            .filter(|line| matches!(comment_text(line), Some(Some(_))))
            .all(|line| {
                old.last_block_column
                    .is_some_and(|column| blanks_at(line, 0) >= column)
            })
    }

    /// The column of the entry at `place`: its key's, its dash's, or 0.
    fn entry_column(place: Place<'_>) -> usize {
        match place {
            Place::Root => 0,
            Place::Value { column, .. } | Place::Item { column } => column,
        }
    }

    /// The comment lines starting at `start`, each further in than
    /// `column`, the column of their entry, or indented by a tab. Below a
    /// block scalar written there, they would read as lines of its text.
    fn deeper_comment_lines(&self, start: usize, column: usize) -> Range<usize> {
        let source = self.source;

        let mut end = start;
        while end < source.len() {
            let line = first_line(&source[end..]);
            let content = line.trim_start_matches([' ', '\t']);
            let indentation = &line[..line.len() - content.len()];
            if !content.starts_with('#')
                || indentation.len() <= column && !indentation.contains('\t')
            {
                break;
            }
            end += line.len() + line_break_at(source, end + line.len()).len();
        }
        start..end
    }

    /// Write the comment `lines` of the source at `column`, each with its
    /// line break.
    fn write_comment_lines_at(&mut self, lines: Range<usize>, column: usize) -> Option<()> {
        if lines.is_empty() {
            return Some(());
        }
        self.copy_up_to(lines.start)?;

        let mut at = lines.start;
        while at < lines.end {
            let line = first_line(&self.source[at..]);
            let line_break = line_break_at(self.source, at + line.len());
            self.output.push_spaces(column);
            self.output
                .extend_from_slice(line.trim_start_matches([' ', '\t']).as_bytes());
            self.output.extend_from_slice(line_break.as_bytes());
            at += line.len() + line_break.len();
        }
        self.copied = lines.end;
        Some(())
    }

    /// How the lines right below `old` make way for a block scalar holding
    /// `text` written over it, or `None` where they can't: the scalar would
    /// read them as lines of its own. A comment line further in than the
    /// entry moves out to its column. Blank lines go along with an old block
    /// scalar, whose lines they were, and below a new text that keeps the
    /// line breaks at its end, which would take them in: its own empty lines
    /// stand in for them. Otherwise they stay, with the blanks on them taken
    /// off.
    fn lines_below_block_scalar(
        &self,
        text: &str,
        old: &OldValue,
        place: Place<'_>,
    ) -> Option<LinesBelow> {
        let after = self.line_after(old);
        let column = Self::entry_column(place);

        let comments = self.deeper_comment_lines(after, column);
        if self.ends_block_scalar_alike_from(text, comments.end, place) {
            // The last value of a file that ends without a line break: a
            // text ending in one gives the file its last line break.
            let source = self.source;
            let adds_last_line_break = comments.is_empty()
                && after == source.len()
                && !source.ends_with(['\n', '\r'])
                && text.ends_with('\n');
            return Some(LinesBelow {
                blanks: after..after,
                blanks_go: false,
                comments,
                adds_last_line_break,
            });
        }

        let blanks = after..after + blank_lines_at(self.source, after);
        if blanks.is_empty() {
            return None;
        }
        let blanks_go = old.form == OldForm::BlockScalar || keeps_line_breaks_at_end(text);

        let comments = self.deeper_comment_lines(blanks.end, column);
        if !self.ends_block_scalar_alike_from(text, comments.end, place) {
            return None;
        }
        Some(LinesBelow {
            blanks,
            blanks_go,
            comments,
            adds_last_line_break: false,
        })
    }

    /// Write the lines `below` a block scalar the way
    /// [`Self::lines_below_block_scalar`] laid out, right after its last line.
    fn write_lines_below(&mut self, below: LinesBelow, place: Place<'_>) -> Option<()> {
        if below.adds_last_line_break {
            self.output.extend_from_slice(self.line_break.as_bytes());
            return Some(());
        }
        if !below.blanks.is_empty() {
            if self.copied != below.blanks.start {
                return None;
            }
            if !below.blanks_go {
                let mut at = below.blanks.start;
                while at < below.blanks.end {
                    let blanks = blanks_at(self.source, at);
                    let line_break = line_break_at(self.source, at + blanks);
                    self.output.extend_from_slice(line_break.as_bytes());
                    at += blanks + line_break.len();
                }
            }
            self.copied = below.blanks.end;
        }
        self.write_comment_lines_at(below.comments, Self::entry_column(place))
    }

    /// Whether a block scalar holding `text`, written over the lines of an
    /// old value, ends where they do, and reads as `text`, with `next_line`
    /// the first line past it that stays. Its last line break is one of its
    /// own only where the old value's last line ends in one, as the last
    /// line of a text may not. It reads on through the blank lines below it:
    /// keeping its line breaks (`|+`), it takes them in, and a line of blanks
    /// deeper than its body is a line of it in any case. So is the next line
    /// with text on it, a comment too, where it is further in than the key or
    /// the dash at `place`: where the body starts is the emitter's to pick.
    fn ends_block_scalar_alike_from(
        &self,
        text: &str,
        mut next_line: usize,
        place: Place<'_>,
    ) -> bool {
        let source = self.source;
        // At the end of a file without a line break, the scalar's last line
        // break goes in as the file's (`adds_last_line_break`).
        if next_line == source.len() && !source.ends_with(['\n', '\r']) {
            return true;
        }

        let keeps = keeps_line_breaks_at_end(text);
        while next_line < source.len() {
            let line = first_line(&source[next_line..]);
            if !line.trim().is_empty() {
                let indentation = line.len() - line.trim_start_matches([' ', '\t']).len();
                return indentation <= Self::entry_column(place);
            }
            if keeps || !line.is_empty() {
                return false;
            }
            next_line += line.len() + line_break_at(source, next_line + line.len()).len();
        }
        true
    }

    /// Whether the value at `start` has nothing in front of it but the `:` of
    /// its key and blanks: no anchor and no tag, either of which can end in a
    /// `:` itself (`[ &x:  ]`).
    fn is_right_behind_colon(&self, start: usize, place: Place<'_>) -> bool {
        let Place::Value { key, .. } = place else {
            return false;
        };

        let behind_key = self
            .in_source(key.end_offset)
            .and_then(|key_end| self.source.get(key_end..start));
        match behind_key {
            Some(between) => between.trim_matches([' ', '\t']) == ":",
            None => self.source[..start].ends_with(':'),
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
        let text = self.emitted(emit::emit_inline_value(
            node,
            self.null_style,
            in_flow,
            opens_line,
        ))?;

        // Comments set inside a new flow collection spread it over lines.
        if text.contains(&b'\n') {
            return None;
        }

        if in_flow && stands_behind_line_tab(self.source, start) {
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
                // are only still needed ahead of a comment. Behind an anchor or
                // a tag, those in front of a closing bracket pad that bracket.
                let blanks = blanks_at(self.source, start);
                let behind = &self.source[start + blanks..];
                let pads_bracket = in_flow
                    && behind.starts_with([']', '}'])
                    && !self.is_right_behind_colon(start, place);
                if !behind.starts_with('#') && !pads_bracket {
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

        // The blanks that end the line stay behind a new value, as they do
        // on a rebuild. An empty one leaves nothing for them to be behind.
        let blanks = blanks_at(self.source, end);
        if text.is_empty() && !in_flow && line_ends_at(self.source, end + blanks) {
            self.copied += blanks;
        }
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
        let text = self.emitted(emit::emit_inline_value(node, self.null_style, false, false))?;
        let has_header_comment =
            old.form == OldForm::BlockScalar && first_line(&self.source[start..end]).contains('#');
        if text.contains(&b'\n') || has_header_comment {
            return None;
        }

        let indentation = blanks_before(self.source, start);
        self.copy_up_to(start - indentation)?;
        if !text.is_empty() {
            self.output.push_spaces(column);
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

    /// Where an entry is written over from, behind its `key:` or at its dash,
    /// and its column. `None` when more than the old value is on its line.
    fn entry_text_start(&self, old: &OldValue, place: Place<'_>) -> Option<(usize, usize)> {
        let source = self.source;
        let (start, column) = match place {
            Place::Root => return None,
            Place::Value { key, column } => {
                if key.source().is_some() {
                    return None;
                }
                let key_end = self.in_source(key.end_offset)?;
                let colon = if key.explicit_key {
                    // Behind `? key`, the `:` starts a line of its own.
                    explicit_value_indicator(source, key_end, old.range.start)?
                } else {
                    key_end + blanks_at(source, key_end)
                };
                if !source[colon..].starts_with(':') {
                    return None;
                }
                (colon + 1, column)
            }
            Place::Item { column } => {
                let dash = find_dash(source, old.range.start, column)?;
                (dash, column)
            }
        };

        let rest_of_line = first_line(&source[old.range.end..]);
        let follows = rest_of_line.trim_start_matches([' ', '\t']);
        if !follows.is_empty() && !follows.starts_with('#') {
            return None;
        }
        Some((start, column))
    }

    /// Whether the comments the emitter puts above the dash of `node`, or above
    /// the `:` of an explicit key, are there in the source. `node` is written
    /// over the source from `start` on, at that dash or behind that `:`, which
    /// leaves everything above it as it is.
    fn comments_above_stay(
        &self,
        node: &YamlNode,
        start: usize,
        old: &OldValue,
        place: Place<'_>,
    ) -> Option<()> {
        match place {
            Place::Item { .. } => self.comments_above_dash_stay(node, start),
            Place::Value { key, .. } if key.explicit_key => {
                let key_end = self.in_source(key.end_offset)?;
                self.comments_above_colon_stay(node, key_end..start, old)
            }
            Place::Value { .. } | Place::Root => Some(()),
        }
    }

    /// [`comments_above_stay`](Self::comments_above_stay) for an item with its
    /// dash at `dash`. An item left empty has the comments below its dash moved
    /// above it, where nothing is written. One behind the header of a block
    /// scalar is written there.
    fn comments_above_dash_stay(&self, node: &YamlNode, dash: usize) -> Option<()> {
        let mut above = emit::comments_above_dash(node, self.null_style);
        above.retain(|comment| !comment.behind_header);
        if above.is_empty() {
            return Some(());
        }

        let line_start = dash - first_line_before(self.source, dash).len();
        let lines = comment_lines_above(self.source, line_start);
        let in_source: Vec<&str> = lines.iter().map(|(_, text)| *text).collect();
        let above: Vec<&str> = above.iter().map(|comment| comment.text.trim()).collect();
        in_source.ends_with(&above).then_some(())
    }

    /// [`comments_above_stay`](Self::comments_above_stay) for the value of an
    /// explicit key, which `above_value` runs from the end of, past its `:`.
    /// Comments below that `:` are moved above it, where nothing is written. A
    /// new block collection has the ones above the `:` below it instead, where
    /// they would be a second time.
    fn comments_above_colon_stay(
        &self,
        node: &YamlNode,
        above_value: Range<usize>,
        old: &OldValue,
    ) -> Option<()> {
        let source = self.source;
        let in_source: Vec<&str> = lines_of(source.get(above_value.clone())?)
            .filter_map(|line| comment_text(line).flatten())
            .collect();

        // A comment behind the `:` and an anchor or tag is one above the value
        // in the tree. A value on that line has it behind it (see
        // `keep_comments_around`).
        let line = first_line(source.get(above_value.end..old.range.start)?);
        let behind_colon = comment_start_in(line).map(|at| line[at + 1..].trim());

        if node.source().is_none() && node.is_filled_block_collection() {
            let is_there = |text: &str| in_source.contains(&text) || behind_colon == Some(text);
            let head = node.comments().head;
            let any_twice = head.iter().any(|comment| is_there(comment.text.trim()));
            return (!any_twice).then_some(());
        }

        let mut above: Vec<&str> = emit::head_above_colon(node)
            .map(|comment| comment.text.trim())
            .collect();
        if let Some(kept) = above.iter().position(|text| behind_colon == Some(*text)) {
            above.remove(kept);
        }
        in_source.ends_with(&above).then_some(())
    }

    /// Have `entry` hold the comments on the lines written over from `start`
    /// through the end of `old`. `None` when they have no place in it.
    fn keep_comments_around(
        &self,
        start: usize,
        old: &OldValue,
        place: Place<'_>,
        entry: &mut YamlNode,
    ) -> Option<()> {
        // A comment between the dash and the item that is not on the dash's
        // line can be one written above the dash, which is out of reach here.
        let between = &self.source[start..old.range.start];
        let comments = entry.comments();
        if matches!(place, Place::Item { .. })
            && !comments.inline_before_value
            && !comments.head.is_empty()
            && between.contains('#')
            && comments.head_below_introducer().count() < comment_lines_below_first(between)
        {
            return None;
        }

        // A comment behind the `:` or the dash can also be one the tree gave
        // to the key (`[a]: # note`).
        keep_comment_of(first_line(between), entry)?;
        let commented_line = match old.form {
            OldForm::BlockCollection => "",
            OldForm::BlockScalar => first_line(&self.source[old.range.clone()]),
            OldForm::Empty | OldForm::Inline => first_line(&self.source[old.range.end..]),
        };
        keep_comment_of(commented_line, entry)
    }

    /// Write `node` as the emitter lays out a whole entry, over the lines of
    /// the old value: from behind its `key:`, or from its dash, through the
    /// end of its last line.
    fn write_lines(
        &mut self,
        node: &YamlNode,
        replaced: &ReplacedText,
        old: &OldValue,
        place: Place<'_>,
    ) -> Option<()> {
        let source = self.source;
        let explicit_key = place.has_explicit_key();
        let (start, column) = self.entry_text_start(old, place)?;
        let rest_of_line = first_line(&source[old.range.end..]);

        // The comments below the last entry stay in the source.
        let mut entry = node.clone();
        let mut foot = entry.take_foot_comments();
        foot.retain(|comment| comment.is_in_brackets());
        entry.set_foot_comments(foot);

        // One block collection for another: the lines between the key and the
        // first entry stay as well.
        let keeps_lines_between = matches!(place, Place::Value { .. })
            && old.form == OldForm::BlockCollection
            && node.is_filled_block_collection()
            && starts_line(source, old.range.start);
        if keeps_lines_between {
            // The line of its key stays too, with the anchor and tag on it.
            self.schedule_property_edits(node, replaced, place, false)?;
            entry.set_head_comments(Vec::new());
            // Properties on a line of their own are among the lines that stay,
            // so the text has them on the line of the key, which is cut off.
            entry.set_properties_below_introducer(false);
            entry.forget_properties_text();
            drop_blanks_above_value(&mut entry);
            let text = self.emitted(emit::emit_mapping_value(
                &entry,
                explicit_key,
                self.null_style,
                self.layout(),
                column,
            ))?;
            let key_line_end = text.iter().position(|&byte| byte == b'\n')?;
            let first_entry = old.range.start - blanks_before(source, old.range.start);
            return self.write_over_lines(&text[key_line_end + 1..], first_entry, old.range.end);
        }

        // Comment lines between the key or the dash and the value are the
        // source's alone: they stay, and so do the anchor and tag in front of
        // the value. The value goes below them, where the old one starts.
        let between = &source[start..old.range.start];
        if between[first_line(between).len()..].contains('#') {
            self.schedule_property_edits(node, replaced, place, false)?;
            entry.set_anchor(None);
            entry.set_tag(None);
            entry.set_head_comments(Vec::new());
            entry.set_starts_below_introducer(false);
            drop_blanks_above_value(&mut entry);
            if entry.inline_before_value {
                entry.set_inline_comment(None);
                entry.inline_before_value = false;
            }
            // The comment behind the old value goes with the new one.
            let commented_line = match old.form {
                OldForm::BlockCollection => "",
                OldForm::BlockScalar => first_line(&source[old.range.clone()]),
                OldForm::Empty | OldForm::Inline => rest_of_line,
            };
            // A copied block scalar can bring one behind its header.
            let mut behind_header = node.comments().head_behind_header();
            let kept = comment_at_end_of(commented_line)
                .map(|(_, comment)| CommentText::split(comment).text);
            if behind_header.any(|comment| kept != Some(&*comment.text)) {
                return None;
            }
            keep_comment_of(commented_line, &mut entry)?;

            // The text of a block scalar or a collection lines up with the
            // line the value starts on: the emitter puts it a step in from the
            // column it is given, or the dashes of a list as far in as lists
            // under a key go.
            let line_start = source[..old.range.start]
                .rfind(['\n', '\r'])
                .map_or(0, |at| at + 1);
            let line_column = blanks_at(source, line_start);
            let layout = self.layout();
            let step = if matches!(node.kind, YamlNodeKind::Sequence(..)) {
                layout.sequence_offset.unwrap_or(0)
            } else {
                layout.step.unwrap_or(2)
            };
            let value_column = line_column.saturating_sub(step).max(column);
            let mut text = self.emitted(emit::emit_mapping_value(
                &entry,
                explicit_key,
                self.null_style,
                layout,
                value_column,
            ))?;
            let mut header = text.iter().position(|&byte| byte != b' ')?;

            // An indentation indicator counts from the column of the key or
            // the dash, which the text has to keep to then.
            if value_column != column && has_indentation_indicator(&text[header..]) {
                text = self.emitted(emit::emit_mapping_value(
                    &entry,
                    explicit_key,
                    self.null_style,
                    layout,
                    column,
                ))?;
                header = text.iter().position(|&byte| byte != b' ')?;
            }
            let text = &text[header..];

            // A collection starts on a line of its own, so no blanks may stay
            // behind on the line the old value started: not even the line
            // itself, when nothing else is on it.
            if let Some(lines) = text.strip_prefix(b"\n") {
                if line_start + line_column == old.range.start {
                    return self.write_over_lines(lines, line_start, old.range.end);
                }
                let properties_end = old.range.start - blanks_before(source, old.range.start);
                return self.write_over_lines(text, properties_end, old.range.end);
            }

            // Right behind an anchor or a tag of an empty value, a blank keeps
            // the two apart (`!e |`, not `!e|`).
            if old.range.start != line_start + line_column
                && !source[..old.range.start].ends_with([' ', '\t'])
            {
                let spaced = [b" ".as_slice(), text].concat();
                return self.write_over_lines(&spaced, old.range.start, old.range.end);
            }
            return self.write_over_lines(text, old.range.start, old.range.end);
        }

        self.comments_above_stay(node, start, old, place)?;
        self.keep_comments_around(start, old, place, &mut entry)?;
        let text = self.emitted_entry(&entry, place, column)?;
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
        // The last line of a scalar copied from a `\r\n` source ends in its
        // own `\r\n`, which goes as a whole. One copied from a `\r` source
        // ends in its own `\r`, behind which the emitter writes no `\n`.
        let text = text
            .strip_suffix(b"\r\n")
            .or_else(|| text.strip_suffix(b"\n"))
            .or_else(|| text.strip_suffix(b"\r"))
            .unwrap_or(text);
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
    /// collection, the `:` ends the key by itself (`{"a":5}`, `{"a" :5}`).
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
        let before_colon = self
            .in_source(key.end_offset)
            .and_then(|key_end| self.source.get(key_end..start - 1));
        let is_its_colon =
            before_colon.is_some_and(|between| between.trim_matches([' ', '\t']).is_empty());
        !ends_at_colon || !is_its_colon
    }

    /// Drop the blanks written last, ahead of a value that is written as
    /// nothing at all (`key:`). Not when that value has a line of its own.
    fn drop_blanks_before_nothing(&mut self) -> Option<()> {
        while matches!(self.output.last(), Some(b' ' | b'\t')) {
            self.output.pop();
        }
        (!matches!(self.output.last(), None | Some(b'\n' | b'\r'))).then_some(())
    }

    /// The blank lines below `at`. Read once for the new entries written
    /// there one after the other.
    fn blank_lines_below(&mut self, at: usize) -> BlankLines {
        if let Some(found) = self.blank_lines_found.filter(|found| found.at == at) {
            return found;
        }

        let source = self.source;
        let mut end = at + blank_lines_at(source, at);
        if source[end..].trim_matches([' ', '\t']).is_empty() {
            end = source.len();
        }
        let has_blanks = source[at..end]
            .split(['\n', '\r'])
            .any(|line| !line.is_empty() && line.trim().is_empty());
        let found = BlankLines {
            at,
            end,
            has_blanks,
        };
        self.blank_lines_found = Some(found);
        found
    }

    /// How the documents lay out their block collections, which a new one
    /// follows.
    fn layout(&self) -> Layout {
        *self.layout.get_or_init(|| Layout::of(self.roots))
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
                last_block_column: None,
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
            last_block_column: replaced.last_block_column,
        })
    }

    /// Where a value goes that the source left out, given where its node is.
    fn empty_value_position(
        &self,
        position: usize,
        node: &YamlNode,
        place: Place<'_>,
    ) -> Option<usize> {
        if node.anchor().is_some() || node.tag().is_some() {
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
        // An anchor or tag due before `offset`, or right at it for a new one,
        // is written on the way there.
        while let Some((range, _)) = self.properties_due.last() {
            if range.start > offset || range.start == offset && !range.is_empty() {
                break;
            }
            if offset < range.end {
                return None;
            }
            self.write_property_due()?;
        }

        let text = self.source.get(self.copied..offset)?;
        self.output.extend_from_slice(text.as_bytes());
        self.copied = offset;
        self.skipped_last = false;
        Some(())
    }
}

/// Have `node` hold the comment at the end of `line`, which is about to be
/// rewritten.
///
/// Usually they do, as a new value takes over the comment of the old one. A
/// comment the tree keeps as part of the old value's own text (`key: | # note`)
/// is added. `None` when there is another comment already: the two were on
/// lines of their own, and only one place is left.
fn keep_comment_of(line: &str, node: &mut YamlNode) -> Option<()> {
    let Some((before, comment)) = comment_at_end_of(line) else {
        return Some(());
    };

    let comment = CommentText::split(comment);
    if let Some(kept) = node.comments().inline {
        return (kept == comment.text).then_some(());
    }
    node.set_inline_spaces((before.len() - before.trim_end_matches(' ').len()) as u32);
    node.set_inline_comment(Some(comment.text.to_owned()));
    node.set_inline_unspaced(comment.unspaced);
    node.set_blanks_behind_inline(comment.line_end_blanks.into());
    Some(())
}

/// The comment at the end of `line`, as what stands in front of its `#` and
/// what stands behind it.
fn comment_at_end_of(line: &str) -> Option<(&str, &str)> {
    // An anchor or a tag can hold a `#`: only one behind a blank opens a
    // comment.
    let opens_comment = |at: &usize| line[..*at].ends_with([' ', '\t']);
    let mut signs = line.match_indices('#').map(|(at, _)| at);
    let at = signs.find(opens_comment)?;

    Some((&line[..at], &line[at + 1..]))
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
    /// The column of the block collection its last entry held.
    last_block_column: Option<usize>,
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
            YamlNodeKind::Mapping(pairs) if !pairs.is_empty() => pair_end(&pairs[pairs.len() - 1]),
            YamlNodeKind::Sequence(items) if !items.is_empty() => &items[items.len() - 1],
            YamlNodeKind::Scalar(text, ScalarStyle::Literal | ScalarStyle::Folded) => {
                return text.is_empty() || text.ends_with('\n');
            }
            _ => return false,
        };
    }
}

/// Whether nothing but anchors and tags, and blanks, stand in front of
/// `offset` on its line.
fn only_properties_before(source: &str, offset: usize) -> bool {
    let line = first_line_before(source, offset);
    let line = line.strip_prefix(BYTE_ORDER_MARK).unwrap_or(line);
    line.split([' ', '\t'])
        .all(|token| token.is_empty() || token.starts_with(['!', '&']))
}

/// Whether `text`, first on a line, reads as a document marker (`---`,
/// `...`) or a directive (`%`) rather than as the start of a value.
fn reads_as_stream_syntax(text: &str) -> bool {
    if text.starts_with('%') {
        return true;
    }
    let Some(rest) = text
        .strip_prefix("---")
        .or_else(|| text.strip_prefix("..."))
    else {
        return false;
    };
    rest.chars()
        .next()
        .is_none_or(|next| matches!(next, ' ' | '\t' | '\n' | '\r'))
}

/// The text of the scalar a block collection ends in, at any depth, when the
/// emitter can write it as a block scalar. A plain text with a line break in
/// it can come out as one too.
fn last_block_scalar_text(node: &YamlNode) -> Option<&str> {
    let mut last = node;
    loop {
        last = match &last.kind {
            YamlNodeKind::Mapping(pairs) => pair_end(pairs.last()?),
            YamlNodeKind::Sequence(items) => items.last()?,
            YamlNodeKind::Scalar(text, ScalarStyle::Literal | ScalarStyle::Folded) => {
                return Some(text);
            }
            YamlNodeKind::Scalar(text, ScalarStyle::Plain) if text.contains('\n') => {
                return Some(text);
            }
            _ => return None,
        };
    }
}

/// Whether `node` ends in an entry an edit added or a value an edit put in
/// the place of another, at any depth, whose text ends in a block scalar. A
/// copy of a `|+` text is written as its source was, and its last line breaks
/// would take in the blank lines below it.
fn ends_in_added_block_scalar(node: &YamlNode) -> bool {
    let mut last = node;
    loop {
        // A value an edit put in the place of another is as new as an entry
        // an edit added: the source says nothing about how its text ends.
        if matches!(last.source_place(), Some(SourcePlace::Replacing(_))) {
            return reads_on_behind_it(last);
        }

        let (marked, next) = match &last.kind {
            YamlNodeKind::Mapping(pairs) => match pairs.last() {
                Some(pair) => (pair.0.is_added(), pair_end(pair)),
                None => return false,
            },
            YamlNodeKind::Sequence(items) => match items.last() {
                Some(item) => (item.is_added(), item),
                None => return false,
            },
            _ => return false,
        };
        if marked {
            return reads_on_behind_it(next);
        }
        last = next;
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

/// Whether only blanks stand in front of `offset` on its line. A byte order
/// mark at the start of the text is no part of its first line.
fn starts_line(source: &str, offset: usize) -> bool {
    let before = &source[..offset];
    let before = before.strip_prefix(BYTE_ORDER_MARK).unwrap_or(before);
    let before = before.trim_end_matches([' ', '\t']);
    before.is_empty() || before.ends_with(['\n', '\r'])
}

/// Whether the first line of `text` with more than blanks on it is a
/// comment that block scalar text of an entry in `column` could take in: one
/// indented further than that, or by a tab, which is no indentation.
fn comment_indented_past(text: &str, column: usize) -> bool {
    let Some(line) = text
        .split(['\n', '\r'])
        .find(|line| !line.trim().is_empty())
    else {
        return false;
    };
    let comment = line.trim_start_matches([' ', '\t']);
    let indentation = &line[..line.len() - comment.len()];
    comment.starts_with('#') && (indentation.contains('\t') || indentation.len() > column)
}

/// Whether a block scalar holding `text` keeps the line breaks at its end
/// (`|+`): more than one, or nothing but line breaks.
pub(super) fn keeps_line_breaks_at_end(text: &str) -> bool {
    let body = text.trim_end_matches('\n');
    text.len() - body.len() >= 2 || body.is_empty() && !text.is_empty()
}

/// The lines right below a block scalar written over an old value, which
/// make way for it.
struct LinesBelow {
    /// The blank lines right below it.
    blanks: Range<usize>,
    /// Whether the blank lines go, rather than stay with the blanks on them
    /// taken off.
    blanks_go: bool,
    /// The comment lines below those, which move out to the entry's column.
    comments: Range<usize>,
    /// Whether the scalar is the last thing in a file without a final line
    /// break, and its text ends in one, which the file then ends with.
    adds_last_line_break: bool,
}

/// Where the `:` in front of the value of an explicit key is, between the
/// end of the key, `key_end`, and the value at `value_start`: the first thing
/// on a line of those.
fn explicit_value_indicator(source: &str, key_end: usize, value_start: usize) -> Option<usize> {
    // A block scalar key ends where the line of the `:` starts.
    if key_end == 0 || source[..key_end].ends_with(['\n', '\r']) {
        let indicator = key_end + blanks_at(source, key_end);
        if source[indicator..].starts_with(':') {
            return Some(indicator);
        }
    }

    let mut at = key_end;
    while at < value_start {
        let line_end = at + first_line(&source[at..]).len();
        let next_line = line_end + line_break_at(source, line_end).len();
        if next_line == line_end || next_line > value_start {
            return None;
        }
        let indicator = next_line + blanks_at(source, next_line);
        if source[indicator..].starts_with(':') {
            return Some(indicator);
        }
        at = next_line;
    }
    None
}

/// Whether `text` starts with the header of a block scalar that gives the
/// indentation of its body (`|2`, `>1-`).
fn has_indentation_indicator(text: &[u8]) -> bool {
    let header_end = text
        .iter()
        .position(|&byte| matches!(byte, b' ' | b'\n' | b'\r'))
        .unwrap_or(text.len());
    let header = &text[..header_end];
    matches!(header.first(), Some(b'|' | b'>')) && header.iter().any(u8::is_ascii_digit)
}

/// Whether every line of `text` is blank or a comment.
fn only_blank_and_comment_lines(text: &str) -> bool {
    text.split(['\n', '\r']).all(|line| {
        let content = line.trim_start_matches([' ', '\t']);
        content.is_empty() || content.starts_with('#')
    })
}

/// Whether `place` is that of a document.
fn place_is_root(place: Place<'_>) -> bool {
    matches!(place, Place::Root)
}

/// The lines right above `line_start` that hold only a comment, each with
/// its text, in source order. Blank lines between them are passed over.
fn comment_lines_above(source: &str, line_start: usize) -> Vec<(Range<usize>, &str)> {
    let mut lines = Vec::new();
    let mut end = line_start;
    while end > 0 {
        let before = &source[..end];
        let without_break = before
            .strip_suffix("\r\n")
            .or_else(|| before.strip_suffix(['\n', '\r']))
            .unwrap_or(before);
        let start = without_break.rfind(['\n', '\r']).map_or(0, |at| at + 1);
        match comment_text(&without_break[start..]) {
            Some(Some(text)) => lines.push((start..end, text)),
            Some(None) => {}
            None => break,
        }
        end = start;
    }
    lines.reverse();
    lines
}

/// The comments on the lines of `gap`, a part of a flow collection that
/// holds only blanks and comments.
fn comments_in(gap: &str) -> impl Iterator<Item = CommentText<'_>> {
    gap.split(['\n', '\r'])
        .filter_map(|line| line.split_once('#'))
        .map(|(_, behind_sign)| CommentText::split(behind_sign))
}

/// Whether `node` was loaded with comment lines above it that an edit replaced
/// or took off. The source still holds them.
fn lost_loaded_head(node: &YamlNode) -> bool {
    match node.source_place() {
        Some(SourcePlace::Retouched { comments, .. } | SourcePlace::Rewritten { comments, .. }) => {
            let loaded = comments.view().head;
            !loaded.is_empty() && !same_head_lines(loaded, node.comments().head)
        }
        _ => false,
    }
}

/// Whether the lines in front of the value at `start`, an entry of a flow
/// collection, end in the comments `head`. The first of them can be behind what
/// comes before the value (`[1, # note`).
fn has_comments_in_front(source: &str, start: usize, head: &[HeadComment]) -> bool {
    // A line between them is blank, or has the anchor or tag.
    let holds_only_properties = |line: &str| {
        line.split_whitespace()
            .all(|token| token.starts_with(['&', '!']))
    };
    // Without any, the line is not read: a long one would be, for every
    // value an edit replaces on it.
    if head.is_empty() {
        return true;
    }

    let mut line_start = line_start_of(source, start);
    if !holds_only_properties(&source[line_start..start]) {
        return false;
    }

    for comment in head.iter().rev() {
        let text = comment.text.trim();
        loop {
            if line_start == 0 {
                return false;
            }
            let without_break = source[..line_start]
                .strip_suffix("\r\n")
                .unwrap_or(&source[..line_start - 1]);
            line_start = line_start_of(source, without_break.len());
            let line = without_break[line_start..].trim_end_matches([' ', '\t']);

            let ends_in_comment = line
                .strip_suffix(text)
                .is_some_and(|before| before.trim_end_matches([' ', '\t']).ends_with('#'));
            if ends_in_comment {
                break;
            }
            if !holds_only_properties(line) {
                return false;
            }
        }
    }
    true
}

/// How many comment lines `between`, the source from a key or dash up to its
/// value, holds below its first line.
fn comment_lines_below_first(between: &str) -> usize {
    lines_of(between)
        .skip(1)
        .filter(|line| matches!(comment_text(line), Some(Some(_))))
        .count()
}

/// How many comment lines `lines` holds, which are comment or blank lines.
fn comment_lines_in(lines: &str) -> usize {
    lines_of(lines).filter(|line| line.contains('#')).count()
}

/// The comments below `node` that are not inside a flow collection's brackets.
pub(super) fn below_foot_comments(node: &YamlNode) -> impl Iterator<Item = &FootComment> {
    node.comments()
        .foot
        .iter()
        .filter(|comment| !comment.is_in_brackets())
}

/// The length of the lines from `start` on through the last comment line, of
/// at most `limit`, that is indented by `floor` spaces or more. Every other
/// line up to there is one as well, or blank.
fn indented_comment_lines(source: &str, start: usize, floor: usize, limit: usize) -> usize {
    let mut end = start;
    for _ in 0..limit {
        let at = end + blank_lines_at(source, end);
        let line = first_line(&source[at..]);
        let indentation = blanks_at(source, at);
        let spaces_only = !line[..indentation].contains('\t');
        if !(line[indentation..].starts_with('#') && spaces_only && indentation >= floor) {
            break;
        }
        end = at + line.len() + line_break_at(source, at + line.len()).len();
    }
    end - start
}

/// The lines from `offset` on that hold only a comment, up to the first
/// one that holds more, each with its text. Blank lines between them are
/// passed over.
fn comment_lines_below(source: &str, offset: usize) -> Vec<(Range<usize>, &str)> {
    let mut lines = Vec::new();
    let mut start = offset;
    while start < source.len() {
        let line = first_line(&source[start..]);
        let end = start + line.len() + line_break_at(source, start + line.len()).len();
        match comment_text(line) {
            Some(Some(text)) => lines.push((start..end, text)),
            Some(None) => {}
            None => break,
        }
        start = end;
    }
    lines
}

/// Whether comments follow the introducer (a dash or the colon of a key)
/// that ends at `introducer_end` on later lines, alone or behind the node's
/// anchor and tag, with nothing but those between.
fn has_comment_lines_below_introducer(source: &str, introducer_end: usize) -> bool {
    let only_properties = |line: &str| {
        let line = &line[..comment_start_in(line).unwrap_or(line.len())];
        line.split_whitespace()
            .all(|token| token.starts_with(['&', '!']))
    };
    let rest = first_line(&source[introducer_end..]);
    if !only_properties(rest) {
        return false;
    }

    let mut start = introducer_end + rest.len();
    start += line_break_at(source, start).len();
    while start < source.len() {
        let line = first_line(&source[start..]);
        // A comment line, in any column, ends the search before the check
        // for properties, which would not see a `#` at the start of a line.
        if line.trim_start_matches([' ', '\t']).starts_with('#') {
            return true;
        }
        if !only_properties(line) {
            return false;
        }
        // A comment behind an anchor or tag on a line of its own is one too.
        if comment_start_in(line).is_some() {
            return true;
        }
        start += line.len() + line_break_at(source, start + line.len()).len();
    }
    false
}

/// What `line` holds: `Some(Some(text))` for only a comment, `Some(None)`
/// for nothing but blanks, `None` for more.
fn comment_text(line: &str) -> Option<Option<&str>> {
    let line = line.trim_matches([' ', '\t']);
    if line.is_empty() {
        return Some(None);
    }
    line.strip_prefix('#').map(|text| Some(text.trim()))
}

/// Where a comment starts in `rest`, the part of a line behind an
/// introducer: at a `#` with a blank in front of it.
fn comment_start_in(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    (1..bytes.len()).find(|&at| bytes[at] == b'#' && matches!(bytes[at - 1], b' ' | b'\t'))
}

/// The lines of `text`, which starts at `offset` of the source, each with
/// the offset it starts at and without its line break.
pub(crate) fn lines_with_offsets(text: &str, offset: usize) -> impl Iterator<Item = (usize, &str)> {
    let mut start = 0;
    std::iter::from_fn(move || {
        if start > text.len() {
            return None;
        }
        let line = first_line(&text[start..]);
        let line_start = start;
        start += line.len();
        start += match &text.as_bytes()[start..] {
            [b'\r', b'\n', ..] => 2,
            _ => 1,
        };
        Some((offset + line_start, line))
    })
}

/// The lines of `text`, each without its line break, which can be a lone
/// carriage return: `str::lines` does not end a line at one.
fn lines_of(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let line = first_line(rest);
        let line_break = line_break_at(rest, line.len());
        rest = &rest[line.len() + line_break.len()..];

        Some(line)
    })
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

/// `ranges` in order, with the ones that overlap joined, so a lookup can
/// search them instead of going through all of them.
fn merged(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_unstable_by_key(|range| range.start);
    let mut joined: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match joined.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => joined.push(range),
        }
    }
    joined
}

/// The comment on `line`, which starts at `line_start` in the source: from
/// the first `#` with a blank or nothing in front of it, outside the scalar
/// text in `in_scalars`, which is [`merged`].
fn comment_in<'l>(
    line: &'l str,
    line_start: usize,
    in_scalars: &[Range<usize>],
) -> Option<&'l str> {
    let in_scalar = |offset: usize| {
        let after = in_scalars.partition_point(|text| text.start <= offset);
        after > 0 && in_scalars[after - 1].contains(&offset)
    };

    let line = line.trim_end_matches(['\n', '\r']);
    line.match_indices('#')
        .map(|(at, _)| at)
        .find(|&at| {
            let opens = at == 0 || line[..at].ends_with([' ', '\t']);
            opens && !in_scalar(line_start + at)
        })
        .map(|at| &line[at + 1..])
}

/// Add the texts of `comments` to the comments an entry owns.
fn push_comment_texts<'n>(own: &mut OwnComments<'n>, comments: CommentsView<'n>) {
    own.texts
        .extend(comments.head.iter().map(|comment| comment.text.trim()));
    own.texts.extend(comments.inline.map(str::trim));
    own.texts
        .extend(comments.foot.iter().map(|comment| comment.text.trim()));
}

/// Whether the source text of `node` can end in a block scalar. Unknown for
/// a value that replaced another and for a collection that lost entries.
fn may_end_in_block_scalar(node: &YamlNode) -> bool {
    let mut last = node;
    loop {
        // A node with other comments is still the one it was loaded as, and
        // a new item holds only what was put in it.
        let commented = matches!(
            last.source_place(),
            Some(SourcePlace::Retouched { .. } | SourcePlace::Added)
        );
        if last.source_place().is_some() && !commented {
            return true;
        }
        last = match &last.kind {
            YamlNodeKind::Mapping(pairs) if !pairs.is_empty() => pair_end(&pairs[pairs.len() - 1]),
            YamlNodeKind::Sequence(items) if !items.is_empty() => &items[items.len() - 1],
            YamlNodeKind::Scalar(_, style) => {
                return matches!(style, ScalarStyle::Literal | ScalarStyle::Folded);
            }
            _ => return false,
        };
    }
}

/// The pair `(key, value)` of a mapping as an entry that stays.
fn pair_entry((key, value): &(YamlNode, YamlNode)) -> Entry<'_> {
    Entry {
        key: Some(key),
        node: value,
        removed: false,
    }
}

/// Whether the first entry of `rest` that stays is one an edit added.
fn is_followed_by_added(rest: &[Entry<'_>]) -> bool {
    rest.iter()
        .find(|entry| !entry.removed)
        .is_some_and(|entry| is_added_entry(*entry))
}

/// Whether `entry` is one an edit added: built from a Python value, it has
/// no text in the source. The mark is on the key of a pair, and on an item.
fn is_added_entry(entry: Entry<'_>) -> bool {
    entry.key.unwrap_or(entry.node).is_added()
}

/// Put the deleted entries in front of the added ones between two entries
/// that stay, keeping the order within each.
///
/// An item can be inserted where items were deleted, before or after they
/// went. Its lines are new and theirs are left out, so either order writes
/// the same text, but only this one has the item follow the lines it is
/// written below: those of the entry that stays above it.
fn removed_before_added(entries: &mut [Entry<'_>]) {
    let stays = |entry: &Entry<'_>| !entry.removed && !is_added_entry(*entry);
    for between in entries.split_mut(stays) {
        between.sort_by_key(|entry| !entry.removed);
    }
}

/// The entries of `node`, a collection, in the order the source has them:
/// those it holds, the ones an edit added among them, and the ones it lost,
/// `removed`, in between. `None` when those do not add up.
fn entries_in_source_order<'n>(
    node: &'n YamlNode,
    removed: &'n [RemovedEntry],
) -> Option<Vec<Entry<'n>>> {
    let kept: Vec<(Option<&YamlNode>, &YamlNode)> = match &node.kind {
        YamlNodeKind::Mapping(pairs) => pairs
            .iter()
            .map(|(key, value)| (Some(key), value))
            .collect(),
        YamlNodeKind::Sequence(items) => items.iter().map(|item| (None, item)).collect(),
        _ => return None,
    };

    let mut kept_entries = kept.into_iter();
    let mut removed_entries = removed.iter().peekable();
    let mut entries = Vec::with_capacity(removed.len() + kept_entries.len());
    for position in 0..removed.len() + kept_entries.len() {
        let entry = match removed_entries.next_if(|entry| entry.position == position) {
            Some(gone) => Entry {
                key: gone.key.as_ref(),
                node: &gone.node,
                removed: true,
            },
            None => {
                let (key, node) = kept_entries.next()?;
                Entry {
                    key,
                    node,
                    removed: false,
                }
            }
        };
        entries.push(entry);
    }
    Some(entries)
}

/// Whether a line of `text`, the text of a flow sequence item, opens or ends
/// with a word that is an indicator when a blank, a comma or a bracket comes
/// next to it: a lone `?`, `-` or `:`, or a last word ending in `:`. An item
/// without any text counts as well, as only its commas say it is there.
fn has_indicator_at_an_edge(text: &[u8]) -> bool {
    let is_indicator = |word: &[u8]| matches!(word, b"?" | b"-" | b":");
    let mut lines = text
        .split(|byte| matches!(byte, b'\n' | b'\r'))
        .map(<[u8]>::trim_ascii)
        .filter(|line| !line.is_empty())
        .peekable();
    if lines.peek().is_none() {
        return true;
    }

    lines.any(|line| {
        let mut words = line.split(|byte| matches!(byte, b' ' | b'\t'));
        let first = words.next().unwrap_or_default();
        let last = words.next_back().unwrap_or(first);
        is_indicator(first) || is_indicator(last) || last.ends_with(b":")
    })
}

/// Whether a line of `text`, the text of a flow sequence item, opens with
/// `---` or `...` as a word of its own: a document marker, were that line to
/// start in column 0 with nothing behind the word.
pub(crate) fn has_marker_line(text: &[u8]) -> bool {
    text.split(|byte| matches!(byte, b'\n' | b'\r'))
        .any(|line| {
            let line = line.trim_ascii_start();
            let opens_with_marker = line.starts_with(b"---") || line.starts_with(b"...");
            opens_with_marker && matches!(line.get(3), None | Some(b' ' | b'\t'))
        })
}

/// collection, where they can stand between its entries and its commas.
fn skip_flow_blanks(source: &str, mut offset: usize) -> usize {
    let bytes = source.as_bytes();
    while let Some(&byte) = bytes.get(offset) {
        match byte {
            b' ' | b'\t' | b'\n' | b'\r' => offset += 1,
            b'#' => offset += first_line(&source[offset..]).len(),
            _ => break,
        }
    }
    offset
}

/// Whether `text`, up to an item of a flow collection, puts that item on a line
/// that opens with a tab. A bracket can stand there, but no scalar, anchor or
/// tag: to those the tab is indentation.
fn opens_line_with_tab(text: &str) -> bool {
    text.rfind(['\n', '\r'])
        .is_some_and(|line_break| text[line_break + 1..].starts_with('\t'))
}

/// Whether what is at `offset` in `source` stands on such a line, first on it.
fn stands_behind_line_tab(source: &str, offset: usize) -> bool {
    starts_line(source, offset) && first_line_before(source, offset).starts_with('\t')
}

/// Where the line `offset` is on starts.
pub(crate) fn line_start_of(source: &str, offset: usize) -> usize {
    offset - first_line_before(source, offset).len()
}

/// Whether `key` is left out of its entry, which starts at the `:`. A null
/// key an edit added has no place in the source at all: it is written out.
fn is_left_out(key: &YamlNode) -> bool {
    matches!(key.kind, YamlNodeKind::Null) && key.span.offset == key.end_offset && !key.is_added()
}

/// Whether the line of `source` that `offset` is on ends there.
fn line_ends_at(source: &str, offset: usize) -> bool {
    source[offset..].is_empty() || source[offset..].starts_with(['\n', '\r'])
}

/// The part of the line `offset` is on in front of it.
fn first_line_before(source: &str, offset: usize) -> &str {
    let before = &source[..offset];
    &before[before.rfind(['\n', '\r']).map_or(0, |at| at + 1)..]
}

/// Take the blanks and blank lines between the key or dash of `entry` and its
/// value off it: they stay in the source, so its text goes without them.
fn drop_blanks_above_value(entry: &mut YamlNode) {
    entry.set_blank_below_introducer(BlankRun::default());
    entry.set_blanks_behind_introducer(Box::default());
    set_blank_above_first_entry(entry, BlankRun::default());
}

/// How long the run of blank lines at `offset` is, through the line break of
/// the last.
fn blank_lines_at(source: &str, offset: usize) -> usize {
    let mut length = 0;
    loop {
        let rest = &source[offset + length..];
        let blanks = blanks_at(rest, 0);
        let line_break = line_break_at(rest, blanks);
        if line_break.is_empty() {
            return length;
        }
        length += blanks + line_break.len();
    }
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

pub(crate) fn first_line_break(source: &str) -> &'static str {
    match source.find(['\n', '\r']) {
        Some(offset) => line_break_at(source, offset),
        None => "\n",
    }
}

#[cfg(test)]
mod tests {
    use super::replace_in_source;
    use crate::encode::NullStyle;
    use crate::roundtrip::ast::{SourcePlace, YamlNode, YamlNodeKind};
    use crate::roundtrip::composer::compose;
    use crate::scanner::ScalarStyle;

    /// A plain scalar `text` an edit made, with no place in the source.
    fn new_scalar(text: &str, like: &YamlNode) -> YamlNode {
        let kind = YamlNodeKind::Scalar(text.to_owned(), ScalarStyle::Plain);
        let mut node = YamlNode::new(kind, like.span);
        node.mark_modified();
        node
    }

    /// The pair `key: value`, marked as one an edit added.
    fn added_pair(key: YamlNode, value: YamlNode) -> (YamlNode, YamlNode) {
        let mut key = key;
        key.set_source_place(Some(Box::new(SourcePlace::Added)));
        (key, value)
    }

    #[test]
    fn new_first_pairs_refuse_a_text_without_its_last_line_break() {
        // The value of `b` is a block scalar at the end of the file, without
        // a line break after it: replayed as is, it ends where the file does.
        let source = "a: 1\nb: |-\n  kept";
        let mut roots = compose(source).unwrap();
        let YamlNodeKind::Mapping(pairs) = &mut roots[0].kind else {
            panic!("not a mapping");
        };
        let unterminated = pairs[1].1.clone();
        let first = new_scalar("n", &pairs[0].0);
        let second = new_scalar("o", &pairs[0].0);
        let one = new_scalar("1", &pairs[0].1);
        pairs.insert(0, added_pair(first, unterminated));
        pairs.insert(1, added_pair(second, one));

        // Written in front of `a`, the second new pair would read as more of
        // the text of the first one. The document is rebuilt instead.
        assert_eq!(
            replace_in_source(&roots, source, 0, NullStyle::Null),
            Ok(None)
        );
    }
}
