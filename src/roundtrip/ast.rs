use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::resolver::Schema;
use crate::roundtrip::read_files::LoadCost;
use crate::scanner::{CommentText, ScalarStyle, Span};

/// A rich YAML node that preserves all structural information for round-tripping.
///
/// A document holds one of these per value and per key, so the struct keeps
/// inline only what nearly every node uses. Everything most nodes leave empty
/// (anchor, tag, comment lines, the verbatim source of a scalar, include and
/// edit records, document root parts) sits behind one box, [`NodeExtras`],
/// that a node without any of it never allocates. Read and write those
/// through the accessors below.
#[derive(Debug, Clone)]
pub struct YamlNode {
    pub kind: YamlNodeKind,
    pub span: Span,
    /// Byte offset just past this node's source content (the exact end). A
    /// scalar ends past its closing quote or last character, a block scalar
    /// past the line break of its last line, an alias past its name and a flow
    /// collection past its closing bracket. A block collection ends where its
    /// last entry does. An empty or synthetic node ends at `span.offset`.
    /// Lets a consumer slice the exact source bytes of a node (`src[offset..end]`),
    /// which line/column alone cannot do.
    pub end_offset: usize,
    /// The exact 0-based source position just past this node's last character,
    /// derived from [`end_offset`](Self::end_offset) against the source. Exact
    /// for quoted and escaped scalars too: it lands past the closing quote, not
    /// at the unescaped value's length. The composer fills it in; synthetic
    /// (edited) nodes keep the `span` start as a default.
    pub end_line: u32,
    /// The exact 0-based source column just past this node's last character. See
    /// [`end_line`](Self::end_line).
    pub end_column: u32,
    /// Number of blank source lines immediately before this node's leading block
    /// (its head comments, or the node itself when it has none). Preserved so a
    /// re-emitted document keeps the author's section spacing. Computed from the
    /// original spans at compose time, so it survives the stale spans a modified
    /// document carries; a synthetic (edited-in) node defaults to `0`.
    pub blank_before: u32,
    /// Number of spaces between this node's introducer (a mapping key's `:` or a
    /// sequence `-`) and an inline value sharing its line, preserving alignment
    /// like `example:      true` or `-    item`. `0` means "not captured" (a
    /// synthetic or block-positioned value), which emits as a single space.
    pub value_pad: u16,
    /// How far a loaded collection stood from what introduces it, plus
    /// one; `0` when that is not recorded. See
    /// [`indentation`](Self::indentation).
    indentation_plus_one: u8,
    pub style: NodeStyle,
    /// Whether this node was created from a Python value (an edit) rather than
    /// parsed from source. A *synthetic* null follows the document's null style on
    /// re-emission; a *loaded* null always re-emits in its original form so an
    /// untouched value stays byte-for-byte.
    pub synthetic: bool,
    /// Whether this node, as a mapping key, was written with an explicit `?`
    /// indicator in the source (`? key`). Only meaningful when the node sits in
    /// key position; `false` otherwise. Preserved so re-emission after an edit
    /// keeps the author's explicit-key form instead of collapsing it to the
    /// implicit `key:` form. A key that structurally *requires* the explicit form
    /// (a block collection or block scalar) is emitted explicitly regardless.
    pub explicit_key: bool,
    /// Whether this node was modified since loading (for diff-based emission).
    pub modified: bool,
    /// For a block collection that is a sequence item: whether it was written
    /// compactly on its parent's dash line (`- - 1`, `- a: 1`) rather than broken
    /// to the next line. Preserved so the compact layout survives a re-emit. A
    /// mapping an edit added is compact without this.
    ///
    /// For a flow mapping that is a flow sequence item: whether it was written
    /// as a pair without braces (`[a: 1]`).
    pub compact: bool,
    /// Whether the node's inline comment was written on the line that
    /// *introduces* this value (after a mapping key's `:` or a sequence `-`)
    /// while the value itself begins on a later line, as in `key: # note`. The
    /// emitter keeps such a comment on the introducer line instead of moving it
    /// past the value. `false` for the usual trailing comment
    /// (`key: value # note`), which the emitter writes after the value.
    pub inline_before_value: bool,
    /// Whether this document's source began with an explicit `---` marker. Only
    /// meaningful on a document root node; `false` for nested nodes. Preserved so
    /// re-emission (after an edit, or when writing an included file) keeps the
    /// marker instead of silently dropping it.
    pub explicit_start: bool,
    /// What is between this node and the `,` or `:` in front of it in a flow
    /// collection. Kept here and not with the other blanks in the extras: a
    /// JSON document has the same on most of its nodes.
    behind_indicator: BehindIndicator,
    /// The fields few nodes use. `None` until one of them is set.
    extras: Option<Box<NodeExtras>>,
}

/// The fields of a [`YamlNode`] that most nodes leave empty, kept apart so
/// they cost a node one pointer instead of their full size. A real-world
/// corpus has about one node in twenty with any of them set, most often a
/// multi-line scalar's verbatim source.
///
/// Once allocated, it stays: a node that loses its last extra keeps an empty
/// box rather than paying for a check on every write.
///
/// The texts that never grow once set are boxed `str`s rather than `String`s,
/// a word smaller each. A node with only a comment, or only a multi-line
/// scalar's source, then costs no more than it did before the split.
#[derive(Debug, Clone, Default)]
struct NodeExtras {
    anchor: Option<Box<str>>,
    tag: Option<NodeTag>,
    /// See [`YamlNode::tagged_start`].
    tagged_at: Option<Span>,
    /// See [`YamlNode::properties_text`].
    properties_text: Option<Box<str>>,
    /// Comments on their own line(s) before this node.
    head_comments: Vec<HeadComment>,
    /// Comment on the same line after this node's value.
    inline_comment: Option<Box<str>>,
    /// Number of spaces between the value and the `#` of the inline comment.
    inline_spaces: u32,
    /// See [`Comments::inline_unspaced`].
    inline_unspaced: bool,
    /// See [`YamlNode::properties_below_introducer`].
    properties_below_introducer: bool,
    /// See [`YamlNode::properties_offset`].
    properties_offset: Option<i16>,
    /// See [`YamlNode::starts_below_introducer`].
    starts_below_introducer: bool,
    /// See [`YamlNode::blank_below_introducer`].
    blank_below_introducer: u32,
    /// See [`YamlNode::leading_bom`].
    leading_bom: bool,
    /// See [`YamlNode::colon_left_out`].
    colon_left_out: bool,
    /// See [`YamlNode::style_chosen`].
    style_chosen: bool,
    /// The blanks its lines end in. `None` until one of them has any.
    line_end_blanks: Option<Box<LineEndBlanks>>,
    /// The blanks around it in a flow collection, and inside its brackets.
    /// `None` until one of them differs from what the emitter writes itself.
    flow_blanks: Option<Box<FlowBlanks>>,
    /// The verbatim source of a scalar whose layout its value cannot rebuild.
    raw: Option<Box<str>>,
    /// See [`YamlNode::replays_raw`].
    raw_was_copied: bool,
    /// See [`YamlNode::text_floor`].
    text_floor: Option<u32>,
    /// Comments on their own line(s) that end this node. See
    /// [`Comments::foot`].
    foot_comments: Vec<FootComment>,
    source: Option<Box<IncludeSource>>,
    directives: Box<[String]>,
    empty_documents: Option<Box<EmptyDocuments>>,
    document_text: Option<Box<DocumentText>>,
    document_spacing: Option<Box<DocumentSpacing>>,
    serial: u64,
    source_place: Option<Box<SourcePlace>>,
}

/// The spaces and tabs a node's lines end in, as written: each empty where the
/// line ends right behind what it holds. The ones behind a comment line are
/// with that comment.
///
/// The ones on the blank lines around the node are here as well, each run as
/// [`BlankRun::whitespace`] holds it, and the ones in front of it and of its
/// comment that hold a tab. So a node without any pays nothing for them.
#[derive(Debug, Clone, Default)]
struct LineEndBlanks {
    /// See [`YamlNode::blanks_behind_start_marker`].
    start_marker: Box<str>,
    /// See [`YamlNode::blanks_behind_introducer`].
    introducer: Box<str>,
    /// See [`YamlNode::blanks_behind_properties`].
    properties: Box<str>,
    /// See [`Comments::blanks_behind_value`].
    value: Box<str>,
    /// See [`Comments::blanks_behind_inline`].
    inline_comment: Box<str>,
    /// See [`Comments::whitespace_before`].
    lines_before: Box<str>,
    /// See [`YamlNode::whitespace_below_introducer`].
    lines_below_introducer: Box<str>,
    /// See [`YamlNode::blanks_before_value`].
    before_value: Box<str>,
    /// See [`YamlNode::blanks_at_line_start`].
    at_line_start: Box<str>,
    /// See [`Comments::blanks_before_inline`].
    before_inline: Box<str>,
}

/// A run of blank source lines, the way an edit carries it from one place to
/// another: how many there are, and what is on them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlankRun {
    /// The number of blank lines.
    pub count: u32,
    /// The spaces and tabs on each line, joined by `\n` whatever the source
    /// ends its lines with. It can hold fewer lines than there are: the rest
    /// are empty. So the text is empty, and not allocated, when no line has
    /// any, which is nearly always.
    pub whitespace: Box<str>,
}

/// What is at the edges of a document in its stream: the blank lines there,
/// and the `...` that closes it.
///
/// They belong to the document's place, not to its root value: the same node
/// can go elsewhere, as an item of a list, and those lines do not go with it.
/// So they are apart from [`YamlNode::blank_before`].
#[derive(Debug, Clone, Default)]
pub struct DocumentSpacing {
    /// The blank lines at the start of the stream, above the `---` of its
    /// first document, or the directives or comments in front of that. Empty
    /// for every other document.
    pub above_marker: BlankRun,
    /// What goes on behind the `---` on its line. `None` where that line holds
    /// nothing but blanks (see [`YamlNode::blanks_behind_start_marker`]), and
    /// without a `---`.
    pub behind_marker: Option<BehindMarker>,
    /// The blank lines the document opens with: right below the line of its
    /// `---`, or at the start of a stream whose first document has none. Empty
    /// where a comment ends that line: those are below the comment (see
    /// [`HeadComment::blank_after`]).
    pub opening: BlankRun,
    /// The `...` that closes the document, when it has one.
    pub end: Option<DocumentEnd>,
    /// The blank lines the document ends with, above the `---` of the next or
    /// the comments in front of that. Below its `...`, when it has one.
    /// Only written with a document below it. How the last one ends is up to
    /// the end of the source.
    pub closing: BlankRun,
}

/// What the line of a `---` holds behind it. It is about the place, so it stays
/// with the document when its root gets another value, which may have no place
/// on that line. The emitter decides that when it writes the line.
#[derive(Debug, Clone)]
pub struct BehindMarker {
    /// The blanks between the `---` and what follows. Never empty.
    pub blanks: Box<str>,
    /// What follows.
    pub part: MarkerLinePart,
    /// The blanks between the anchor and tag of the root and the comment that
    /// ends the line. Empty without both.
    pub blanks_before_comment: Box<str>,
}

/// The part of a document that the line of its `---` goes on with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerLinePart {
    /// A comment, with the document below it (see
    /// [`HeadComment::behind_marker`]).
    Comment,
    /// The anchor and tag of the root, with its content on a line below them.
    Properties,
    /// The content of the root, behind the anchor and tag it may have. Those
    /// alone for an empty root (`--- !t`).
    Content,
}

/// The `...` line that closes a document. The comments above it are foot
/// comments of the document, and so are those below the last document's (see
/// [`FootPlace::BelowEnd`]).
#[derive(Debug, Clone, Default)]
pub struct DocumentEnd {
    /// The blank lines right above the `...`.
    pub blank_above: BlankRun,
    /// What the line holds behind the `...`: blanks, and a comment. Without
    /// its line break.
    pub behind: Box<str>,
}

/// What a node of a flow collection has between it and the `,` or `:` in front
/// of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum BehindIndicator {
    /// What is recorded with the other blanks around it, or without any the
    /// one space the emitter writes.
    #[default]
    Recorded,
    /// Nothing: it stands right behind it (`[1,2]`, `{"a":1}`).
    Nothing,
    /// The line break its collection has between most of its entries. See
    /// [`YamlNode::entry_line`].
    EntryLine,
}

/// What is around a node in a flow collection: spaces, tabs and line breaks,
/// as written. Only written back inside a flow collection.
///
/// A line break is a `\n`, whatever the source ends its lines with. The spaces
/// behind the last one are those past the lowest column the line can start in:
/// one past the block mapping or list the collection is in, or column 0
/// without one. So the text holds wherever the collection goes, and moves
/// along with it.
///
/// Of a place that holds a comment, only the line break in front of what
/// follows it is recorded. The comment is with a node.
#[derive(Debug, Clone, Default)]
struct FlowBlanks {
    /// See [`YamlNode::blanks_inside_brackets`].
    behind_opener: Box<str>,
    /// See [`YamlNode::blanks_inside_brackets`].
    before_closer: Box<str>,
    /// See [`YamlNode::entry_line`].
    entry_line: Box<str>,
    /// See [`YamlNode::has_trailing_comma`].
    trailing_comma: bool,
    /// See [`YamlNode::blanks_before_trailing_comma`].
    before_trailing_comma: Box<str>,
    /// Whether the collection was loaded without entries.
    loaded_empty: bool,
    /// See [`YamlNode::blanks_before_indicator`].
    before_indicator: Box<str>,
    /// See [`YamlNode::blanks_behind_indicator`].
    behind_indicator: Option<Box<str>>,
}

/// The blanks on both sides of a `,` between two entries of a flow collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowGap<'a> {
    /// The blanks between the entry in front of the `,` and the `,` itself.
    pub before_comma: &'a str,
    /// The blanks between the `,` and the entry behind it.
    pub behind_comma: &'a str,
}

impl<'a> FlowGap<'a> {
    /// The gap the emitter writes when the source does not say: `, `.
    pub const DEFAULT: FlowGap<'static> = FlowGap {
        before_comma: "",
        behind_comma: FLOW_SPACE,
    };

    /// The gap in `collection` in front of an entry that starts with `next`
    /// (its key, or the item), behind one that ends with `previous` (its
    /// value, or the item).
    pub fn between(collection: &'a YamlNode, previous: &'a YamlNode, next: &'a YamlNode) -> Self {
        let behind_comma = match next.behind_indicator {
            BehindIndicator::EntryLine => collection.entry_line(),
            _ => next.blanks_behind_indicator(),
        };
        Self {
            before_comma: previous.blanks_before_indicator(),
            behind_comma: behind_comma.unwrap_or(FLOW_SPACE),
        }
    }

    /// Whether the two entries are on different lines.
    pub fn breaks_line(&self) -> bool {
        self.before_comma.contains('\n') || self.behind_comma.contains('\n')
    }
}

/// What the emitter writes behind a `,` or `:` of a flow collection when the
/// source does not say.
pub const FLOW_SPACE: &str = " ";

/// The place in the source of a node that an edit changed.
#[derive(Debug, Clone)]
pub enum SourcePlace {
    /// A value an edit put in the place of another, written over the text of
    /// that one.
    Replacing(ReplacedText),
    /// A collection that lost some of its entries, written as its own text
    /// without theirs.
    WithoutEntries {
        /// Its text as it was loaded, entries included.
        text: ReplacedText,
        /// The entries that went, in source order.
        removed: RemovedEntries,
    },
    /// The key of an entry an edit added to a mapping, or an item an edit
    /// added to a sequence, which has no text in the source to write it
    /// over: it is written below the entry before it, or for a new first
    /// item, above the item after it. In a flow sequence it goes between
    /// the commas.
    Added,
    /// A node still as it was loaded, with other comments, another anchor or
    /// another tag: only those are written anew, in the place of the ones it
    /// was loaded with. Its text holds the anchor and tag it was loaded with.
    Retouched {
        /// Its text as it was loaded.
        text: ReplacedText,
        /// The comments it was loaded with, which the source still holds.
        comments: Box<Comments>,
    },
    /// A loaded scalar with a new text, a new style, and other comments too.
    /// The source holds neither, so it is written anew, as a node without a
    /// place is. What it was loaded as is kept, so that setting both back
    /// restores the source (see [`YamlNode::restore_if_unedited`]).
    Rewritten {
        /// Its text as it was loaded.
        text: ReplacedText,
        /// The comments it was loaded with.
        comments: Box<Comments>,
    },
}

impl SourcePlace {
    /// The source text the node is written over, or for a new comment or
    /// anchor keeps.
    /// `None` for an added key or item.
    pub fn text(&self) -> Option<&ReplacedText> {
        match self {
            Self::Replacing(text)
            | Self::WithoutEntries { text, .. }
            | Self::Retouched { text, .. }
            | Self::Rewritten { text, .. } => Some(text),
            Self::Added => None,
        }
    }
}

/// An entry deleted from a collection, kept to find its lines in the source.
#[derive(Debug, Clone)]
pub struct RemovedEntry {
    /// Its position among the entries the collection holds and the ones it
    /// lost, in the order they are written: an entry an edit inserted counts
    /// too.
    pub position: usize,
    /// Its key, in a mapping.
    pub key: Option<YamlNode>,
    /// Its value, or the item of a sequence.
    pub node: YamlNode,
}

impl RemovedEntry {
    /// Whether it was loaded with the collection, so it has lines in the
    /// source to take out. An entry an edit added has none.
    fn was_loaded(&self) -> bool {
        match &self.key {
            Some(key) => !key.modified,
            None => !self.is_added() && (!self.node.modified || self.node.source_place().is_some()),
        }
    }

    /// Whether it is an entry an edit added: a new item of a sequence, or a
    /// pair of a mapping with a new key.
    fn is_added(&self) -> bool {
        self.key.as_ref().unwrap_or(&self.node).is_added()
    }
}

/// The entries a collection lost, in source order.
///
/// A removed entry can hold a collection that lost entries of its own, as
/// deep as the edits went, with none of them in a collection's entries.
/// Cloning and dropping them therefore grows the stack the way a collection
/// does (see the `Drop` impl of [`YamlNodeKind`]).
#[derive(Debug, Default)]
pub struct RemovedEntries(Vec<RemovedEntry>);

impl std::ops::Deref for RemovedEntries {
    type Target = Vec<RemovedEntry>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for RemovedEntries {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Clone for RemovedEntries {
    fn clone(&self) -> Self {
        crate::stack::guard(|| Self(self.0.clone()))
    }
}

impl Drop for RemovedEntries {
    fn drop(&mut self) {
        let entries = std::mem::take(&mut self.0);
        crate::stack::guard(move || drop(entries));
    }
}

/// Where the entry at `index` of a collection, counting the entries it holds,
/// is among those and the entries it lost, `removed`, in source order.
fn position_among_removed(index: usize, removed: &[RemovedEntry]) -> usize {
    let mut position = index;
    for gone in removed {
        if gone.position <= position {
            position += 1;
        }
    }
    position
}

/// The source text of a node, as an edit found it.
#[derive(Debug, Clone)]
pub struct ReplacedText {
    /// The node, without its anchor and tag.
    pub range: Range<usize>,
    /// The anchor written in front of it, which the source still holds when
    /// the node has another one by now.
    pub anchor: Option<String>,
    /// The tag written in front of it, as for [`anchor`](Self::anchor).
    pub tag: Option<NodeTag>,
    /// Whether it was a block mapping or sequence with entries.
    pub is_block_collection: bool,
    /// The column of the block collection its last entry held, when it was one
    /// itself: comments below it, from that column on, ended that one.
    pub last_block_column: Option<usize>,
    /// Whether it ended in a keep-chomped block scalar (`|+`), so the blank
    /// lines at its end were part of its value.
    pub keeps_line_breaks: bool,
    /// The style it was written in, when it was a scalar that still holds
    /// the text it was loaded with.
    pub style: Option<ScalarStyle>,
}

/// Where a node came from, as far as telling it apart from the other keys of
/// its mapping goes: its source position, and for a node with no position of
/// its own, its [`serial`](YamlNode::serial).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeOrigin {
    span: Span,
    serial: u64,
}

/// Which item of its sequence a node is, as a path step tells it apart from
/// the other items there (see [`YamlNode::item_id`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItemId(u64);

/// The bit that marks an [`ItemId`] made from a source position. Serials count
/// up from one and never get near it.
const LOADED_ITEM: u64 = 1 << 63;

/// How many low bits of a loaded [`ItemId`] hold the node's byte offset. The
/// bits above them, up to [`LOADED_ITEM`], hold its file.
const ITEM_OFFSET_BITS: u32 = 40;

/// The last serial handed out. Process-wide rather than per document: the
/// nodes an edit creates are made before they reach a document, and a number
/// unique across all documents is unique within each.
static LAST_SERIAL: AtomicU64 = AtomicU64::new(0);

impl YamlNode {
    pub fn new(kind: YamlNodeKind, span: Span) -> Self {
        Self {
            kind,
            // Default to a zero-width extent at the start; the composer overwrites
            // this with the real source end for parsed nodes.
            end_offset: span.offset,
            end_line: span.line,
            end_column: span.column,
            span,
            blank_before: 0,
            value_pad: 0,
            indentation_plus_one: 0,
            style: NodeStyle::Block,
            synthetic: false,
            explicit_key: false,
            modified: false,
            compact: false,
            inline_before_value: false,
            explicit_start: false,
            behind_indicator: BehindIndicator::default(),
            extras: None,
        }
    }

    /// Stand where `other` does in the source, from its start to its end.
    pub fn take_position_of(&mut self, other: &Self) {
        self.span = other.span;
        self.end_offset = other.end_offset;
        self.end_line = other.end_line;
        self.end_column = other.end_column;
    }

    /// Be part of a value an edit writes in the file `file_id`: nowhere in its
    /// loaded text.
    ///
    /// A node without a [`serial`](Self::serial) is no new one, but a loaded
    /// node that the edit left in its place. It keeps its position, which is
    /// what tells it apart (see [`origin`](Self::origin) and
    /// [`item_id`](Self::item_id)).
    pub fn be_written_in(&mut self, file_id: u32) {
        if self.serial() == 0 {
            self.span.file_id = file_id;
            return;
        }

        self.span.file_id = file_id;
        self.lose_position();
    }

    /// Be nowhere in the loaded text of the file this node is in.
    pub fn lose_position(&mut self) {
        self.span = Span::new(self.span.file_id, 0, 0, 0);
        self.end_offset = 0;
        self.end_line = 0;
        self.end_column = 0;
    }

    /// The extras of this node, allocated on the first write that needs them.
    fn extras_mut(&mut self) -> &mut NodeExtras {
        self.extras.get_or_insert_with(Box::default)
    }

    /// The extras of this node for a write that stores `needed` something,
    /// and `None` for a write of an empty value to a node without any: that
    /// write changes nothing, so it should not allocate either.
    fn extras_for(&mut self, needed: bool) -> Option<&mut NodeExtras> {
        if needed {
            Some(self.extras_mut())
        } else {
            self.extras.as_deref_mut()
        }
    }

    /// How far a loaded collection stood from what introduces it: the column
    /// of its first key or dash, or of its opening bracket, counted from the column of the entry
    /// that holds it (its key, `?` or dash), or from column 0 for a document
    /// root. The emitter writes it as far from where that entry is now.
    ///
    /// `None` for a collection that did not stand below its key or `:` but on
    /// its line (`? - a`, `a: [1]`), one further in than anyone indents, one an edit
    /// added, and every other node.
    pub fn indentation(&self) -> Option<usize> {
        self.indentation_plus_one.checked_sub(1).map(usize::from)
    }

    /// Record how far this collection stands from what introduces it.
    /// See [`indentation`](Self::indentation). A distance that does not fit
    /// is not recorded.
    pub fn set_indentation(&mut self, columns: u32) {
        self.indentation_plus_one = u8::try_from(columns)
            .ok()
            .and_then(|columns| columns.checked_add(1))
            .unwrap_or(0);
    }

    /// The anchor written on this node (`&name`), without its `&`.
    pub fn anchor(&self) -> Option<&str> {
        self.extras.as_ref()?.anchor.as_deref()
    }

    /// Set or clear the anchor, without its `&`.
    pub fn set_anchor(&mut self, anchor: Option<String>) {
        if let Some(extras) = self.extras_for(anchor.is_some()) {
            extras.anchor = anchor.map(String::into_boxed_str);
        }
    }

    /// Take the anchor off this node.
    pub fn take_anchor(&mut self) -> Option<String> {
        self.extras.as_mut()?.anchor.take().map(String::from)
    }

    /// The node's tag. Reading it as a `str` gives the tag as written, which
    /// is what emission and `node.tag` show; a data decision goes by
    /// [`resolved_tag`](Self::resolved_tag) instead. See [`NodeTag`].
    pub fn tag(&self) -> Option<&NodeTag> {
        self.extras.as_ref()?.tag.as_ref()
    }

    /// Set or clear the tag.
    pub fn set_tag(&mut self, tag: Option<NodeTag>) {
        if let Some(extras) = self.extras_for(tag.is_some()) {
            extras.tag = tag;
        }
    }

    /// Record that this tagged node, properties included, starts at `span`.
    pub fn set_tagged_at(&mut self, span: Span) {
        self.extras_mut().tagged_at = Some(span);
    }

    /// Where this node starts with its anchor and tag, when it was loaded with
    /// a tag. [`span`](Self::span) is where its content starts, which can be
    /// lines further down, or where the `!secret` is that the node stands for,
    /// which is another file.
    pub fn tagged_start(&self) -> Option<Span> {
        self.extras.as_ref()?.tagged_at
    }

    /// Record the anchor and tag of this node the way its source writes them,
    /// with the blanks between them and up to a value on their line. See
    /// [`properties_text`](Self::properties_text).
    pub fn set_properties_text(&mut self, text: Box<str>) {
        self.extras_mut().properties_text = Some(text);
    }

    /// The anchor and tag of this node as its source writes them, where that
    /// is not the way the emitter does: in another order (`&a !t`), further
    /// apart (`!t  &a`), or further from the value on their line (`!t  value`,
    /// with those blanks at the end). At most one of each, with the names the
    /// source had: the emitter writes the ones the node has now in their place.
    ///
    /// They can be on lines of their own, also apart from the value:
    ///
    /// ```yaml
    /// key: &a
    ///   !t
    ///   value
    /// ```
    ///
    /// Every line break is a `\n` here, and the indentation behind one counts
    /// from the lowest column a line can start in there: one past that of the
    /// entry, or 0 in the root of a document.
    pub fn properties_text(&self) -> Option<&str> {
        self.extras.as_ref()?.properties_text.as_deref()
    }

    /// Whether the [`properties_text`](Self::properties_text) of this node goes
    /// over more than one line.
    pub fn properties_break_line(&self) -> bool {
        self.properties_text()
            .is_some_and(|text| text.contains('\n'))
    }

    /// Whether the [`properties_text`](Self::properties_text) of this node goes
    /// over more than one line, up to its value.
    pub fn value_follows_properties(&self) -> bool {
        self.properties_break_line()
            && self
                .properties_text()
                .is_some_and(|text| text.ends_with([' ', '\t', '\n']))
    }

    /// Forget how the source lays out the anchor and tag of this node. See
    /// [`properties_text`](Self::properties_text).
    pub fn forget_properties_text(&mut self) {
        if let Some(extras) = &mut self.extras {
            extras.properties_text = None;
        }
    }

    /// This node under the tag of `original`, which it is a copy of.
    pub fn with_tag_of(mut self, original: &Self) -> Self {
        self.set_tag(original.tag().cloned());
        if let Some(start) = original.tagged_start() {
            self.set_tagged_at(start);
        }
        self
    }

    /// Take the tag off this node.
    pub fn take_tag(&mut self) -> Option<NodeTag> {
        self.extras.as_mut()?.tag.take()
    }

    /// The comments and spacing around this node, read in one go. See
    /// [`CommentsView`].
    pub fn comments(&self) -> CommentsView<'_> {
        let mut view = CommentsView {
            blank_before: self.blank_before,
            inline_before_value: self.inline_before_value,
            value_pad: self.value_pad,
            compact: self.compact,
            modified: self.modified,
            ..CommentsView::EMPTY
        };
        if let Some(extras) = &self.extras {
            view.head = &extras.head_comments;
            view.inline = extras.inline_comment.as_deref();
            view.inline_spaces = extras.inline_spaces;
            view.inline_unspaced = extras.inline_unspaced;
            view.raw = extras.raw.as_deref();
            view.foot = &extras.foot_comments;
            if let Some(blanks) = &extras.line_end_blanks {
                view.blanks_behind_value = &blanks.value;
                view.blanks_behind_inline = &blanks.inline_comment;
                view.blanks_before_inline = &blanks.before_inline;
                view.whitespace_before = &blanks.lines_before;
            }
            view.storage = std::ptr::from_ref::<NodeExtras>(extras).cast();
        }
        view
    }

    /// The comment lines above this node, to change in place.
    pub fn head_comments_mut(&mut self) -> &mut Vec<HeadComment> {
        &mut self.extras_mut().head_comments
    }

    /// Take the comment lines above this node off it.
    pub fn take_head_comments(&mut self) -> Vec<HeadComment> {
        self.extras
            .as_mut()
            .map(|extras| std::mem::take(&mut extras.head_comments))
            .unwrap_or_default()
    }

    /// Replace the comment lines above this node.
    pub fn set_head_comments(&mut self, head: Vec<HeadComment>) {
        if let Some(extras) = self.extras_for(!head.is_empty()) {
            extras.head_comments = head;
        }
    }

    /// Set the comment behind this node's value, without its `#`.
    pub fn set_inline_comment(&mut self, inline: Option<String>) {
        if let Some(extras) = self.extras_for(inline.is_some()) {
            extras.inline_comment = inline.map(String::into_boxed_str);
        }
    }

    /// Set the run of spaces between the value and the `#` of its inline
    /// comment. `0` means "not captured", which emits as a single space.
    pub fn set_inline_spaces(&mut self, spaces: u32) {
        if let Some(extras) = self.extras_for(spaces != 0) {
            extras.inline_spaces = spaces;
        }
    }

    /// Set whether the inline comment stands right behind its `#`. See
    /// [`Comments::inline_unspaced`].
    pub fn set_inline_unspaced(&mut self, unspaced: bool) {
        if let Some(extras) = self.extras_for(unspaced) {
            extras.inline_unspaced = unspaced;
        }
    }

    /// Whether the node's anchor and tag were written below the line that
    /// introduces it, in front of the value (`key: # note`, then `!tag
    /// value`), not on that line (`key: !tag # note`). The emitter keeps them
    /// there. Only meaningful for a node that itself goes on below that line.
    ///
    /// A value on a line of its own without an anchor or a tag has this set
    /// too, so one it gets later goes in front of it.
    pub fn properties_below_introducer(&self) -> bool {
        self.extras
            .as_ref()
            .is_some_and(|extras| extras.properties_below_introducer)
    }

    /// How far right of the node's own column its anchor and tag start, for
    /// ones on a line of their own. Negative when they are left of it, as above
    /// a block collection that is further in:
    ///
    /// ```yaml
    /// key:
    ///   !t
    ///     - item
    /// ```
    ///
    /// `None` for ones behind a `key:` or `-`, and for a distance that does
    /// not fit.
    pub fn properties_offset(&self) -> Option<i16> {
        self.extras.as_ref()?.properties_offset
    }

    /// Record where the anchor and tag on a line of their own start. See
    /// [`properties_offset`](Self::properties_offset).
    pub fn set_properties_offset(&mut self, columns: i64) {
        self.extras_mut().properties_offset = i16::try_from(columns).ok();
    }

    /// Record where the anchor and tag were written. See
    /// [`properties_below_introducer`](Self::properties_below_introducer).
    pub fn set_properties_below_introducer(&mut self, below: bool) {
        if let Some(extras) = self.extras_for(below) {
            extras.properties_below_introducer = below;
        }
    }

    /// Whether the node was written on a line below its `key:` or bare `-`, not
    /// on that line. The emitter keeps a scalar, a flow collection, an alias
    /// or an include directive there. A block collection always starts below,
    /// so it does not record it.
    ///
    /// Only an implicit key or a dash introduces a node this way: as a key,
    /// inside a flow collection or behind the `:` of an explicit key it has no
    /// effect.
    pub fn starts_below_introducer(&self) -> bool {
        self.extras
            .as_ref()
            .is_some_and(|extras| extras.starts_below_introducer)
    }

    /// Record whether the node starts below its introducer. See
    /// [`starts_below_introducer`](Self::starts_below_introducer).
    pub fn set_starts_below_introducer(&mut self, below: bool) {
        if let Some(extras) = self.extras_for(below) {
            extras.starts_below_introducer = below;
        }
    }

    /// Start where the alias `alias` does, which this copy of its target takes
    /// the place of: on the line of the introducer, or on one below it. The
    /// blanks that end the alias's line are the ones of this place, not those
    /// behind the target where it is defined.
    pub fn start_in_place_of(&mut self, alias: &YamlNode) {
        let blanks: Box<str> = alias.comments().blanks_behind_value.into();
        match self.source_mut() {
            // The line is the directive's: the content is in another file.
            Some(source) if source.comments.is_some() || !blanks.is_empty() => {
                source
                    .comments
                    .get_or_insert_with(Box::default)
                    .blanks_behind_value = blanks;
            }
            Some(_) => {}
            None => self.set_blanks_behind_value(blanks),
        }

        let below = alias.starts_below_introducer();
        self.set_starts_below_introducer(below);
        self.set_properties_below_introducer(below);
        // An alias on the line of its introducer has none behind it, and the
        // ones of the target's own introducer do not come along.
        self.set_blanks_behind_introducer(alias.blanks_behind_introducer().into());
        if below {
            self.set_blank_below_introducer(alias.blank_run_below_introducer());
        }
        self.take_flow_place_of(alias);
    }

    /// Number of blank source lines directly below the line that introduces
    /// this node (its key's `:`, or its bare `-`), above whatever is written
    /// there: a comment line, its anchor and tag, or the value itself. `0` for
    /// a node that starts on that line. The blank lines above the entry are
    /// [`blank_before`](Self::blank_before).
    ///
    /// For a value an include directive resolved to, these are the ones above
    /// the directive.
    pub fn blank_below_introducer(&self) -> u32 {
        self.extras
            .as_ref()
            .map_or(0, |extras| extras.blank_below_introducer)
    }

    /// The spaces and tabs on the blank lines below the introducer, as
    /// [`BlankRun::whitespace`] holds them. See
    /// [`blank_below_introducer`](Self::blank_below_introducer).
    pub fn whitespace_below_introducer(&self) -> &str {
        self.line_end_blanks()
            .map_or("", |blanks| &blanks.lines_below_introducer)
    }

    /// A copy of the blank lines below the introducer, for another node to
    /// take. See [`blank_below_introducer`](Self::blank_below_introducer).
    pub fn blank_run_below_introducer(&self) -> BlankRun {
        BlankRun {
            count: self.blank_below_introducer(),
            whitespace: self.whitespace_below_introducer().into(),
        }
    }

    /// Whether the stream began with a UTF-8 byte order mark. Only the first
    /// document root has one. Preserved so re-emission keeps the mark and a
    /// round-trip stays byte-for-byte.
    pub fn leading_bom(&self) -> bool {
        self.extras
            .as_ref()
            .is_some_and(|extras| extras.leading_bom)
    }

    /// Record that the stream began with a byte order mark. See
    /// [`leading_bom`](Self::leading_bom).
    pub fn set_leading_bom(&mut self, leading_bom: bool) {
        if let Some(extras) = self.extras_for(leading_bom) {
            extras.leading_bom = leading_bom;
        }
    }

    /// Whether this node is the value of a key written without its `:`, which
    /// leaves the value out with it: one in a flow mapping (`{a, b}`,
    /// `[? a]`), or an explicit one in a block mapping (`? a`). Preserved so a
    /// rebuild does not write a `:` the source never had: a template
    /// placeholder like `{{ name }}` is two such mappings, and a set
    /// (`!!set`) is usually written as such keys.
    pub fn colon_left_out(&self) -> bool {
        self.extras
            .as_ref()
            .is_some_and(|extras| extras.colon_left_out)
    }

    /// Record that the key of this value was written without its `:`. See
    /// [`colon_left_out`](Self::colon_left_out).
    pub fn set_colon_left_out(&mut self, colon_left_out: bool) {
        if let Some(extras) = self.extras_for(colon_left_out) {
            extras.colon_left_out = colon_left_out;
        }
    }

    /// Whether the caller chose the style of this assigned scalar, with a
    /// `YAMLRocksScalar`, so the one it replaces has no say in how it is
    /// written.
    pub fn style_chosen(&self) -> bool {
        self.extras
            .as_ref()
            .is_some_and(|extras| extras.style_chosen)
    }

    /// Record that the caller chose the style of this scalar. See
    /// [`style_chosen`](Self::style_chosen).
    pub fn set_style_chosen(&mut self, style_chosen: bool) {
        if let Some(extras) = self.extras_for(style_chosen) {
            extras.style_chosen = style_chosen;
        }
    }

    /// Record the blank lines below the introducer. See
    /// [`blank_below_introducer`](Self::blank_below_introducer).
    pub fn set_blank_below_introducer(&mut self, blank_lines: BlankRun) {
        let BlankRun { count, whitespace } = blank_lines;
        if let Some(extras) = self.extras_for(count != 0) {
            extras.blank_below_introducer = count;
        }
        if let Some(blanks) = self.line_end_blanks_for(!whitespace.is_empty()) {
            blanks.lines_below_introducer = whitespace;
        }
    }

    /// Record the blank lines above this node's leading block. See
    /// [`blank_before`](Self::blank_before).
    pub fn set_blank_before(&mut self, blank_lines: BlankRun) {
        self.blank_before = blank_lines.count;
        self.set_whitespace_before(blank_lines.whitespace);
    }

    /// Take the blank lines above this node's leading block off it.
    pub fn take_blank_before(&mut self) -> BlankRun {
        let blank_lines = self.comments().blank_run_before();
        self.set_blank_before(BlankRun::default());
        blank_lines
    }

    /// Record the spaces and tabs on the blank lines above this node. See
    /// [`Comments::whitespace_before`].
    fn set_whitespace_before(&mut self, whitespace: Box<str>) {
        if let Some(blanks) = self.line_end_blanks_for(!whitespace.is_empty()) {
            blanks.lines_before = whitespace;
        }
    }

    /// The blanks at the ends of this node's lines, for a write that stores
    /// `needed` something. `None` for a write of no blanks to a node without
    /// any, as for [`extras_for`](Self::extras_for).
    fn line_end_blanks_for(&mut self, needed: bool) -> Option<&mut LineEndBlanks> {
        let blanks = &mut self.extras_for(needed)?.line_end_blanks;
        if needed {
            Some(blanks.get_or_insert_with(Box::default))
        } else {
            blanks.as_deref_mut()
        }
    }

    /// The blanks at the ends of this node's lines, if any line has them.
    fn line_end_blanks(&self) -> Option<&LineEndBlanks> {
        self.extras.as_ref()?.line_end_blanks.as_deref()
    }

    /// The spaces and tabs the `---` of this document's own line ends in. Only
    /// a document root has any.
    pub fn blanks_behind_start_marker(&self) -> &str {
        self.line_end_blanks()
            .map_or("", |blanks| &blanks.start_marker)
    }

    /// Record the blanks behind the `---`. See
    /// [`blanks_behind_start_marker`](Self::blanks_behind_start_marker).
    pub fn set_blanks_behind_start_marker(&mut self, blanks: Box<str>) {
        if let Some(line_ends) = self.line_end_blanks_for(!blanks.is_empty()) {
            line_ends.start_marker = blanks;
        }
    }

    /// The spaces and tabs that end the line introducing this node (its key's
    /// `:`, or its bare `-`), behind the anchor and tag on it. Empty where the
    /// node or a comment follows on that line.
    ///
    /// They stay with the entry: a new value that starts below the line keeps
    /// them. For a value an include directive resolved to, these are the ones
    /// above the directive.
    pub fn blanks_behind_introducer(&self) -> &str {
        self.line_end_blanks()
            .map_or("", |blanks| &blanks.introducer)
    }

    /// Whether an edit gave this node, loaded without any, an anchor or a tag.
    /// For an empty value (`key:`), those take the place of the blanks behind
    /// the introducer.
    pub fn gained_properties(&self) -> bool {
        let Some(SourcePlace::Retouched { text, .. }) = self.source_place() else {
            return false;
        };
        let loaded_bare = text.anchor.is_none() && text.tag.is_none();
        loaded_bare && (self.anchor().is_some() || self.tag().is_some())
    }

    /// Record the blanks that end the introducer's line. See
    /// [`blanks_behind_introducer`](Self::blanks_behind_introducer).
    pub fn set_blanks_behind_introducer(&mut self, blanks: Box<str>) {
        if let Some(line_ends) = self.line_end_blanks_for(!blanks.is_empty()) {
            line_ends.introducer = blanks;
        }
    }

    /// The spaces and tabs behind an anchor and tag that have a line of their
    /// own, below the introducer or above the content of a document, or that
    /// end the line of its `---`.
    pub fn blanks_behind_properties(&self) -> &str {
        self.line_end_blanks()
            .map_or("", |blanks| &blanks.properties)
    }

    /// Record the blanks behind an anchor and tag on their own line. See
    /// [`blanks_behind_properties`](Self::blanks_behind_properties).
    pub fn set_blanks_behind_properties(&mut self, blanks: Box<str>) {
        if let Some(line_ends) = self.line_end_blanks_for(!blanks.is_empty()) {
            line_ends.properties = blanks;
        }
    }

    /// Record the blanks this value's line ends in. See
    /// [`Comments::blanks_behind_value`].
    pub fn set_blanks_behind_value(&mut self, blanks: Box<str>) {
        if let Some(line_ends) = self.line_end_blanks_for(!blanks.is_empty()) {
            line_ends.value = blanks;
        }
    }

    /// Record the blanks the inline comment ends in. See
    /// [`Comments::blanks_behind_inline`].
    pub fn set_blanks_behind_inline(&mut self, blanks: Box<str>) {
        if let Some(line_ends) = self.line_end_blanks_for(!blanks.is_empty()) {
            line_ends.inline_comment = blanks;
        }
    }

    /// The blanks counted in [`value_pad`](Self::value_pad) as written, where
    /// one of them is a tab (`key:\tvalue`). Empty for spaces only, and where
    /// that count changed since: the tab was in front of something else then.
    pub fn blanks_before_value(&self) -> &str {
        self.line_end_blanks()
            .map(|blanks| &*blanks.before_value)
            .filter(|blanks| blanks.len() == usize::from(self.value_pad))
            .unwrap_or_default()
    }

    /// Record the blanks between the introducer of this node and what follows
    /// on its line. See [`blanks_before_value`](Self::blanks_before_value).
    pub fn set_blanks_before_value(&mut self, blanks: Box<str>) {
        if let Some(line_ends) = self.line_end_blanks_for(!blanks.is_empty()) {
            line_ends.before_value = blanks;
        }
    }

    /// The blanks in front of this node, from the first tab on, where it
    /// starts a line below its `key:` or `-` (or its anchor and tag do). A tab
    /// is no indentation, so the spaces in front of it are, and these part
    /// them from the node. They count in how far in that line stands (see
    /// [`indentation`](Self::indentation)).
    ///
    /// For a document root, all blanks in front of it, spaces too: nothing else
    /// says how far in a root stands that is no block collection.
    pub fn blanks_at_line_start(&self) -> &str {
        self.line_end_blanks()
            .map_or("", |blanks| &blanks.at_line_start)
    }

    /// Record the blanks at the start of the node's line. See
    /// [`blanks_at_line_start`](Self::blanks_at_line_start).
    pub fn set_blanks_at_line_start(&mut self, blanks: Box<str>) {
        if let Some(line_ends) = self.line_end_blanks_for(!blanks.is_empty()) {
            line_ends.at_line_start = blanks;
        }
    }

    /// Record the blanks in front of the inline comment, where one of them is a
    /// tab. See [`Comments::blanks_before_inline`].
    pub fn set_blanks_before_inline(&mut self, blanks: Box<str>) {
        if let Some(line_ends) = self.line_end_blanks_for(!blanks.is_empty()) {
            line_ends.before_inline = blanks;
        }
    }

    /// The blanks around this node in a flow collection, for a write that
    /// stores `needed` something, as for
    /// [`line_end_blanks_for`](Self::line_end_blanks_for).
    fn flow_blanks_for(&mut self, needed: bool) -> Option<&mut FlowBlanks> {
        let blanks = &mut self.extras_for(needed)?.flow_blanks;
        if needed {
            Some(blanks.get_or_insert_with(Box::default))
        } else {
            blanks.as_deref_mut()
        }
    }

    /// The blanks around this node in a flow collection, if any are recorded.
    fn flow_blanks(&self) -> Option<&FlowBlanks> {
        self.extras.as_ref()?.flow_blanks.as_deref()
    }

    /// The blanks behind the opening bracket of this flow collection and those
    /// in front of its closing one (`[ 1 ]`), for one that `holds_entries` or
    /// not. An empty one (`[ ]`) is written with the first alone. It has them
    /// in front of its closing bracket as well, so a first entry gets them on
    /// both sides.
    ///
    /// Line breaks are those of the entries, or of there being none: a
    /// collection that was emptied, or got its first entry, has none.
    pub fn blanks_inside_brackets(&self, holds_entries: bool) -> (&str, &str) {
        let Some(blanks) = self.flow_blanks() else {
            return ("", "");
        };

        let breaks_line =
            blanks.behind_opener.contains('\n') || blanks.before_closer.contains('\n');
        if blanks.loaded_empty == holds_entries && breaks_line {
            return ("", "");
        }
        (&blanks.behind_opener, &blanks.before_closer)
    }

    /// Record the blanks inside the brackets of this flow collection, which is
    /// as it was loaded. See
    /// [`blanks_inside_brackets`](Self::blanks_inside_brackets).
    pub fn set_blanks_inside_brackets(&mut self, behind_opener: Box<str>, before_closer: Box<str>) {
        let needed = !behind_opener.is_empty() || !before_closer.is_empty();
        let is_empty = self.flow_entry_count() == 0;
        if let Some(blanks) = self.flow_blanks_for(needed) {
            blanks.behind_opener = behind_opener;
            blanks.before_closer = before_closer;
            blanks.loaded_empty = is_empty;
        }
    }

    /// The line break this flow collection has between a `,` and the entry
    /// behind it, with the indentation of that entry. The first one, where
    /// they differ: an entry with another has that recorded itself.
    pub fn entry_line(&self) -> Option<&str> {
        self.flow_blanks()
            .map(|blanks| &*blanks.entry_line)
            .filter(|line| !line.is_empty())
    }

    /// Record the line break between the entries. See
    /// [`entry_line`](Self::entry_line).
    pub fn set_entry_line(&mut self, line: Box<str>) {
        if let Some(blanks) = self.flow_blanks_for(!line.is_empty()) {
            blanks.entry_line = line;
        }
    }

    /// Whether this flow collection has a `,` behind its last entry (`[1,]`).
    pub fn has_trailing_comma(&self) -> bool {
        self.flow_blanks()
            .is_some_and(|blanks| blanks.trailing_comma)
    }

    /// Record whether the last entry has a `,` behind it. The blanks in front
    /// of that comma, recorded with the last entry, move to the collection.
    /// See [`blanks_before_trailing_comma`](Self::blanks_before_trailing_comma).
    pub fn set_trailing_comma(&mut self, trailing_comma: bool) {
        let before = match (trailing_comma, self.flow_entry_end_mut()) {
            // Moved, not copied: the text can be as long as the source.
            (true, Some(last)) => last
                .flow_blanks_for(false)
                .map(|blanks| std::mem::take(&mut blanks.before_indicator))
                .unwrap_or_default(),
            _ => Box::default(),
        };

        if let Some(blanks) = self.flow_blanks_for(trailing_comma) {
            blanks.trailing_comma = trailing_comma;
            blanks.before_trailing_comma = before;
        }
    }

    /// The blanks in front of the `,` behind the last entry (`[1, 2 ,]`). They
    /// are those of the place, not of the entry: they stay where the last
    /// entry is removed, or gets another behind it, as they do in an edit of
    /// the source.
    pub fn blanks_before_trailing_comma(&self) -> &str {
        self.flow_blanks()
            .map_or("", |blanks| &blanks.before_trailing_comma)
    }

    /// The node the last entry of this collection ends with: the value of its
    /// last pair, or its last item.
    fn flow_entry_end_mut(&mut self) -> Option<&mut Self> {
        match &mut self.kind {
            YamlNodeKind::Mapping(pairs) => pairs.last_mut().map(|(_, value)| value),
            YamlNodeKind::Sequence(items) => items.last_mut(),
            _ => None,
        }
    }

    /// The blanks between this node and the `,` or `:` behind it in a flow
    /// collection (`[1 , 2]`, `{a : 1}`).
    pub fn blanks_before_indicator(&self) -> &str {
        self.flow_blanks()
            .map_or("", |blanks| &blanks.before_indicator)
    }

    /// Record the blanks in front of the `,` or `:` behind this node. See
    /// [`blanks_before_indicator`](Self::blanks_before_indicator).
    pub fn set_blanks_before_indicator(&mut self, before: Box<str>) {
        if let Some(blanks) = self.flow_blanks_for(!before.is_empty()) {
            blanks.before_indicator = before;
        }
    }

    /// The blanks between this node and the `,` or `:` in front of it in a
    /// flow collection (`[1,2]`, `{a:  1}`). `None` for what the emitter
    /// writes itself, one space, and for the line break its collection has
    /// between entries, which [`FlowGap::between`] knows. For a value left out
    /// (`{a:, b: 1}`) these are all the blanks behind its `:`.
    pub fn blanks_behind_indicator(&self) -> Option<&str> {
        if self.behind_indicator == BehindIndicator::Nothing {
            return Some("");
        }

        self.flow_blanks()?.behind_indicator.as_deref()
    }

    /// Record the blanks behind the `,` or `:` in front of this node. See
    /// [`blanks_behind_indicator`](Self::blanks_behind_indicator).
    pub fn set_blanks_behind_indicator(&mut self, behind: Option<Box<str>>) {
        self.behind_indicator = match behind.as_deref() {
            Some("") => BehindIndicator::Nothing,
            _ => BehindIndicator::Recorded,
        };
        self.store_blanks_behind_indicator(behind.filter(|blanks| !blanks.is_empty()));
    }

    /// Record that the `,` in front of this entry has the line break behind it
    /// that is the [`entry_line`](Self::entry_line) of its collection.
    pub fn set_on_entry_line(&mut self) {
        self.behind_indicator = BehindIndicator::EntryLine;
        self.store_blanks_behind_indicator(None);
    }

    fn store_blanks_behind_indicator(&mut self, stored: Option<Box<str>>) {
        if let Some(blanks) = self.flow_blanks_for(stored.is_some()) {
            blanks.behind_indicator = stored;
        }
    }

    /// Forget the blanks behind the `:` of a value left out (`{a:, b: 1}`),
    /// which part that `:` from what follows, for a value written there.
    pub fn forget_blanks_of_left_out_value(&mut self) {
        if self.behind_indicator != BehindIndicator::EntryLine {
            self.set_blanks_behind_indicator(None);
        }
    }

    /// Whether this entry of a flow collection has a line break between it
    /// and the `,` in front of it.
    fn opens_a_line(&self) -> bool {
        self.behind_indicator == BehindIndicator::EntryLine
            || self
                .flow_blanks()
                .and_then(|blanks| blanks.behind_indicator.as_deref())
                .is_some_and(|blanks| blanks.contains('\n'))
    }

    /// Swap what is in front of this node with what is in front of `other`,
    /// both entries of one flow collection.
    fn swap_blanks_behind_indicator(&mut self, other: &mut Self) {
        std::mem::swap(&mut self.behind_indicator, &mut other.behind_indicator);

        let own = self.take_stored_behind_indicator();
        let others = other.take_stored_behind_indicator();
        self.store_blanks_behind_indicator(others);
        other.store_blanks_behind_indicator(own);
    }

    fn take_stored_behind_indicator(&mut self) -> Option<Box<str>> {
        self.flow_blanks_for(false)?.behind_indicator.take()
    }

    /// Take the place of `replaced` in its flow collection: the blanks in front
    /// of it and behind it are those of the place. The ones inside a flow
    /// collection's own brackets are part of its text, so this node keeps its
    /// own.
    pub fn take_flow_place_of(&mut self, replaced: &Self) {
        self.set_blanks_before_indicator(replaced.blanks_before_indicator().into());
        self.set_blanks_behind_indicator(replaced.blanks_behind_indicator().map(Box::from));
        self.behind_indicator = replaced.behind_indicator;
    }

    /// Take over all blanks of `original`, which this node is a copy of: those
    /// of its place, and those inside its brackets.
    pub fn copy_flow_layout_of(&mut self, original: &Self) {
        self.behind_indicator = original.behind_indicator;
        if let Some(blanks) = original.flow_blanks() {
            self.extras_mut().flow_blanks = Some(Box::new(blanks.clone()));
        }
    }

    /// Forget the blanks inside the brackets of this collection, which is no
    /// longer written with any, and those around it in a flow collection.
    pub fn forget_flow_layout(&mut self) {
        self.behind_indicator = BehindIndicator::default();
        if let Some(extras) = self.extras_for(false) {
            extras.flow_blanks = None;
        }
    }

    /// Set the verbatim source of this scalar, which the emitter replays while
    /// the node is unmodified (see [`Comments::raw`]).
    pub fn set_raw(&mut self, raw: Option<String>) {
        if let Some(extras) = self.extras_for(raw.is_some()) {
            extras.raw = raw.map(String::into_boxed_str);
        }
    }

    /// Whether the verbatim source of this scalar ([`Comments::raw`]) still is
    /// its text. An edit ends that. A copy of a parsed scalar counts as an
    /// edit where it is written, but its text is the one it was copied with
    /// until an edit changes the copy itself.
    pub fn replays_raw(&self) -> bool {
        !self.modified || self.raw_was_copied()
    }

    /// Whether the verbatim source of this scalar was copied along with its
    /// text, and no edit changed it since.
    pub fn raw_was_copied(&self) -> bool {
        self.extras
            .as_deref()
            .is_some_and(|extras| extras.raw_was_copied)
    }

    /// Say whether the verbatim source of this scalar was copied along with
    /// its text (see [`replays_raw`](Self::replays_raw)).
    pub fn set_raw_was_copied(&mut self, was_copied: bool) {
        if let Some(extras) = self.extras_for(was_copied) {
            extras.raw_was_copied = was_copied;
        }
    }

    /// For a plain or quoted scalar over several lines in a flow collection or
    /// behind a `?`: the lowest column its further lines could start in where
    /// it was loaded, one past that of the block mapping or sequence around it.
    /// Kept so that they move along with what they are in, as the other lines
    /// of a flow collection do. `None` for any other node.
    pub fn text_floor(&self) -> Option<usize> {
        self.extras
            .as_deref()
            .and_then(|extras| extras.text_floor)
            .map(|floor| floor as usize)
    }

    /// Take the [`text_floor`](Self::text_floor) of `original`, whose text this
    /// scalar is written with.
    pub fn copy_text_floor_of(&mut self, original: &Self) {
        let floor = original
            .extras
            .as_deref()
            .and_then(|extras| extras.text_floor);
        if let Some(extras) = self.extras_for(floor.is_some()) {
            extras.text_floor = floor;
        }
    }

    /// Record the [`text_floor`](Self::text_floor) of a scalar that keeps the
    /// source of its lines.
    pub fn set_text_floor(&mut self, floor: u32) {
        let spans_lines = !matches!(
            self.kind,
            YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded)
        ) && self
            .comments()
            .raw
            .is_some_and(|raw| raw.contains(['\n', '\r']));
        if spans_lines {
            self.extras_mut().text_floor = Some(floor);
        }
    }

    /// The comment lines below this node, to change in place.
    pub fn foot_comments_mut(&mut self) -> &mut Vec<FootComment> {
        &mut self.extras_mut().foot_comments
    }

    /// Take the comment lines below this node off it.
    pub fn take_foot_comments(&mut self) -> Vec<FootComment> {
        self.extras
            .as_mut()
            .map(|extras| std::mem::take(&mut extras.foot_comments))
            .unwrap_or_default()
    }

    /// Replace the comment lines below this node.
    pub fn set_foot_comments(&mut self, foot: Vec<FootComment>) {
        if let Some(extras) = self.extras_for(!foot.is_empty()) {
            extras.foot_comments = foot;
        }
    }

    /// A copy of this node's comments and spacing as one [`Comments`] value,
    /// for a record that outlives the node's own (an edit's snapshot of what
    /// was loaded).
    pub fn to_comments(&self) -> Comments {
        self.comments().to_comments()
    }

    /// The same for a copy of this node at another place, where a tab in front
    /// of its comment becomes a space.
    pub fn to_comments_of_copy(&self) -> Comments {
        Comments {
            blanks_before_inline: Box::default(),
            ..self.to_comments()
        }
    }

    /// Replace this node's comments and spacing with `comments`.
    pub fn set_comments(&mut self, comments: Comments) {
        let Comments {
            blank_before,
            head,
            inline,
            inline_spaces,
            inline_unspaced,
            inline_before_value,
            value_pad,
            compact,
            raw,
            foot,
            modified,
            blanks_behind_value,
            blanks_behind_inline,
            blanks_before_inline,
            whitespace_before,
        } = comments;

        self.blank_before = blank_before;
        self.inline_before_value = inline_before_value;
        self.value_pad = value_pad;
        self.compact = compact;
        self.modified = modified;

        self.set_head_comments(head);
        self.set_inline_comment(inline);
        self.set_inline_spaces(inline_spaces);
        self.set_inline_unspaced(inline_unspaced);
        self.set_raw(raw);
        self.set_foot_comments(foot);
        self.set_blanks_behind_value(blanks_behind_value);
        self.set_blanks_behind_inline(blanks_behind_inline);
        self.set_blanks_before_inline(blanks_before_inline);
        self.set_whitespace_before(whitespace_before);
    }

    /// Take this node's comments and spacing out, leaving it with none, as a
    /// fresh node has.
    pub fn take_comments(&mut self) -> Comments {
        let mut comments = Comments {
            blank_before: std::mem::take(&mut self.blank_before),
            inline_before_value: std::mem::take(&mut self.inline_before_value),
            value_pad: std::mem::take(&mut self.value_pad),
            compact: std::mem::take(&mut self.compact),
            modified: std::mem::take(&mut self.modified),
            ..Comments::default()
        };
        if let Some(extras) = &mut self.extras {
            comments.head = std::mem::take(&mut extras.head_comments);
            comments.inline = extras.inline_comment.take().map(String::from);
            comments.inline_spaces = std::mem::take(&mut extras.inline_spaces);
            comments.inline_unspaced = std::mem::take(&mut extras.inline_unspaced);
            comments.raw = extras.raw.take().map(String::from);
            comments.foot = std::mem::take(&mut extras.foot_comments);
            if let Some(blanks) = &mut extras.line_end_blanks {
                comments.blanks_behind_value = std::mem::take(&mut blanks.value);
                comments.blanks_behind_inline = std::mem::take(&mut blanks.inline_comment);
                comments.blanks_before_inline = std::mem::take(&mut blanks.before_inline);
                comments.whitespace_before = std::mem::take(&mut blanks.lines_before);
            }
        }
        comments
    }

    /// Take over the trivia of `replaced`, the comments of the node this one
    /// replaces in its slot. [`Comments::adopt_position_from`] says which.
    pub fn adopt_position_from(&mut self, replaced: Comments) {
        let mut comments = self.take_comments();
        comments.adopt_position_from(replaced);
        self.set_comments(comments);
    }

    /// If this node was produced by resolving an `!include` directive, records
    /// the original directive so it can be restored when writing the file that
    /// contained it. `None` for ordinary nodes, which is nearly all of them.
    pub fn source(&self) -> Option<&IncludeSource> {
        self.extras.as_ref()?.source.as_deref()
    }

    /// The `file_id` of the file this node's content is written in. That is the
    /// file of its span, except for a secret: its span is that of the
    /// `!secret`, where the value stands.
    pub fn content_file_id(&self) -> u32 {
        self.source()
            .and_then(|source| source.content_source().secret())
            .map_or(self.span.file_id, |origin| origin.file.file_id)
    }

    /// The include source of this node, to change in place.
    pub fn source_mut(&mut self) -> Option<&mut IncludeSource> {
        self.extras.as_mut()?.source.as_deref_mut()
    }

    /// The include source of this node next to its content, for changing the
    /// content by what the source records.
    pub fn source_and_kind_mut(&mut self) -> (Option<&IncludeSource>, &mut YamlNodeKind) {
        let source = self
            .extras
            .as_ref()
            .and_then(|extras| extras.source.as_deref());
        (source, &mut self.kind)
    }

    /// Set or clear the include source.
    pub fn set_source(&mut self, source: Option<Box<IncludeSource>>) {
        if let Some(extras) = self.extras_for(source.is_some()) {
            extras.source = source;
        }
    }

    /// Take the include source off this node.
    pub fn take_source(&mut self) -> Option<Box<IncludeSource>> {
        self.extras.as_mut()?.source.take()
    }

    /// The `%YAML`/`%TAG` directives that introduced this document, in source
    /// order and without their leading `%` (`TAG !e! tag:example.com,2020:`).
    /// Only meaningful on a document root node; empty for nested nodes. Preserved
    /// so re-emission after an edit keeps a `%TAG` handle in scope (dropping it
    /// would leave a `!e!foo` node with an undefined handle that no longer
    /// reloads).
    pub fn directives(&self) -> &[String] {
        self.extras
            .as_ref()
            .map_or(&[], |extras| &extras.directives)
    }

    /// Replace the `%YAML`/`%TAG` directives of this document root.
    pub fn set_directives(&mut self, directives: Box<[String]>) {
        if let Some(extras) = self.extras_for(!directives.is_empty()) {
            extras.directives = directives;
        }
    }

    /// Take the directives off this document root.
    pub fn take_directives(&mut self) -> Box<[String]> {
        self.extras
            .as_mut()
            .map(|extras| std::mem::take(&mut extras.directives))
            .unwrap_or_default()
    }

    /// The empty documents next to this document root in its stream. Only set
    /// on a document root, and only by the round-trip composer; `None` for
    /// nested nodes and for a root with no empty neighbours. See
    /// [`EmptyDocuments`].
    pub fn empty_documents(&self) -> Option<&EmptyDocuments> {
        self.extras.as_ref()?.empty_documents.as_deref()
    }

    /// The empty documents next to this root, to change in place.
    pub fn empty_documents_mut(&mut self) -> Option<&mut EmptyDocuments> {
        self.extras.as_mut()?.empty_documents.as_deref_mut()
    }

    /// The empty documents of this root, created empty when it had none.
    pub fn empty_documents_or_default(&mut self) -> &mut EmptyDocuments {
        self.extras_mut()
            .empty_documents
            .get_or_insert_with(Box::default)
    }

    /// Set or clear the empty documents next to this root.
    pub fn set_empty_documents(&mut self, empty_documents: Option<Box<EmptyDocuments>>) {
        if let Some(extras) = self.extras_for(empty_documents.is_some()) {
            extras.empty_documents = empty_documents;
        }
    }

    /// Take the empty documents next to this root off it.
    pub fn take_empty_documents(&mut self) -> Option<Box<EmptyDocuments>> {
        self.extras.as_mut()?.empty_documents.take()
    }

    /// The document's source text, which it is written back as while nothing
    /// in it changed. Only set on a document root, and only by the round-trip
    /// composer; `None` for nested nodes. See [`DocumentText`].
    pub fn document_text(&self) -> Option<&DocumentText> {
        self.extras.as_ref()?.document_text.as_deref()
    }

    /// The document's source text, to change in place.
    pub fn document_text_mut(&mut self) -> Option<&mut DocumentText> {
        self.extras.as_mut()?.document_text.as_deref_mut()
    }

    /// Set or clear the document's source text.
    pub fn set_document_text(&mut self, document_text: Option<Box<DocumentText>>) {
        if let Some(extras) = self.extras_for(document_text.is_some()) {
            extras.document_text = document_text;
        }
    }

    /// Take the document's source text off this root.
    pub fn take_document_text(&mut self) -> Option<Box<DocumentText>> {
        self.extras.as_mut()?.document_text.take()
    }

    /// The blank lines at the edges of this document. Only set on a document
    /// root, and only when it has any. See [`DocumentSpacing`].
    pub fn document_spacing(&self) -> Option<&DocumentSpacing> {
        self.extras.as_ref()?.document_spacing.as_deref()
    }

    /// The blank lines at the edges of this document, for a write that stores
    /// some: there are none to start with.
    pub fn document_spacing_or_default(&mut self) -> &mut DocumentSpacing {
        self.extras_mut()
            .document_spacing
            .get_or_insert_with(Box::default)
    }

    /// Set or clear the blank lines at the edges of this document.
    pub fn set_document_spacing(&mut self, spacing: Option<Box<DocumentSpacing>>) {
        if let Some(extras) = self.extras_for(spacing.is_some()) {
            extras.document_spacing = spacing;
        }
    }

    /// Take the blank lines at the edges of this document off its root.
    pub fn take_document_spacing(&mut self) -> Option<Box<DocumentSpacing>> {
        self.extras.as_mut()?.document_spacing.take()
    }

    /// A number no other node shares, for a scalar or null created after
    /// loading (an edit) or one the source wrote with no position (an empty
    /// `?` key); `0` for every other node. Those nodes all sit at
    /// `Span::default()`, so their span cannot tell two of them apart, and a
    /// path step needs that to stay on the key node it was made from (see
    /// [`origin`](Self::origin)). A clone keeps it. Being nonzero is what
    /// tells the emitter a collection was added by an edit.
    ///
    /// A node that replaces a sequence item takes over that item's
    /// [`item_id`](Self::item_id) as its serial, so a path step to the item
    /// stays on it.
    pub fn serial(&self) -> u64 {
        self.extras.as_ref().map_or(0, |extras| extras.serial)
    }

    /// Set the serial; `0` makes this node a loaded one again.
    pub fn set_serial(&mut self, serial: u64) {
        if let Some(extras) = self.extras_for(serial != 0) {
            extras.serial = serial;
        }
    }

    /// What of the source text this node still holds after an edit, so it
    /// can be written into a copy of that source. Any change to this node
    /// that it cannot describe drops it, as the text around it then no longer
    /// says what the node does. See [`SourcePlace`].
    pub fn source_place(&self) -> Option<&SourcePlace> {
        self.extras.as_ref()?.source_place.as_deref()
    }

    /// What the source still holds of this node, to change in place.
    pub fn source_place_mut(&mut self) -> Option<&mut SourcePlace> {
        self.extras.as_mut()?.source_place.as_deref_mut()
    }

    /// Set or clear what the source still holds of this node.
    pub fn set_source_place(&mut self, place: Option<Box<SourcePlace>>) {
        if let Some(extras) = self.extras_for(place.is_some()) {
            extras.source_place = place;
        }
    }

    /// Take the record of what the source holds of this node off it.
    pub fn take_source_place(&mut self) -> Option<Box<SourcePlace>> {
        self.extras.as_mut()?.source_place.take()
    }

    /// This node, given a [`serial`](Self::serial) no other node has.
    pub fn with_fresh_serial(mut self) -> Self {
        // Only uniqueness matters, so no ordering with other memory is needed.
        self.set_serial(LAST_SERIAL.fetch_add(1, Ordering::Relaxed) + 1);
        self
    }

    /// Where this node came from: two key nodes of one mapping always differ
    /// in it, even when the source gave neither a position.
    pub fn origin(&self) -> NodeOrigin {
        NodeOrigin {
            span: self.span,
            serial: self.serial(),
        }
    }

    /// Which item of its sequence this node is: its serial when it has one,
    /// else where it starts in the source.
    ///
    /// Two loaded items of one sequence never start at the same byte of the
    /// same file, and serials are unique, so this tells every item of a
    /// sequence apart. The position is packed in above every serial, keeping
    /// the two kinds apart too. It only wraps around in a file past a
    /// terabyte, or past millions of included files.
    ///
    /// A loaded node keeps a serial of zero, which the emitter relies on (see
    /// [`serial`](Self::serial)), so its identity is derived here rather than
    /// stored at compose time, which keeps loading free of any extra work.
    pub fn item_id(&self) -> ItemId {
        let serial = self.serial();
        if serial != 0 {
            return ItemId(serial);
        }

        let file_mask = (1u64 << (63 - ITEM_OFFSET_BITS)) - 1;
        let offset_mask = (1u64 << ITEM_OFFSET_BITS) - 1;
        let file = (u64::from(self.span.file_id) & file_mask) << ITEM_OFFSET_BITS;
        let offset = self.span.offset as u64 & offset_mask;
        ItemId(LOADED_ITEM | file | offset)
    }

    /// Make this node, an edit's replacement for a sequence item, the item
    /// `id` names, so a path step to the item it replaces lands on it.
    ///
    /// The identity goes into the serial, which an edit's node has nonzero
    /// already and keeps nonzero, so the emitter still treats it as new.
    pub fn take_over_item_id(&mut self, id: ItemId) {
        self.set_serial(id.0);
    }

    pub fn with_anchor(mut self, anchor: Option<String>) -> Self {
        self.set_anchor(anchor);
        self
    }

    pub fn with_tag(mut self, tag: Option<String>) -> Self {
        self.set_tag(tag.map(NodeTag::from));
        self
    }

    /// The tag this node resolves by: what its tag expands to under its
    /// document's `%TAG` directives. Scalar typing, custom-tag dispatch, merge
    /// keys and the include family all decide by this, so a redefined handle
    /// (`%TAG !! tag:example.com,2000:` and then `!!int 5`) reads the way the
    /// fast decoder reads it.
    pub fn resolved_tag(&self) -> Option<&str> {
        self.tag().map(NodeTag::resolved)
    }

    pub fn with_comments(mut self, comments: Comments) -> Self {
        self.set_comments(comments);
        self
    }

    /// The schema this document root reads under, given `options_schema`,
    /// the one the load's options select: the schema its own `%YAML`
    /// directive picks, when it has one (see [`Schema::for_document`]).
    pub fn document_schema(&self, options_schema: Schema) -> Schema {
        options_schema.for_document(crate::version::declared_version(self.directives()))
    }

    pub fn with_style(mut self, style: NodeStyle) -> Self {
        self.style = style;
        self
    }

    /// Mark this node as modified (for diff-based emission).
    ///
    /// Whatever source text it had no longer holds. A node an edit added
    /// keeps that mark: it has no text either way, and the mark is what lets
    /// its collection write it into the source, or forget it again.
    pub fn mark_modified(&mut self) {
        self.modified = true;
        self.set_raw_was_copied(false);
        if !self.is_added() {
            self.set_source_place(None);
        }
    }

    /// Whether an edit added this node to its collection: the key of a new
    /// entry, or a new item (see [`SourcePlace::Added`]).
    pub fn is_added(&self) -> bool {
        matches!(self.source_place(), Some(SourcePlace::Added))
    }

    /// Mark this collection modified by the deletion of `removed`, whose
    /// positions count the entries it had right before. `unedited` is its text
    /// from then, when it was still as loaded (see [`unedited_text`]).
    ///
    /// [`unedited_text`]: Self::unedited_text
    pub fn mark_entries_removed(
        &mut self,
        unedited: Option<ReplacedText>,
        mut removed: Vec<RemovedEntry>,
    ) {
        let mut first_entry_went = false;
        if self.style == NodeStyle::Flow {
            self.hand_over_flow_blanks(&mut removed);
            first_entry_went = self.hand_over_opening_comments(&mut removed);
            self.keep_opening_comments_in_brackets(&mut removed);
        }

        self.record_entries_removed(unedited, removed, first_entry_went);
    }

    /// Record the deletion of `removed` for the write in place, as
    /// [`mark_entries_removed`](Self::mark_entries_removed) says.
    /// `first_entry_went` is what
    /// [`hand_over_opening_comments`](Self::hand_over_opening_comments) said.
    fn record_entries_removed(
        &mut self,
        unedited: Option<ReplacedText>,
        mut removed: Vec<RemovedEntry>,
        first_entry_went: bool,
    ) {
        // An entry an edit added was never in the source: without it, the
        // collection is what it was before it came.
        if !removed.is_empty() && removed.iter().all(RemovedEntry::is_added) {
            // The last first, so the positions of the others still hold.
            let mut positions: Vec<usize> = removed.iter().map(|entry| entry.position).collect();
            positions.sort_unstable_by(|a, b| b.cmp(a));
            for position in positions {
                self.forget_entry(position);
            }
            // A first entry that went had the comments that open the
            // collection, and may have left others than it took over to the
            // one that is first now. Only a changed collection gets those
            // written: it is changed the way one that lost entries is, having
            // lost none.
            if first_entry_went {
                self.modified = true;
                match (self.source_place(), unedited) {
                    (None, Some(text)) => {
                        self.set_source_place(Some(Box::new(SourcePlace::WithoutEntries {
                            text,
                            removed: RemovedEntries::default(),
                        })));
                    }
                    // Written with another comment or anchor of its own, its
                    // entries are copied from the source as they are, opening
                    // comments included: only a rebuild writes what is left.
                    (Some(SourcePlace::Retouched { .. } | SourcePlace::Rewritten { .. }), _) => {
                        self.set_source_place(None);
                    }
                    _ => {}
                }
            }
            return;
        }

        self.modified = true;

        // An entry an edit added has no lines to take out, so the source can
        // no longer be copied around it. Keeping the deleted entries would
        // only hold on to them.
        if !removed.iter().all(RemovedEntry::was_loaded) {
            if let Some(
                SourcePlace::WithoutEntries { .. }
                | SourcePlace::Retouched { .. }
                | SourcePlace::Rewritten { .. },
            ) = self.source_place()
            {
                self.set_source_place(None);
            }
            return;
        }

        let earlier = match self.source_place_mut() {
            // A value an edit put here is written whole, whatever it lost.
            Some(SourcePlace::Replacing(_) | SourcePlace::Added) => return,
            // The comments it was loaded with go along with those entries.
            Some(SourcePlace::Retouched { .. } | SourcePlace::Rewritten { .. }) => {
                self.set_source_place(None);
                return;
            }
            Some(SourcePlace::WithoutEntries { removed, .. }) => removed,
            None => {
                let Some(text) = unedited else {
                    return;
                };
                self.set_source_place(Some(Box::new(SourcePlace::WithoutEntries {
                    text,
                    removed: RemovedEntries::default(),
                })));
                let Some(SourcePlace::WithoutEntries { removed, .. }) = self.source_place_mut()
                else {
                    unreachable!("just set");
                };
                removed
            }
        };

        // Count the entries that went earlier back in.
        for entry in &mut removed {
            for gone in earlier.iter() {
                if gone.position <= entry.position {
                    entry.position += 1;
                }
            }
        }
        earlier.append(&mut removed);
        earlier.sort_by_key(|entry| entry.position);
    }

    /// Leave the blanks in front of each of the entries `removed` from this
    /// flow collection to the loaded entry that moves up into its place, which
    /// is what cutting it out of the source does. The removed one gets the
    /// others in return, so the source's layout can still be read from both.
    ///
    /// The one behind the opening bracket has none of its own. An entry an
    /// edit added has none either: it is written next to those that have.
    fn hand_over_flow_blanks(&mut self, removed: &mut [RemovedEntry]) {
        let count = self.flow_entry_count();
        let is_loaded = |collection: &Self, index: usize| {
            collection
                .flow_entry_start(index)
                .is_some_and(|entry| !entry.is_added())
        };

        // The first loaded entry left moves up to the opening bracket, or
        // behind entries an edit added, which have no gap of their own to
        // leave it. So it keeps the gap it had.
        let Some(first_loaded) = (0..count).find(|&index| is_loaded(self, index)) else {
            return;
        };

        // The loaded entry behind the removed one, kept from one removed entry
        // to the one before it: the entries in between are read once, however
        // many an edit removed or added.
        let mut searched_from = count;
        let mut next_loaded = None;

        // From the back, so that of a run the blanks of the first one stay.
        for (earlier, gone) in removed.iter_mut().enumerate().rev() {
            if gone.position == 0 || gone.is_added() {
                continue;
            }

            let from = gone.position - earlier;
            if from <= first_loaded {
                continue;
            }

            if from > searched_from {
                searched_from = count;
                next_loaded = None;
            }
            if let Some(found) = (from..searched_from).find(|&index| is_loaded(self, index)) {
                next_loaded = Some(found);
            }
            searched_from = from;

            let Some(next) = next_loaded.and_then(|index| self.flow_entry_start_mut(index)) else {
                continue;
            };

            // An entry on a line of its own goes with that line, and with
            // the blank lines above it. The next one stays on its own.
            let gone = gone.key.as_mut().unwrap_or(&mut gone.node);
            if gone.opens_a_line() && next.opens_a_line() {
                continue;
            }
            gone.swap_blanks_behind_indicator(next);
        }
    }

    /// Leave the comment lines above the first entry of this flow collection
    /// to the entry that takes its place, when it is among the entries
    /// `removed`. They open the collection (`[ # note`), and stay with it.
    ///
    /// Whatever entry is first now gets them, also one an edit added. An
    /// entry put in front of the first one took them over as well (see
    /// [`take_over_opening_comments`]), so the first entry is always the one
    /// that has them. Without any entry left the collection keeps them (see
    /// [`keep_opening_comments_in_brackets`](Self::keep_opening_comments_in_brackets)).
    ///
    /// [`take_over_opening_comments`]: Self::take_over_opening_comments
    ///
    /// Returns whether the first entry went and left another one first, with
    /// or without comments to hand over: an edit can have taken them off it.
    fn hand_over_opening_comments(&mut self, removed: &mut [RemovedEntry]) -> bool {
        let Some(gone) = removed.iter_mut().find(|gone| gone.position == 0) else {
            return false;
        };
        let Some(heir) = self.flow_entry_start_mut(0) else {
            return false;
        };

        let gone = gone.key.as_mut().unwrap_or(&mut gone.node);
        heir.take_over_opening_comments(gone);
        true
    }

    /// Keep the comments that open this flow collection when its last entry
    /// is among `removed`: without an entry to be above, they stand above the
    /// closing bracket, where an empty collection is loaded with them.
    ///
    /// Comment lines an edit set on that entry are its own, and go with it.
    fn keep_opening_comments_in_brackets(&mut self, removed: &mut [RemovedEntry]) {
        if self.flow_entry_count() > 0 {
            return;
        }
        let Some(gone) = removed.iter_mut().find(|gone| gone.position == 0) else {
            return;
        };

        let gone = gone.key.as_mut().unwrap_or(&mut gone.node);
        if gone.comments().head.is_empty() && gone.source().is_none() {
            return;
        }
        let held = gone.place_head_comments_mut();
        let (own, opening): (Vec<_>, Vec<_>) = std::mem::take(held)
            .into_iter()
            .partition(|comment| comment.set_by_edit);
        *held = own;

        let kept = opening.into_iter().map(|comment| FootComment {
            unspaced: comment.unspaced,
            line_end_blanks: comment.line_end_blanks,
            ..FootComment::in_brackets(comment.text)
        });
        self.foot_comments_mut().splice(0..0, kept);
    }

    /// Take the comment lines above `first`, until now the first entry of a
    /// flow collection, over for this node, which takes its place: a new
    /// entry in front of it, or the next one when it is deleted. They go above
    /// the ones this node has.
    ///
    /// Comment lines an edit set on `first` are its own, and stay on it.
    pub fn take_over_opening_comments(&mut self, first: &mut Self) {
        let held = first.place_head_comments_mut();
        if held.iter().all(|comment| comment.set_by_edit) {
            return;
        }

        let (own, mut opening): (Vec<_>, Vec<_>) = std::mem::take(held)
            .into_iter()
            .partition(|comment| comment.set_by_edit);
        *held = own;

        let kept = self.place_head_comments_mut();
        opening.append(kept);
        *kept = opening;
    }

    /// Mark the comment lines above this node, a copy an edit is placing, as
    /// its own: they are no comments that open the collection it lands in.
    pub fn own_head_comments(&mut self) {
        if self.comments().head.is_empty() && self.source().is_none() {
            return;
        }

        for comment in self.place_head_comments_mut() {
            comment.set_by_edit = true;
        }
    }

    /// The comment lines above this node in the file that holds it, to change
    /// them. For a value an include directive resolved to, those are the
    /// directive's: its own belong to the included file.
    fn place_head_comments_mut(&mut self) -> &mut Vec<HeadComment> {
        if self.source().is_none() {
            return self.head_comments_mut();
        }

        let source = self.source_mut().expect("checked above");
        &mut source.comments.get_or_insert_with(Box::default).head
    }

    /// The number of entries of this collection: pairs or items.
    fn flow_entry_count(&self) -> usize {
        match &self.kind {
            YamlNodeKind::Mapping(pairs) => pairs.len(),
            YamlNodeKind::Sequence(items) => items.len(),
            _ => 0,
        }
    }

    /// The node the entry at `index` of this collection starts with: the key
    /// of a pair, or the item.
    fn flow_entry_start(&self, index: usize) -> Option<&Self> {
        match &self.kind {
            YamlNodeKind::Mapping(pairs) => pairs.get(index).map(|(key, _)| key),
            YamlNodeKind::Sequence(items) => items.get(index),
            _ => None,
        }
    }

    /// As [`flow_entry_start`](Self::flow_entry_start), to change it.
    fn flow_entry_start_mut(&mut self, index: usize) -> Option<&mut Self> {
        match &mut self.kind {
            YamlNodeKind::Mapping(pairs) => pairs.get_mut(index).map(|(key, _)| key),
            YamlNodeKind::Sequence(items) => items.get_mut(index),
            _ => None,
        }
    }

    /// Count an entry an edit inserted at `index` among the entries this
    /// collection lost, as written in front of the entry that was at `index`
    /// and behind those lost before that one.
    pub fn note_entry_inserted(&mut self, index: usize) {
        let Some(SourcePlace::WithoutEntries { removed, .. }) = self.source_place_mut() else {
            return;
        };

        let position = position_among_removed(index, removed);
        for gone in removed.iter_mut() {
            if gone.position >= position {
                gone.position += 1;
            }
        }
    }

    /// Stop counting the entry at `index` among the entries this collection
    /// lost: an entry an edit added, which goes without a trace.
    fn forget_entry(&mut self, index: usize) {
        let Some(SourcePlace::WithoutEntries { removed, .. }) = self.source_place_mut() else {
            return;
        };

        let position = position_among_removed(index, removed);
        for gone in removed.iter_mut() {
            if gone.position > position {
                gone.position -= 1;
            }
        }
    }

    /// Take back the edits of this node once it is as it was loaded again:
    /// its text in the style it was written in, under the anchor and the tag
    /// and with the comments it was loaded with. A tag or a style set and set
    /// back then leaves the document as it was read, byte for byte, even when
    /// the edit in between had it rebuilt.
    ///
    /// Until then, it says what the source still holds of the node: only
    /// its text differs ([`SourcePlace::Replacing`]), only its comments or
    /// properties ([`SourcePlace::Retouched`]), or both
    /// ([`SourcePlace::Rewritten`]).
    pub fn restore_if_unedited(&mut self) {
        // A node that took the place of another is new, whatever it holds.
        if self.serial() != 0 || self.source().is_some() {
            return;
        }
        let Some(place) = self.take_source_place() else {
            return;
        };
        let settled = self.settled_place(*place);
        self.set_source_place(settled.map(Box::new));
    }

    /// What `place`, the record of this loaded node, becomes now an edit
    /// changed its text, comments or properties. `None` once it is as loaded.
    fn settled_place(&mut self, place: SourcePlace) -> Option<SourcePlace> {
        // A `Replacing` place of a loaded node is only ever made with the
        // comments it was loaded with: another comment makes it `Rewritten`.
        let (text, loaded_comments) = match place {
            SourcePlace::Retouched { text, comments }
            | SourcePlace::Rewritten { text, comments } => (text, Some(comments)),
            SourcePlace::Replacing(text) => (text, None),
            other => return Some(other),
        };
        if let Some(loaded) = &loaded_comments {
            self.space_head_as_loaded(&loaded.head);
            self.space_foot_as_loaded(&loaded.foot);
            if self.comments().inline == loaded.inline.as_deref() {
                self.set_blanks_behind_inline(loaded.blanks_behind_inline.clone());
                self.set_inline_unspaced(loaded.inline_unspaced);
            }
        }

        // The upgrade leaves out the style of a text it changed, which then
        // never reads as loaded again.
        let written_style = match &self.kind {
            YamlNodeKind::Scalar(_, style) => Some(*style),
            _ => None,
        };
        let same_text = text.style == written_style;
        let comments_alike = loaded_comments
            .as_ref()
            .is_none_or(|loaded| self.comments().written_alike(loaded.view()));
        let properties_alike = text.anchor.as_deref() == self.anchor()
            && text.tag.as_ref().map(NodeTag::written) == self.tag().map(NodeTag::written);
        if same_text && comments_alike && properties_alike {
            self.modified = false;
            return None;
        }

        Some(match (same_text, loaded_comments) {
            (true, Some(comments)) => SourcePlace::Retouched { text, comments },
            // Its text is back, under another anchor or tag: only those are
            // written anew, and the text stays as the source has it.
            (true, None) => SourcePlace::Retouched {
                text,
                comments: Box::new(self.to_comments()),
            },
            (false, Some(comments)) if !comments_alike => SourcePlace::Rewritten { text, comments },
            // Its comments are those of the source: its text, with its
            // anchor and tag, is written over the one it was loaded with.
            _ => SourcePlace::Replacing(text),
        })
    }

    /// Take the blank lines below the head comments from `loaded`, the ones the
    /// source holds there: an edit written in the source leaves them where they
    /// are. Lines set back to those loaded have all of them, the blanks at the
    /// ends of the lines, the form and column of their `#`, and their place around
    /// a `---`. Any others stand in the place of the loaded ones, above the blank
    /// lines below the last.
    ///
    /// The lines above an introducer and those below it are told apart: an
    /// edit changes one side at a time, and the other keeps what it had.
    fn space_head_as_loaded(&mut self, loaded: &[HeadComment]) {
        if self.comments().head.is_empty() {
            return;
        }

        for below_introducer in [false, true] {
            let loaded_side: Vec<&HeadComment> = loaded
                .iter()
                .filter(|comment| comment.below_introducer == below_introducer)
                .collect();
            let mut side: Vec<&mut HeadComment> = self
                .head_comments_mut()
                .iter_mut()
                .filter(|comment| comment.below_introducer == below_introducer)
                .collect();

            let set_back = side.len() == loaded_side.len()
                && side.iter().zip(&loaded_side).all(|(a, b)| a.text == b.text);
            if set_back {
                for (comment, loaded) in side.iter_mut().zip(&loaded_side) {
                    comment.blank_after = loaded.blank_after;
                    comment
                        .whitespace_after
                        .clone_from(&loaded.whitespace_after);
                    comment.line_end_blanks.clone_from(&loaded.line_end_blanks);
                    comment.unspaced = loaded.unspaced;
                    comment.column_offset = loaded.column_offset;
                    comment.above_marker = loaded.above_marker;
                    comment.behind_marker = loaded.behind_marker;
                }
                continue;
            }

            if let (Some(last), Some(last_loaded)) = (side.last_mut(), loaded_side.last()) {
                last.set_blank_after(last_loaded.blank_run_after());
            }
        }
    }

    /// Take the blank lines above the foot comments from `loaded`, as
    /// [`space_head_as_loaded`](Self::space_head_as_loaded) does for the ones
    /// below the head: lines set back to those loaded have all of them, and
    /// any others stand below the blank lines above the first.
    fn space_foot_as_loaded(&mut self, loaded: &[FootComment]) {
        if self.comments().foot.is_empty() {
            return;
        }

        let set_back = same_foot_lines(self.comments().foot, loaded);
        let foot = self.foot_comments_mut();
        if set_back {
            foot.clone_from_slice(loaded);
        } else if let Some(first) = foot.iter_mut().find(|comment| !comment.is_in_brackets()) {
            first.set_blank_before(blank_above_foot(loaded));
        }
    }

    /// The source text a value taking the place of this one is written over.
    /// `None` when there is none to point at: this node was changed or created
    /// by an edit, is the content of an include directive, or is a flow pair
    /// whose key has an anchor or a tag (`[!t k: v]`), which the pair's own
    /// text starts behind.
    pub fn replaced_text(&mut self) -> Option<ReplacedText> {
        if self.source().is_some() {
            return None;
        }
        if self.modified {
            return match *self.take_source_place()? {
                SourcePlace::Replacing(text) | SourcePlace::WithoutEntries { text, .. } => {
                    Some(text)
                }
                // Only its anchor or tag changed: the text keeps the ones it
                // was loaded with, which the new value's are written over.
                SourcePlace::Retouched { text, comments }
                    if self.comments().written_alike(comments.view()) =>
                {
                    Some(text)
                }
                // The comment the new value takes over is no longer the one
                // in the source, which a value written there would keep.
                SourcePlace::Added
                | SourcePlace::Retouched { .. }
                | SourcePlace::Rewritten { .. } => None,
            };
        }
        self.unedited_text()
    }

    /// The source text of this node as it was loaded. `None` when there is
    /// none to point at, as for [`replaced_text`](Self::replaced_text), or
    /// when an edit changed it.
    pub fn unedited_text(&self) -> Option<ReplacedText> {
        if self.source().is_some() {
            return None;
        }
        self.loaded_text()
    }

    /// The text of this node as it was loaded, in the file it was read from,
    /// also for the root of an included file. The file that includes it has
    /// only the directive, so only that file's own writer may use it.
    pub fn loaded_text(&self) -> Option<ReplacedText> {
        if self.modified || self.starts_behind_key_properties() {
            return None;
        }

        Some(ReplacedText {
            range: self.span.offset..self.end_offset,
            anchor: self.anchor().map(str::to_owned),
            tag: self.tag().cloned(),
            is_block_collection: self.is_filled_block_collection(),
            last_block_column: self
                .last_block_entry()
                .map(|last| last.span.column as usize),
            keeps_line_breaks: self.ends_in_kept_line_breaks(),
            style: match &self.kind {
                YamlNodeKind::Scalar(_, style) => Some(*style),
                _ => None,
            },
        })
    }

    /// The block collection that is the last entry of this block collection,
    /// which the comments right below its content can end.
    pub fn last_block_entry(&self) -> Option<&YamlNode> {
        let last = match &self.kind {
            YamlNodeKind::Mapping(pairs) => &pairs.last()?.1,
            YamlNodeKind::Sequence(items) => items.last()?,
            _ => return None,
        };
        (self.style == NodeStyle::Block && last.is_filled_block_collection()).then_some(last)
    }

    /// Whether this is a pair in a flow sequence that starts where its key
    /// does, past the anchor or tag of that key.
    fn starts_behind_key_properties(&self) -> bool {
        let YamlNodeKind::Mapping(pairs) = &self.kind else {
            return false;
        };
        let Some((key, _)) = pairs.first() else {
            return false;
        };

        self.style == NodeStyle::Flow
            && key.span.offset == self.span.offset
            && (key.anchor().is_some() || key.tag().is_some())
    }

    /// Whether this is a block mapping or sequence with entries, which starts
    /// on the line below its introducer.
    pub fn is_filled_block_collection(&self) -> bool {
        self.style == NodeStyle::Block
            && match &self.kind {
                YamlNodeKind::Mapping(pairs) => !pairs.is_empty(),
                YamlNodeKind::Sequence(items) => !items.is_empty(),
                _ => false,
            }
    }

    /// Whether this is a mapping or sequence between brackets.
    pub fn is_flow_collection(&self) -> bool {
        self.style == NodeStyle::Flow
            && matches!(
                self.kind,
                YamlNodeKind::Mapping(_) | YamlNodeKind::Sequence(_)
            )
    }

    /// Whether the text of this node ends in a keep-chomped block scalar.
    fn ends_in_kept_line_breaks(&self) -> bool {
        let mut last = self;
        loop {
            // The text there is still that of the value an edit replaced.
            if let Some(place) = last.source_place() {
                return place.text().is_some_and(|text| text.keeps_line_breaks);
            }
            // Its last entry may be gone, and the one left says nothing.
            if last.modified {
                return false;
            }
            last = match &last.kind {
                YamlNodeKind::Mapping(pairs) if !pairs.is_empty() => {
                    pair_end(&pairs[pairs.len() - 1])
                }
                YamlNodeKind::Sequence(items) if !items.is_empty() => &items[items.len() - 1],
                YamlNodeKind::Scalar(_, ScalarStyle::Literal | ScalarStyle::Folded) => {
                    let raw = last.comments().raw;
                    return raw.is_some_and(super::emit::block_header_keeps);
                }
                _ => return false,
            };
        }
    }

    /// The tag written on this node in the file that holds it, as spelled
    /// there. For a node a directive resolved to (`!include*`, `!secret`,
    /// `!env_var`) that is the directive's tag: the content's own tag is
    /// written in the file the directive reads.
    pub fn written_tag(&self) -> Option<&str> {
        match self.source() {
            Some(source) => Some(&source.tag),
            None => self.tag().map(NodeTag::written),
        }
    }

    /// The tag that produced this node, for provenance. A config-tag directive
    /// (`!secret`/`!env_var`/`!include*`, recorded by include resolution) takes
    /// priority; otherwise the node's own *custom* application tag (`!mytag`).
    /// Returns `None` for an untagged node and for core `!!type` tags, which are
    /// type coercion already reflected in the value rather than provenance.
    ///
    /// Either way it names the tag the node resolves by, the one a tag handler
    /// sees, so the `is_include`/`is_secret`/`is_env_var` predicates over it
    /// agree with what resolution did.
    pub fn source_tag(&self) -> Option<&str> {
        if let Some(source) = self.source() {
            return Some(source.tag.resolved());
        }
        self.resolved_tag()
            .filter(|tag| crate::decode::is_custom_tag(tag))
    }

    /// The argument of the config directive that produced this node: the secret
    /// name for `!secret NAME`, the path for `!include PATH`, or the variable
    /// spec for `!env_var NAME [default]`. `None` when there is no such directive
    /// (an inline scalar, or a custom tag, whose content is the value itself).
    /// Pairs with [`source_tag`](Self::source_tag) to reconstruct the directive.
    pub fn source_target(&self) -> Option<&str> {
        self.source().map(|source| &*source.target)
    }
}

/// Whether `tag` is one of the five built-in `!include` family directives, used
/// to derive the `is_include` provenance predicate.
pub fn is_include_tag(tag: Option<&str>) -> bool {
    matches!(
        tag,
        Some(
            "!include"
                | "!include_dir_list"
                | "!include_dir_named"
                | "!include_dir_merge_list"
                | "!include_dir_merge_named"
        )
    )
}

/// The empty documents (a `---` with no content, or with only comments) on
/// either side of a document root.
///
/// An empty document has no node of its own, so the round-trip tree would lose
/// it, and with it the stream's document count, the moment the stream is
/// rebuilt from the tree. The root that follows a run of empty documents
/// carries that run instead, and the last root also carries any that end the
/// stream. A stream that holds only empty documents has no root to carry them,
/// so the stream keeps them itself (see `ComposedStream`), and so does the
/// round-trip document composed from it.
#[derive(Debug, Clone, Default)]
pub struct EmptyDocuments {
    /// The empty documents directly before this root, in source order.
    pub before: Vec<EmptyDocument>,
    /// The empty documents after this root. Only the last root of a stream has
    /// any: an empty document between two roots belongs to the next one.
    pub after: Vec<EmptyDocument>,
}

/// The source text of a document root, split where the documents of its
/// stream meet.
///
/// When one document of a stream changes, the stream is written from the
/// tree, and the emitter rebuilds what the tree holds rather than every byte
/// the author typed (the line breaks inside a flow collection, for one). A
/// document that did not change is written as this text instead, so editing
/// or upgrading one document leaves the others as they were.
///
/// The text runs from where the document before it ends to where this one
/// ends, without the empty documents in between, which the root carries as
/// [`EmptyDocuments`]. The split follows the comments: every comment the
/// tree hands to this root is in this text, and no other, so a stream that
/// mixes written and rebuilt documents holds each comment once.
#[derive(Debug, Clone, Default)]
pub struct DocumentText {
    /// The lines between the document before this one and this one's empty
    /// documents, or its own start: comments and blank lines. Empty for the
    /// first document.
    pub lead: String,
    /// The document itself: its directives, its `---`, its content, and the
    /// rest of the line its content ends on. Closed by a `...`, it runs on
    /// through the line of that. The first document also owns the
    /// comments above it, and the last one everything after it up to the
    /// empty documents that follow it, or the end of the stream.
    pub own: String,
    /// Where [`own`](Self::own) ends in the stream it was read from. The
    /// upgrade can rewrite the directives at its start, never what follows
    /// them, so the content of the document is the same distance from here
    /// in both.
    pub own_end: usize,
    /// Whether [`own`](Self::own) holds the `...` that closes the document.
    pub own_ends_document: bool,
}

/// One empty document, kept as its verbatim source.
///
/// It holds nothing but directives, its `---`, comments, blank lines, and an
/// optional `...`, so replaying its text is exact and keeps its comments with
/// it rather than handing them to a neighbouring node.
#[derive(Debug, Clone)]
pub struct EmptyDocument {
    /// The source from the document's start (its first directive, or its `---`)
    /// up to where the next document starts. For the first document of a
    /// stream it starts at the beginning of the input, after any byte order
    /// mark, so comments above its `---` stay with it.
    pub text: String,
    /// Whether it opens with directives. A directive is only valid at the start
    /// of the stream or after a `...`, so a document emitted before this one has
    /// to be closed first.
    pub has_directives: bool,
    /// Whether it is closed by an explicit `...`. A document that follows a
    /// closed one needs no separator of its own.
    pub explicit_end: bool,
}

/// The content of a YAML node.
#[derive(Debug)]
pub enum YamlNodeKind {
    Scalar(String, ScalarStyle),
    Sequence(Vec<YamlNode>),
    Mapping(Vec<(YamlNode, YamlNode)>),
    Alias(String),
    Null,
}

/// Copying a node copies its whole subtree, one level of recursion per level of
/// nesting. An edit snapshots the document root that way, so the derived
/// `clone` could overflow a small thread stack on a deeply nested document.
/// Each collection level grows the stack on demand instead; a scalar is a leaf
/// and copies without the check. See [`crate::stack`].
impl Clone for YamlNodeKind {
    fn clone(&self) -> Self {
        match self {
            Self::Scalar(text, style) => Self::Scalar(text.clone(), *style),
            Self::Sequence(items) => crate::stack::guard(|| Self::Sequence(items.clone())),
            Self::Mapping(pairs) => crate::stack::guard(|| Self::Mapping(pairs.clone())),
            Self::Alias(name) => Self::Alias(name.clone()),
            Self::Null => Self::Null,
        }
    }
}

impl YamlNodeKind {
    /// Whether this is a sequence or a mapping, the kinds that hold nodes.
    fn is_collection(&self) -> bool {
        matches!(self, Self::Sequence(_) | Self::Mapping(_))
    }
}

/// Freeing a node frees its whole subtree, and the derived drop recurses once
/// per level of nesting. Tearing down a deeply nested document, a deep value an
/// edit replaced, or the snapshot taken to undo an edit could then overflow a
/// small thread stack. So each collection level frees its children on a stack
/// with headroom, growing it on demand like every other recursive walk. Only
/// the children's buffer moves, never the nodes themselves, so a shallow tree
/// frees about as fast as the derived drop. See [`crate::stack`].
impl Drop for YamlNodeKind {
    #[inline]
    fn drop(&mut self) {
        // Only the check is inlined into the drop of every node: the recursive
        // round-trip walks drop nodes too, and their frames stay small.
        if self.is_collection() {
            free_collection(self);
        }
    }
}

/// Free the children of the collection `kind` with stack headroom; see the
/// `Drop` impl of [`YamlNodeKind`].
#[inline(never)]
fn free_collection(kind: &mut YamlNodeKind) {
    match kind {
        YamlNodeKind::Sequence(items) => {
            let items = std::mem::take(items);
            crate::stack::guard(move || drop(items));
        }
        YamlNodeKind::Mapping(pairs) => {
            let pairs = std::mem::take(pairs);
            crate::stack::guard(move || drop(pairs));
        }
        _ => {}
    }
}

/// The comments and spacing of a node, as one owned value.
///
/// A node stores these split, its spacing inline and its comment lines among
/// its extras (see [`YamlNode::comments`]). This is the form kept by a record
/// that outlives the node's own: the comments an edit found a node loaded
/// with, or a directive's (see [`IncludeSource::comments`]).
#[derive(Debug, Clone, Default)]
pub struct Comments {
    /// Number of blank source lines immediately before this node's leading block
    /// (its head comments, or the node itself when it has none). Preserved so a
    /// re-emitted document keeps the author's section spacing. Computed from the
    /// original spans at compose time, so it survives the stale spans a modified
    /// document carries; a synthetic (edited-in) node defaults to `0`.
    pub blank_before: u32,
    /// Comments on their own line(s) before this node.
    pub head: Vec<HeadComment>,
    /// Comment on the same line after this node's value.
    pub inline: Option<String>,
    /// Number of spaces between the value and the `#` of [`inline`](Self::inline),
    /// preserving alignment padding (`x: 1      # note`) across a re-emit. `0`
    /// means "not captured" (a synthetic comment), which emits as a single space.
    pub inline_spaces: u32,
    /// Whether [`inline`](Self::inline) stands right behind its `#` (`#note`),
    /// without the usual space.
    pub inline_unspaced: bool,
    /// Whether [`inline`](Self::inline) was written on the line that *introduces*
    /// this value (after a mapping key's `:` or a sequence `-`) while the value
    /// itself begins on a later line, as in `key: # note`. The emitter keeps such
    /// a comment on the introducer line instead of moving it past the value.
    /// `false` for the usual trailing comment (`key: value # note`), which the
    /// emitter writes after the value.
    pub inline_before_value: bool,
    /// Number of spaces between this node's introducer (a mapping key's `:` or a
    /// sequence `-`) and an inline value sharing its line, preserving alignment
    /// like `example:      true` or `-    item`. `0` means "not captured" (a
    /// synthetic or block-positioned value), which emits as a single space.
    pub value_pad: u16,
    /// For a block collection that is a sequence item: whether it was written
    /// compactly on its parent's dash line (`- - 1`, `- a: 1`) rather than broken
    /// to the next line. Preserved so the compact layout survives a re-emit. A
    /// mapping an edit added is compact without this.
    ///
    /// For a flow mapping that is a flow sequence item: whether it was written
    /// as a pair without braces (`[a: 1]`).
    pub compact: bool,
    /// The verbatim source of a scalar whose layout its value cannot rebuild: a
    /// block scalar (`|`/`>`), from the indicator through its last content line,
    /// or a plain or quoted scalar that spans several lines, from its first
    /// character through its last (closing quote included). Folding loses the
    /// author's line breaks, so the emitter replays this slice instead while the
    /// node is unmodified. `None` for every other node and for an edited
    /// (synthetic) scalar.
    pub raw: Option<String>,
    /// Comments on their own line(s) that end this node: below the last entry
    /// of a collection, or after the content of a document root.
    pub foot: Vec<FootComment>,
    /// Whether this node was modified since loading (for diff-based emission).
    pub modified: bool,
    /// The spaces and tabs behind the value at the end of its line, as written.
    /// Empty where a comment follows them, for a block collection, and for a
    /// block scalar, whose [`raw`](Self::raw) holds its own.
    pub blanks_behind_value: Box<str>,
    /// The spaces and tabs [`inline`](Self::inline) ends in, which are no part
    /// of its text.
    pub blanks_behind_inline: Box<str>,
    /// The blanks counted in [`inline_spaces`](Self::inline_spaces) as written,
    /// where one of them is a tab (`x: 1\t# note`). Empty for spaces only. They
    /// are only written while they are as many as that says.
    pub blanks_before_inline: Box<str>,
    /// The spaces and tabs on the blank lines counted in
    /// [`blank_before`](Self::blank_before), as [`BlankRun::whitespace`] holds
    /// them.
    pub whitespace_before: Box<str>,
}

/// A standalone comment line above a node, and which side of the node's
/// introducer it was written on.
///
/// A section comment can sit above a `-` while the dash carries its own comment
/// (`- # note`) and further comments follow underneath. They reach the node as
/// one run, so each has to remember its own side to be re-emitted there.
#[derive(Debug, Clone)]
pub struct HeadComment {
    /// The comment text, without the leading `#`. A `Box<str>` rather than a
    /// `String`: the text never grows after attachment, so there is no spare
    /// capacity to record.
    pub text: Box<str>,
    /// Whether the text stands right behind the `#` (`#note`), without the
    /// usual space.
    pub unspaced: bool,
    /// Whether it was written *below* the comment on the node's introducer,
    /// rather than above the introducer itself. Always `false` for a node whose
    /// introducer carries no comment, where there is no dividing line.
    pub below_introducer: bool,
    /// Whether it was written behind the header of a block scalar (`| # note`)
    /// whose introducer carries a comment too, so the node's one inline
    /// comment is taken. It is written back there, not on a line of its own.
    pub behind_header: bool,
    /// For a comment behind a header, the number of blanks in front of its `#`.
    pub header_spaces: u32,
    /// Number of blank source lines right below this line, above whatever the
    /// node has next: another comment line, its introducer, its anchor and
    /// tag, or the node itself. Kept per line, so the counts on both sides of a
    /// dash stay apart, and one goes when its line does.
    ///
    /// The blank lines above the first line are counted elsewhere: in
    /// [`Comments::blank_before`], or below an introducer in
    /// [`YamlNode::blank_below_introducer`]. Below an introducer, the ones
    /// right above the first entry of a block collection are that entry's
    /// `blank_before`, so this is `0` there.
    ///
    /// Not written inside a flow collection, whose blank lines are not kept.
    pub blank_after: u32,
    /// The spaces and tabs on those blank lines, as [`BlankRun::whitespace`]
    /// holds them.
    pub whitespace_after: Box<str>,
    /// The spaces and tabs the line ends in, which are no part of its text.
    pub line_end_blanks: Box<str>,
    /// How many columns right of the node it belongs to the `#` stands, or
    /// left of it when negative: of the node's dash for a line above that, and
    /// else of the line the node starts on. The emitter writes the line that
    /// far from the column it has for it, so the comment keeps its distance
    /// when the node is written in another column.
    ///
    /// Zero for a comment an edit set, for one with a tab in front of it, and
    /// for one written behind something else on its line. Not used inside a
    /// flow collection, whose lines are not kept. Counted from column 0 for a
    /// line [above the marker](Self::above_marker) of its document.
    pub column_offset: i16,
    /// Whether it stood above the `---` of the document whose root it belongs
    /// to, where it is written back when that `---` is. Always `false` for a
    /// comment an edit set, which goes below the `---`.
    pub above_marker: bool,
    /// Whether it stood on the line of the `---` of that document, behind it or
    /// behind the anchor and tag there, with the content below. Always `false`
    /// for a comment an edit set.
    pub behind_marker: bool,
    /// Whether an edit set it on its node, through `comment_before`. Such a
    /// comment is the node's own. One the node was loaded with can open the
    /// collection the node is first in, and stays with that collection (see
    /// [`YamlNode::take_over_opening_comments`]).
    pub set_by_edit: bool,
}

impl HeadComment {
    /// A comment above the node's introducer, the position every comment takes
    /// when nothing divides the block.
    pub fn above(text: impl Into<Box<str>>) -> Self {
        Self {
            text: text.into(),
            unspaced: false,
            below_introducer: false,
            behind_header: false,
            header_spaces: 0,
            blank_after: 0,
            whitespace_after: Box::default(),
            line_end_blanks: Box::default(),
            column_offset: 0,
            above_marker: false,
            behind_marker: false,
            set_by_edit: false,
        }
    }

    /// A comment on a line of its own below the comment on the node's
    /// introducer.
    pub fn below(text: impl Into<Box<str>>) -> Self {
        Self {
            text: text.into(),
            unspaced: false,
            below_introducer: true,
            behind_header: false,
            header_spaces: 0,
            blank_after: 0,
            whitespace_after: Box::default(),
            line_end_blanks: Box::default(),
            column_offset: 0,
            above_marker: false,
            behind_marker: false,
            set_by_edit: false,
        }
    }

    /// Record the blank lines right below this line. See
    /// [`blank_after`](Self::blank_after).
    pub fn set_blank_after(&mut self, blank_lines: BlankRun) {
        self.blank_after = blank_lines.count;
        self.whitespace_after = blank_lines.whitespace;
    }

    /// A copy of the blank lines right below this line, for another comment to
    /// take.
    pub fn blank_run_after(&self) -> BlankRun {
        BlankRun {
            count: self.blank_after,
            whitespace: self.whitespace_after.clone(),
        }
    }

    /// This line as it is written, from its `#` on.
    pub fn written(&self) -> CommentText<'_> {
        CommentText {
            text: &self.text,
            unspaced: self.unspaced,
            line_end_blanks: &self.line_end_blanks,
        }
    }
}

/// A standalone comment line that ends a node, and for a flow collection which
/// side of its closing bracket it was written on.
///
/// Only a document root can have both: `[1` / `# in` / `]` / `# after`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FootComment {
    /// The comment text, without the leading `#`.
    pub text: Box<str>,
    /// Whether the text stands right behind the `#` (`#note`), without the
    /// usual space.
    pub unspaced: bool,
    /// Where it stands from what the node ends with.
    pub place: FootPlace,
    /// Number of blank source lines right above this line, below the last
    /// entry or the comment line before it. Kept per line, so a count goes
    /// when its line does. The blank lines below the last line belong to what
    /// follows it: they are the next entry's [`Comments::blank_before`].
    ///
    /// Always `0` inside a flow collection, whose blank lines are not kept.
    pub blank_before: u32,
    /// The spaces and tabs on those blank lines, as [`BlankRun::whitespace`]
    /// holds them.
    pub whitespace_before: Box<str>,
    /// The spaces and tabs the line ends in, which are no part of its text.
    pub line_end_blanks: Box<str>,
    /// How many columns right of the entries of the node the `#` stands, as
    /// [`HeadComment::column_offset`] is for a line above one. Below a document
    /// that is no block collection it is counted from column 0.
    pub column_offset: i16,
}

/// Where a [`FootComment`] stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FootPlace {
    /// Above the closing bracket of a flow collection, so that it is part of
    /// that collection's text.
    InBrackets,
    /// Below the node.
    Below,
    /// Below the `...` that closes the last document of a stream (see
    /// [`DocumentEnd`]). Only on a document root: anywhere else it says no
    /// more than [`FootPlace::Below`].
    BelowEnd,
}

impl FootComment {
    /// A comment below the node, the only place a node without brackets has.
    pub fn below(text: impl Into<Box<str>>) -> Self {
        Self {
            text: text.into(),
            unspaced: false,
            place: FootPlace::Below,
            blank_before: 0,
            whitespace_before: Box::default(),
            line_end_blanks: Box::default(),
            column_offset: 0,
        }
    }

    /// A comment between a flow collection's last entry and its closing
    /// bracket.
    pub fn in_brackets(text: impl Into<Box<str>>) -> Self {
        Self {
            text: text.into(),
            unspaced: false,
            place: FootPlace::InBrackets,
            blank_before: 0,
            whitespace_before: Box::default(),
            line_end_blanks: Box::default(),
            column_offset: 0,
        }
    }

    /// Whether it stands above the closing bracket of a flow collection.
    pub fn is_in_brackets(&self) -> bool {
        self.place == FootPlace::InBrackets
    }

    /// Whether it stands below the `...` that closes its document.
    pub fn is_below_end(&self) -> bool {
        self.place == FootPlace::BelowEnd
    }

    /// Record the blank lines right above this line. See
    /// [`blank_before`](Self::blank_before).
    pub fn set_blank_before(&mut self, blank_lines: BlankRun) {
        self.blank_before = blank_lines.count;
        self.whitespace_before = blank_lines.whitespace;
    }

    /// A copy of the blank lines right above this line, for another comment to
    /// take.
    pub fn blank_run_before(&self) -> BlankRun {
        BlankRun {
            count: self.blank_before,
            whitespace: self.whitespace_before.clone(),
        }
    }

    /// This line as it is written, from its `#` on.
    pub fn written(&self) -> CommentText<'_> {
        CommentText {
            text: &self.text,
            unspaced: self.unspaced,
            line_end_blanks: &self.line_end_blanks,
        }
    }
}

/// The node the text of the pair `(key, value)` ends in: its value, or its
/// key where the value is left empty. An explicit key can go without its `:`
/// (`? |` and its text), and then nothing stands below the key.
pub(super) fn pair_end((key, value): &(YamlNode, YamlNode)) -> &YamlNode {
    if key.explicit_key && super::emit::is_loaded_empty(value) {
        key
    } else {
        value
    }
}

/// Whether `a` and `b` hold the same comment lines, on the same side of an
/// introducer. The blank lines around them do not count.
pub(super) fn same_head_lines(a: &[HeadComment], b: &[HeadComment]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| a.text == b.text && a.below_introducer == b.below_introducer)
}

/// Whether `a` and `b` hold the same comment lines, on the same side of a
/// closing bracket. The blank lines above them do not count.
pub(super) fn same_foot_lines(a: &[FootComment], b: &[FootComment]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| a.text == b.text && a.is_in_brackets() == b.is_in_brackets())
}

/// The blank lines above the first of `comments` that stands below the node,
/// not inside its brackets. Lines that take the place of these go below them.
pub(super) fn blank_above_foot(comments: &[FootComment]) -> BlankRun {
    comments
        .iter()
        .find(|comment| !comment.is_in_brackets())
        .map(FootComment::blank_run_before)
        .unwrap_or_default()
}

impl Comments {
    /// Take over the trivia of `replaced`, the node this one replaces in its
    /// mapping or sequence slot, so the edit changes the value's text and
    /// nothing around it.
    ///
    /// Each field is decided on purpose, and the destructuring below lists them
    /// all, so a new field fails to compile here until someone decides for it:
    ///
    /// - The surroundings of the slot are inherited: the blank lines above it
    ///   with the white space on them, its comments before, inline and after,
    ///   the run of blanks before that inline comment (so its column stays put),
    ///   whether it has a space behind its `#`, the blanks behind it, whether
    ///   that comment sits on the introducer line (`key: # note`), the gap
    ///   between the `:` or `-` and the value, and the blanks that end the
    ///   value's line. None of these is part of the value's own text.
    /// - What describes the old value's own text is not: its verbatim source
    ///   (`raw`), which would replay the old value, the compact `- - 1`
    ///   layout of an old nested sequence, and the comments inside the brackets
    ///   of an old flow collection. The new value is laid out as any value added
    ///   by an edit is.
    /// - The modified flag is the caller's to set.
    pub fn adopt_position_from(&mut self, replaced: Comments) {
        let Comments {
            blank_before,
            head,
            inline,
            inline_spaces,
            inline_unspaced,
            inline_before_value,
            value_pad,
            compact: _,
            raw: _,
            foot,
            modified: _,
            blanks_behind_value,
            blanks_behind_inline,
            blanks_before_inline,
            whitespace_before,
        } = replaced;

        self.blank_before = blank_before;
        self.whitespace_before = whitespace_before;
        self.head = head;
        self.inline = inline;
        self.inline_spaces = inline_spaces;
        self.inline_unspaced = inline_unspaced;
        self.inline_before_value = inline_before_value;
        self.value_pad = value_pad;
        self.foot = foot;
        self.foot.retain(|comment| !comment.is_in_brackets());
        self.blanks_behind_value = blanks_behind_value;
        self.blanks_behind_inline = blanks_behind_inline;
        self.blanks_before_inline = blanks_before_inline;
    }

    /// Record the blank lines above the node. See
    /// [`blank_before`](Self::blank_before).
    pub fn set_blank_before(&mut self, blank_lines: BlankRun) {
        self.blank_before = blank_lines.count;
        self.whitespace_before = blank_lines.whitespace;
    }

    /// Take the blank lines above the node, leaving none.
    pub fn take_blank_before(&mut self) -> BlankRun {
        BlankRun {
            count: std::mem::take(&mut self.blank_before),
            whitespace: std::mem::take(&mut self.whitespace_before),
        }
    }

    /// A read view of these comments, the shape a node's own read as (see
    /// [`YamlNode::comments`]).
    pub fn view(&self) -> CommentsView<'_> {
        CommentsView {
            blank_before: self.blank_before,
            head: &self.head,
            inline: self.inline.as_deref(),
            inline_spaces: self.inline_spaces,
            inline_unspaced: self.inline_unspaced,
            inline_before_value: self.inline_before_value,
            value_pad: self.value_pad,
            compact: self.compact,
            raw: self.raw.as_deref(),
            foot: &self.foot,
            modified: self.modified,
            blanks_behind_value: &self.blanks_behind_value,
            blanks_behind_inline: &self.blanks_behind_inline,
            blanks_before_inline: &self.blanks_before_inline,
            whitespace_before: &self.whitespace_before,
            storage: std::ptr::from_ref(self).cast(),
        }
    }
}

/// The comments and spacing of a node, borrowed for reading: each field means
/// what the [`Comments`] field of its name does.
///
/// A node keeps its spacing inline and its comment lines among its extras, so
/// it has no [`Comments`] value to lend out; this gathers both. A directive's
/// comments (see [`IncludeSource::comments`]) read through the same view, so
/// the emitter writes either the same way.
#[derive(Debug, Clone, Copy)]
pub struct CommentsView<'a> {
    /// Blank source lines before the node's leading block. See
    /// [`Comments::blank_before`].
    pub blank_before: u32,
    /// Comments on their own line(s) before the node.
    pub head: &'a [HeadComment],
    /// Comment on the same line after the node's value.
    pub inline: Option<&'a str>,
    /// Spaces between the value and the `#` of [`inline`](Self::inline). See
    /// [`Comments::inline_spaces`].
    pub inline_spaces: u32,
    /// Whether [`inline`](Self::inline) stands right behind its `#`. See
    /// [`Comments::inline_unspaced`].
    pub inline_unspaced: bool,
    /// Whether [`inline`](Self::inline) sits on the line that introduces the
    /// value (`key: # note`). See [`Comments::inline_before_value`].
    pub inline_before_value: bool,
    /// Spaces between the node's introducer and a value on its line. See
    /// [`Comments::value_pad`].
    pub value_pad: u16,
    /// Whether a nested block collection was written on its parent's dash line
    /// (`- - 1`). See [`Comments::compact`].
    pub compact: bool,
    /// The verbatim source of a scalar whose layout its value cannot rebuild.
    /// See [`Comments::raw`].
    pub raw: Option<&'a str>,
    /// Comments on their own line(s) that end the node. See
    /// [`Comments::foot`].
    pub foot: &'a [FootComment],
    /// Whether the node was modified since loading.
    pub modified: bool,
    /// The blanks behind the value at the end of its line. See
    /// [`Comments::blanks_behind_value`].
    pub blanks_behind_value: &'a str,
    /// The blanks [`inline`](Self::inline) ends in. See
    /// [`Comments::blanks_behind_inline`].
    pub blanks_behind_inline: &'a str,
    /// The blanks in front of [`inline`](Self::inline), where one of them is a
    /// tab. See [`Comments::blanks_before_inline`].
    pub blanks_before_inline: &'a str,
    /// The spaces and tabs on the blank lines before the node. See
    /// [`Comments::whitespace_before`].
    pub whitespace_before: &'a str,
    /// Where the comment lines are stored: a node's extras, or a directive's
    /// [`Comments`]. Tells the comments of two nodes apart by address, as
    /// long as nothing moves (see [`identity`](Self::identity)).
    storage: *const (),
}

impl<'a> CommentsView<'a> {
    /// No comments and no spacing, as a fresh node has.
    pub const EMPTY: CommentsView<'static> = CommentsView {
        blank_before: 0,
        head: &[],
        inline: None,
        inline_spaces: 0,
        inline_unspaced: false,
        inline_before_value: false,
        value_pad: 0,
        compact: false,
        raw: None,
        foot: &[],
        modified: false,
        blanks_behind_value: "",
        blanks_behind_inline: "",
        blanks_before_inline: "",
        whitespace_before: "",
        storage: std::ptr::null(),
    };

    /// A copy of the blank lines before the node's leading block, for another
    /// node to take.
    pub fn blank_run_before(self) -> BlankRun {
        BlankRun {
            count: self.blank_before,
            whitespace: self.whitespace_before.into(),
        }
    }

    /// The comment behind the value as it is written, from its `#` on.
    pub fn inline_written(self) -> Option<CommentText<'a>> {
        self.inline.map(|text| CommentText {
            text,
            unspaced: self.inline_unspaced,
            line_end_blanks: self.blanks_behind_inline,
        })
    }

    /// Whether these comments are written as `other` are: the same lines
    /// above the node, the same comment behind it, and the same below it.
    pub fn written_alike(self, other: CommentsView<'_>) -> bool {
        same_head_lines(self.head, other.head)
            && self.inline == other.inline
            && same_foot_lines(self.foot, other.foot)
    }

    /// The head comments written above this node's introducer (a sequence `-`).
    /// Everything, for a node whose introducer carries no comment of its own.
    pub fn head_above_introducer(self) -> impl Iterator<Item = &'a HeadComment> {
        self.head.iter().filter(|comment| !comment.below_introducer)
    }

    /// The head comments written below that introducer, between its own comment
    /// and the node's first line.
    pub fn head_below_introducer(self) -> impl Iterator<Item = &'a HeadComment> {
        self.head
            .iter()
            .filter(|comment| comment.below_introducer && !comment.behind_header)
    }

    /// The comment lines between a key and a value written below it (`key:`,
    /// `# note`, `value`). A key has no line above it for a value's comment,
    /// so every line counts, also one a copied sequence item had below its dash.
    pub fn head_below_key(self) -> impl Iterator<Item = &'a HeadComment> {
        self.head.iter().filter(|comment| !comment.behind_header)
    }

    /// Whether this node starts on the lines below its introducer: one with a
    /// comment of its own (`- # note`), or a bare dash with comment lines
    /// between it and the node.
    pub fn opens_below_introducer(self) -> bool {
        self.inline_before_value || self.head_below_introducer().next().is_some()
    }

    /// The comments written behind the header of this block scalar, where its
    /// introducer has the inline comment (see [`HeadComment::behind_header`]).
    pub fn head_behind_header(self) -> impl Iterator<Item = &'a HeadComment> {
        self.head.iter().filter(|comment| comment.behind_header)
    }

    /// Which comments these are, by where they are stored: the same for two
    /// views of one node's (or one directive's) comments, while the tree does
    /// not move. Null for comments that hold no lines at all.
    pub fn identity(self) -> *const () {
        self.storage
    }

    /// These comments as an owned [`Comments`] value.
    pub fn to_comments(self) -> Comments {
        Comments {
            blank_before: self.blank_before,
            head: self.head.to_vec(),
            inline: self.inline.map(str::to_owned),
            inline_spaces: self.inline_spaces,
            inline_unspaced: self.inline_unspaced,
            inline_before_value: self.inline_before_value,
            value_pad: self.value_pad,
            compact: self.compact,
            raw: self.raw.map(str::to_owned),
            foot: self.foot.to_vec(),
            modified: self.modified,
            blanks_behind_value: self.blanks_behind_value.into(),
            blanks_behind_inline: self.blanks_behind_inline.into(),
            blanks_before_inline: self.blanks_before_inline.into(),
            whitespace_before: self.whitespace_before.into(),
        }
    }
}

/// The presentation style of a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeStyle {
    Block,
    Flow,
}

/// A node's tag, both as written and as it resolves.
///
/// A `%TAG` directive can redefine what a handle expands to, so one spelling
/// can name different tags in different documents: `!!int` is the core int
/// tag, unless the document says `%TAG !! tag:example.com,2000:`. Emission
/// and `node.tag` go by the [`written`](Self::written) form, so a round trip
/// keeps the author's spelling. Data decisions go by the
/// [`resolved`](Self::resolved) one, as the fast decoder does.
///
/// The composer expands a tag only in a document that has `%TAG` directives,
/// or when the tag is verbatim (a core `!<tag:yaml.org,2002:int>` resolves to
/// its URI), and keeps the expansion only when it differs from the spelling.
/// Every other tag resolves as written, which every consumer already reads
/// right: without a directive, `!!int` and `tag:yaml.org,2002:int` are the
/// same tag.
///
/// Both forms share one allocation (the written tag, then the expansion when
/// there is one), so an `Option<NodeTag>` is as small as the `Option<String>`
/// it replaces on a node type built for every value in a document.
#[derive(Clone, PartialEq, Eq)]
pub struct NodeTag {
    text: Box<str>,
    written_len: usize,
}

impl NodeTag {
    /// The tag as written, resolved against `handles`, the `%TAG` handles of
    /// the document it sits in.
    pub fn resolving(written: String, handles: &crate::parser::TagHandles) -> Self {
        // A core verbatim tag (`!<tag:yaml.org,2002:int>`) resolves to its
        // URI even without a directive, so it still needs the expansion.
        let verbatim = written.starts_with("!<");
        if handles.is_empty() && !verbatim {
            return Self::from(written);
        }

        let expanded = crate::parser::expand_tag(&written, handles);
        if expanded == written {
            return Self::from(written);
        }
        Self {
            written_len: written.len(),
            text: (written + &expanded).into_boxed_str(),
        }
    }

    /// The tag as the source spells it (`!!int`, `!e!foo`, `!<tag:x>`).
    pub fn written(&self) -> &str {
        &self.text[..self.written_len]
    }

    /// The tag this one names once its document's `%TAG` directives apply.
    /// The written form when no directive changes it.
    pub fn resolved(&self) -> &str {
        // Without an expansion the whole text is the written tag. Checked
        // first, since that is nearly every tag.
        if self.written_len == self.text.len() {
            return &self.text;
        }
        &self.text[self.written_len..]
    }
}

/// A tag that no directive expands: it resolves as written.
impl From<String> for NodeTag {
    fn from(written: String) -> Self {
        Self {
            written_len: written.len(),
            text: written.into_boxed_str(),
        }
    }
}

impl From<&str> for NodeTag {
    fn from(written: &str) -> Self {
        Self::from(written.to_owned())
    }
}

/// Reading a tag as a `str` reads it as written, the form every place that
/// shows or emits a tag wants.
impl std::ops::Deref for NodeTag {
    type Target = str;

    fn deref(&self) -> &str {
        self.written()
    }
}

impl std::fmt::Debug for NodeTag {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.resolved() == self.written() {
            return self.written().fmt(formatter);
        }
        write!(formatter, "{:?} ({:?})", self.written(), self.resolved())
    }
}

/// Records the `!include`-style directive that produced a resolved node, so the
/// directive can be re-emitted into its original file during write-back.
#[derive(Debug, Clone)]
pub struct IncludeSource {
    /// The include tag, such as `!include` or `!include_dir_list`. It resolves to
    /// the directive's name; written, it keeps the source's spelling for
    /// write-back.
    pub tag: NodeTag,
    /// The argument of the directive, such as `automations.yaml`. A boxed
    /// `str` rather than a `String`: it never grows, and the word it saves
    /// pays for [`comments`](Self::comments) without growing the node.
    pub target: Box<str>,
    /// How the argument was written: plain, or in quotes. A directive written
    /// back keeps it, so it reads as the same target: `!include "x #1.yaml"`
    /// without its quotes would end at the `#`.
    pub target_style: ScalarStyle,
    /// The `file_id` of the file the resolved content was loaded from. For
    /// directory includes (which span multiple files) this is `None`. See
    /// [`target_file`](Self::target_file).
    ///
    /// An include never targets the root file, which is `file_id` 0, so the
    /// id is nonzero. That niche keeps the source the size it was with
    /// [`target_style`](Self::target_style) next to it.
    pub target_file_id: Option<NonZeroU32>,
    /// What the directive read besides the node's content, when there is any
    /// of it: an included file's own stream parts, or the files a directory
    /// include read. See [`Included`].
    pub included: Option<Box<Included>>,
    /// The comments around the directive in the file that holds it, such as
    /// `# note` in `a: !include x.yaml  # note`. The node's own
    /// [`comments`](YamlNode::comments) are those of its content, which the
    /// included file holds, so the directive's are kept here, apart. `None`
    /// for the usual directive, which has none, so it allocates nothing.
    pub comments: Option<Box<Comments>>,
    /// Which copy of the directive this is: zero as a file holds it, and a
    /// number of its own for each copy `detach()` made of it. The position
    /// of a copy is the one it was copied from, and its node's serial becomes
    /// that of a sequence item it replaces, so neither tells two copies apart.
    pub copy_id: u64,
}

impl IncludeSource {
    /// The `file_id` of the file the resolved content was loaded from, when
    /// the directive includes a single file.
    pub fn target_file(&self) -> Option<u32> {
        self.target_file_id.map(NonZeroU32::get)
    }

    /// The parts of the included file's stream around its root, when this
    /// source includes a single file that has any. See [`IncludedStream`].
    pub fn file_stream(&self) -> Option<&IncludedStream> {
        match self.included.as_deref()? {
            Included::File(stream) => Some(stream),
            Included::Directory(_) | Included::Secret(_) => None,
        }
    }

    /// The files this source read, when it is a directory include.
    pub fn directory(&self) -> Option<&IncludedDirectory> {
        match self.included.as_deref()? {
            Included::Directory(directory) => Some(directory),
            Included::File(_) | Included::Secret(_) => None,
        }
    }

    /// Where in its `secrets.yaml` the node's content is, when this source is
    /// a `!secret`.
    pub fn secret(&self) -> Option<&SecretOrigin> {
        match self.included.as_deref()? {
            Included::Secret(origin) => Some(origin),
            Included::File(_) | Included::Directory(_) => None,
        }
    }

    /// The `%YAML` and `%TAG` directives of the one file this source read, or
    /// none for a directory, whose files each have their own.
    pub fn file_directives(&self) -> &[String] {
        match self.included.as_deref() {
            Some(Included::File(stream)) => &stream.directives,
            Some(Included::Secret(origin)) => &origin.file.directives,
            Some(Included::Directory(_)) | None => &[],
        }
    }

    /// The directory include that read the node's content: this source
    /// itself, or the one at the end of its chain (`!include mid.yaml`, where
    /// `mid.yaml` is `!include_dir_named d`). See
    /// [`content_source`](Self::content_source).
    pub fn content_directory_mut(&mut self) -> Option<&mut IncludedDirectory> {
        match self.included.as_deref_mut()? {
            Included::Directory(directory) => Some(directory),
            Included::File(stream) => stream.root_directive.as_mut()?.content_directory_mut(),
            Included::Secret(_) => None,
        }
    }

    /// The directive the target file holds as its root, when that root is a
    /// directive itself: `!include leaf.yaml` as the whole of the file this
    /// source includes. The node's content then belongs to a file further
    /// down the chain.
    pub fn root_directive(&self) -> Option<&IncludeSource> {
        self.file_stream()?.root_directive.as_ref()
    }

    /// The last directive along the chain that starts here: the one whose
    /// target holds the node's content. For a plain include, that is `self`.
    pub fn content_source(&self) -> &IncludeSource {
        let mut source = self;
        while let Some(inner) = source.root_directive() {
            source = inner;
        }
        source
    }

    /// Whether the content is the value of a `!secret` or an `!env_var`. An
    /// include of a file that is only such a directive ends in one as well.
    pub fn is_secret_or_env_var(&self) -> bool {
        matches!(self.content_source().tag.resolved(), "!secret" | "!env_var")
    }
}

/// The parts of an included file's stream that sit around its root: the empty
/// documents, the `%YAML` and `%TAG` directives, the `---` that opens it, and
/// the blank lines at its edges.
/// When the file's root is itself a directive, that directive is kept here too,
/// and so is the anchor on the root.
///
/// A root node carries these for the stream it sits in. An included root sits
/// in the including stream, so its own file's parts are kept here, on its
/// include source, and are put back only when that file is written back. At
/// the root of the including file the two would otherwise fight over the same
/// fields: `--- !include other.yaml` has a `---` of its own, and so may
/// `other.yaml`.
///
/// A file whose root is a directive (`!include leaf.yaml`) resolves to the
/// content of another file, and a node has room for one include source. The
/// outer one stays on the node, so the including file keeps its directive;
/// the inner one is kept here, so this file is written back as the directive
/// it is and the content lands in the file that holds it.
///
/// Kept on the source behind one box, so a node pays one pointer for it, and
/// only an include whose file has any of these allocates.
///
/// A file a directory include read keeps the same parts for each of its
/// documents, on its [`MemberDocument`]s.
#[derive(Debug, Clone, Default)]
pub struct IncludedStream {
    /// The empty documents around the file's root.
    pub empty_documents: Option<Box<EmptyDocuments>>,
    /// The file's directives, as [`YamlNode::directives`] holds them.
    pub directives: Box<[String]>,
    /// The source text of the file's first document, as
    /// [`YamlNode::document_text`] holds it. Its root is the included node,
    /// which can land anywhere in the including stream, so the text that
    /// belongs to the file stays here.
    pub document_text: Option<Box<DocumentText>>,
    /// Whether the file opens its root with a `---`.
    pub explicit_start: bool,
    /// The blank lines at the edges of the file's first document, as
    /// [`YamlNode::document_spacing`] holds them.
    pub document_spacing: Option<Box<DocumentSpacing>>,
    /// The directive that is the file's root, when its root is one.
    pub root_directive: Option<IncludeSource>,
    /// The anchor on the file's root, such as `&base` in a file that opens
    /// with `&base`. The included node carries the anchor written on the
    /// directive that includes it (`a: &a !include x.yaml`), as that is the
    /// one an alias in the including file names. The root's own anchor is
    /// this file's, so it is kept here and written back with the file.
    pub root_anchor: Option<String>,
    /// The file's documents after the one that was read, as composed. An
    /// `!include` reads only the first document, but writing the file back
    /// from the tree must not lose the rest. They are never resolved: a
    /// directive in them is kept as written, and one that would not resolve
    /// cannot fail the load. Each keeps its own directives, `---` and empty
    /// documents, so the stream writer puts them back as they were.
    pub later_documents: Vec<YamlNode>,
    /// The whole text of a file that holds no document root: only comments,
    /// directives or empty documents, none of which has a node to keep it.
    /// Content written into the file goes after it, so the file keeps every
    /// byte it had. `None` for a file with a root, and `Some` even for an
    /// empty file, which has no text but no root either.
    pub rootless_text: Option<String>,
    /// Whether the file is written back although no edit reached its content,
    /// like when the YAML 1.1 upgrade rewrote one of its later documents, or
    /// its layout only the lenient reader accepts.
    pub rewrite: bool,
}

impl IncludedStream {
    /// Move the stream parts off `root`, a document root of an included file.
    /// They belong to that file, not to the stream the root is included into.
    pub fn take_from(root: &mut YamlNode) -> Self {
        Self {
            empty_documents: root.take_empty_documents(),
            directives: root.take_directives(),
            explicit_start: std::mem::take(&mut root.explicit_start),
            document_text: root.take_document_text(),
            document_spacing: root.take_document_spacing(),
            ..Self::default()
        }
    }

    /// Whether there is nothing to keep: the usual file, which is just its
    /// root. Its text alone is no reason to keep a record: a file with
    /// nothing else is written back only when its one document changed,
    /// and then from the tree.
    pub fn is_empty(&self) -> bool {
        self.empty_documents.is_none()
            && self.directives.is_empty()
            && !self.explicit_start
            && self.document_spacing.is_none()
            && self.root_directive.is_none()
            && self.root_anchor.is_none()
            && self.later_documents.is_empty()
            && self.rootless_text.is_none()
    }
}

/// What an include directive read besides the node's content. See
/// [`IncludeSource::included`].
#[derive(Debug, Clone)]
pub enum Included {
    /// The stream parts of the one file an `!include` read.
    File(IncludedStream),
    /// The files an `!include_dir_*` directive read.
    Directory(IncludedDirectory),
    /// The place in a `secrets.yaml` a `!secret` read.
    Secret(SecretOrigin),
}

impl Included {
    /// The record for an included file with these stream parts, or `None`
    /// when it has none to keep.
    pub fn file(stream: IncludedStream) -> Option<Box<Self>> {
        if stream.is_empty() {
            return None;
        }
        Some(Box::new(Self::File(stream)))
    }
}

/// Where a `!secret` read the node's content, so an edit inside it can be
/// written back there.
#[derive(Debug, Clone)]
pub struct SecretOrigin {
    /// The file, shared by every secret read from it.
    pub file: std::sync::Arc<SecretsText>,
    /// The position of the secret among the entries of the file's root.
    pub entry: usize,
    /// Whether the file writes the value with an alias in it, a merge key's
    /// (`<<: *base`) included. The content then holds copies of what other
    /// parts of the file define, so an edit has no one place to go.
    pub has_alias: bool,
}

/// A `secrets.yaml` as it was read, which write-back composes again to put
/// edited secrets in.
#[derive(Debug)]
pub struct SecretsText {
    /// The `file_id` the file is registered under.
    pub file_id: u32,
    pub text: String,
    /// How the load read the file.
    pub options: crate::parser::ParseOptions,
    /// The directives of its first document, the one secrets are read from.
    pub directives: Box<[String]>,
}

/// The four `!include_dir_*` directives, which differ in how the documents of
/// their files become the directory's content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryForm {
    /// `!include_dir_named`: a mapping from each file's stem to its root.
    Named,
    /// `!include_dir_list`: a sequence of every document of every file.
    List,
    /// `!include_dir_merge_named`: the pairs of every file's root mapping.
    MergeNamed,
    /// `!include_dir_merge_list`: the items of every document's sequence, or
    /// the document itself when it is not a sequence.
    MergeList,
}

impl DirectoryForm {
    /// The directive's name, as error messages show it.
    pub fn directive(self) -> &'static str {
        match self {
            Self::Named => "!include_dir_named",
            Self::List => "!include_dir_list",
            Self::MergeNamed => "!include_dir_merge_named",
            Self::MergeList => "!include_dir_merge_list",
        }
    }
}

/// The files a directory include read, and which entries of the directory's
/// content came from each.
///
/// The content is one mapping or sequence built from several files, and a
/// node has room for one include source, so the boundaries between the files
/// are kept here. The entries (a mapping's pairs, a sequence's items) are
/// attributed by position: each member owns the next run of them, in the
/// order the files were read. Edits keep that true. A removed entry is taken
/// off its member's count, and an edit that leaves an entry with no file to
/// go to is recorded in [`change`](Self::change), which write-back refuses.
#[derive(Debug, Clone)]
pub struct IncludedDirectory {
    /// Which directive read the directory.
    pub form: DirectoryForm,
    /// The directory, as it was resolved, for error messages.
    pub path: std::path::PathBuf,
    /// The files that were read, in the order their entries appear.
    pub members: Vec<DirectoryMember>,
    /// The first edit that cannot be written back to one of the files, when
    /// there was one. See [`change`](Self::change) for what holds now.
    pub change: Option<DirectoryChange>,
    /// How many entries an edit added to the content are still in it: items
    /// of a sequence, or pairs with a new key. None of the files holds them,
    /// but each can be taken out again, so they are counted rather than
    /// recorded in [`change`](Self::change).
    pub added_entries: usize,
    /// What the load read for this directive that nothing else here records.
    pub unrecorded: UnrecordedReads,
}

impl IncludedDirectory {
    /// Whether the directory did not exist, so it was never listed.
    pub fn was_missing(&self) -> bool {
        self.unrecorded.cost.expansions == 0
    }
}

/// What a load read for a directory include and left out of the tree: the
/// directories below the one it names, and the files a `_merge_named` dropped
/// as they hold no mapping. A copy of the directive makes the next load read
/// those again, so what that takes is kept.
#[derive(Debug, Clone, Default)]
pub struct UnrecordedReads {
    /// The directories below, the dropped files, and those the directives in
    /// these read.
    pub paths: Vec<std::path::PathBuf>,
    /// The directories that directives in these files name and that did not
    /// exist.
    pub missing_directories: Vec<std::path::PathBuf>,
    /// Whether a `!secret` in them was not found.
    pub misses_secret: bool,
    /// Whether an `!env_var` in them was not set.
    pub misses_env_var: bool,
    /// The number of files in the longest chain of includes that starts in one.
    pub longest_chain: usize,
    /// What reading all this took, and listing the directory itself. That one
    /// is not listed when it does not exist.
    pub cost: LoadCost,
}

/// Whether the entry at `index` of `collection` is one an edit added: an item
/// of a sequence, or a pair with a new key.
fn entry_is_added(collection: &YamlNode, index: usize) -> bool {
    match &collection.kind {
        YamlNodeKind::Mapping(pairs) => pairs[index].0.is_added(),
        YamlNodeKind::Sequence(items) => items[index].is_added(),
        _ => false,
    }
}

impl IncludedDirectory {
    /// How many entries of the directory's content the members hold.
    pub fn entry_count(&self) -> usize {
        self.members.iter().map(DirectoryMember::entry_count).sum()
    }

    /// The edit that keeps the content from being written back to the
    /// files, if there is one: the first recorded, or an added entry that is
    /// still there.
    pub fn change(&self) -> Option<DirectoryChange> {
        self.change
            .or((self.added_entries > 0).then_some(DirectoryChange::Added))
    }

    /// Whether the entries of `content`, the directory's content, still line
    /// up with the files, leaving out the entries an edit added: they are in
    /// none of the files, and can be taken out again. A removed entry is
    /// taken off its document, so the rest still line up; new content leaves
    /// nothing to go by.
    pub fn lines_up_with(&self, content: &YamlNode) -> bool {
        if !matches!(self.change, None | Some(DirectoryChange::Removed)) {
            return false;
        }
        let in_files = match &content.kind {
            YamlNodeKind::Mapping(pairs) => pairs.iter().filter(|(key, _)| !key.is_added()).count(),
            YamlNodeKind::Sequence(items) => items.iter().filter(|item| !item.is_added()).count(),
            _ => return false,
        };
        in_files == self.entry_count()
    }

    /// Where the entry at `position` of `content`, the directory's content,
    /// is among the entries the files hold. `None` for an entry an edit
    /// added, or when the entries no longer line up with the files (see
    /// [`lines_up_with`](Self::lines_up_with)).
    pub fn file_position(&self, content: &YamlNode, position: usize) -> Option<usize> {
        if !self.lines_up_with(content) {
            return None;
        }
        let entries = match &content.kind {
            YamlNodeKind::Mapping(pairs) => pairs.len(),
            YamlNodeKind::Sequence(items) => items.len(),
            _ => return Some(position),
        };
        if position >= entries || entry_is_added(content, position) {
            return None;
        }

        let added_before = (0..position).filter(|&index| entry_is_added(content, index));
        Some(position - added_before.count())
    }

    /// The document of a file that holds the entry at `position` of
    /// `content`, the directory's content. `None` where
    /// [`file_position`](Self::file_position) has none.
    pub fn member_document_at(
        &self,
        content: &YamlNode,
        position: usize,
    ) -> Option<&MemberDocument> {
        self.document_holding(self.file_position(content, position)?)
            .map(|(document, _)| document)
    }

    /// The document of a file that holds the entry at `position` among the
    /// entries the files hold, and where the entry is among its own.
    pub fn document_holding(&self, mut position: usize) -> Option<(&MemberDocument, usize)> {
        for document in self.members.iter().flat_map(|member| &member.documents) {
            let count = document.layout.entry_count();
            if position < count {
                return Some((document, position));
            }
            position -= count;
        }
        None
    }

    /// Note that `count` entries were added to the directory's content. Until
    /// they are taken out again, no file holds them.
    pub fn note_entries_added(&mut self, count: usize) {
        self.added_entries += count;
    }

    /// Note that an entry an edit added was taken out of the content again.
    /// The files never held it, so their entries stay as they are.
    pub fn note_added_entry_removed(&mut self) {
        self.added_entries = self.added_entries.saturating_sub(1);
    }

    /// Note that the entries at `positions`, in ascending order, were removed
    /// from the directory's content.
    ///
    /// The merge forms rewrite the file an entry came from without it. For
    /// `_named` and `_list` an entry is a whole file or document, so removing
    /// one would mean deleting a file or reshuffling documents between files:
    /// that is recorded as a change write-back refuses. Either way the entry
    /// is taken off its document, so the entries left still line up with the
    /// files and documents they come from, which anchor scoping goes by.
    pub fn note_removed(&mut self, positions: &[usize]) {
        if matches!(self.form, DirectoryForm::Named | DirectoryForm::List) {
            self.change.get_or_insert(DirectoryChange::Removed);
        }

        // From the back, so each position still counts the entries before it
        // as they were.
        for &position in positions.iter().rev() {
            self.remove_entry(position);
        }
    }

    /// Take the entry at `position` off the document that holds it.
    fn remove_entry(&mut self, mut position: usize) {
        let documents = self
            .members
            .iter_mut()
            .flat_map(|member| member.documents.iter_mut());
        for document in documents {
            let entries = document.layout.entry_count();
            if position < entries {
                document.layout.remove_entry(position);
                return;
            }
            position -= entries;
        }
    }
}

/// One file a directory include read.
#[derive(Debug, Clone)]
pub struct DirectoryMember {
    /// The id the file was registered under, for write-back.
    pub file_id: u32,
    /// The file's documents that went into the directory's content, in file
    /// order. The `_named` forms take only the first, as `!include` does; an
    /// empty file has none.
    pub documents: Vec<MemberDocument>,
}

impl DirectoryMember {
    /// How many entries of the directory's content this file holds.
    pub fn entry_count(&self) -> usize {
        self.documents
            .iter()
            .map(|document| document.layout.entry_count())
            .sum()
    }
}

/// One document of a file a directory include read.
#[derive(Debug, Clone)]
pub struct MemberDocument {
    /// The document's own `%YAML`/`%TAG` directives, `---` and the empty
    /// documents around it.
    pub stream: IncludedStream,
    /// How the document became entries of the directory's content.
    pub layout: DocumentLayout,
}

/// How one document of a file became entries of a directory's content.
#[derive(Debug, Clone)]
pub enum DocumentLayout {
    /// The document's root is one entry: the value under a `_named` key, an
    /// item of a `_list`, or a `_merge_list` document that is no sequence.
    Whole,
    /// The entries of the document's root went into the merged content: the
    /// pairs of a `_merge_named` mapping, the items of a `_merge_list`
    /// sequence.
    Merged {
        /// The document's root without its entries, kept for its comments,
        /// style and properties, and for the directive it is when the file's
        /// root is one: the entries then come from the file that directive
        /// includes. Marked modified when the file changes other than in an
        /// entry, like when an entry is removed.
        shell: Box<YamlNode>,
        /// How many of the entries are still there.
        entries: usize,
    },
    /// A [`Whole`](Self::Whole) document whose entry was removed from a
    /// `_merge_list`. The file is written back without the document.
    Removed,
}

impl DocumentLayout {
    /// How many entries of the directory's content the document holds.
    pub fn entry_count(&self) -> usize {
        match self {
            Self::Whole => 1,
            Self::Merged { entries, .. } => *entries,
            Self::Removed => 0,
        }
    }

    /// Take the entry at `position`, counted within this document, off it.
    fn remove_entry(&mut self, position: usize) {
        match self {
            Self::Whole => *self = Self::Removed,
            Self::Merged { shell, entries } => {
                *entries -= 1;
                shell.mark_modified();

                // When the document's root is a directory include, directly or
                // behind `!include`, the entry really sits in one of that
                // directory's files: its record has to follow too, so that file
                // is the one rewritten.
                let inner = shell
                    .source_mut()
                    .and_then(IncludeSource::content_directory_mut);
                if let Some(directory) = inner {
                    directory.note_removed(&[position]);
                }
            }
            Self::Removed => {}
        }
    }
}

/// An edit to a directory's content that none of its files can store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryChange {
    /// An entry was added: it would need a file of its own, or a choice of
    /// which file to go in.
    Added,
    /// A whole file or document was removed (`_named`, `_list`).
    Removed,
    /// The whole content was replaced.
    Replaced,
}

#[cfg(test)]
mod tests {
    use super::{
        Comments, FootComment, HeadComment, NodeStyle, NodeTag, RemovedEntry, ReplacedText,
        SourcePlace, YamlNode, YamlNodeKind,
    };
    use crate::scanner::{ScalarStyle, Span};

    fn span() -> Span {
        Span {
            file_id: 0,
            line: 0,
            column: 0,
            offset: 0,
        }
    }

    #[test]
    fn new_node_has_block_style_and_no_metadata() {
        let node = YamlNode::new(YamlNodeKind::Null, span());
        assert_eq!(node.style, NodeStyle::Block);
        assert!(node.anchor().is_none());
        assert!(node.tag().is_none());
        assert!(node.source().is_none());
        assert!(!node.explicit_start);
        assert!(!node.modified);
    }

    #[test]
    fn builders_set_each_field() {
        let comments = Comments {
            head: vec![HeadComment::above("note")],
            ..Default::default()
        };
        let node = YamlNode::new(
            YamlNodeKind::Scalar("v".to_owned(), ScalarStyle::Plain),
            span(),
        )
        .with_anchor(Some("a".to_owned()))
        .with_tag(Some("!t".to_owned()))
        .with_style(NodeStyle::Flow)
        .with_comments(comments);
        assert_eq!(node.anchor(), Some("a"));
        assert_eq!(node.tag().map(NodeTag::written), Some("!t"));
        assert_eq!(node.style, NodeStyle::Flow);
        assert_eq!(node.comments().head[0].text.as_ref(), "note");
        assert!(matches!(node.kind, YamlNodeKind::Scalar(..)));
    }

    #[test]
    fn head_comments_split_around_their_introducer() {
        // A section comment above the `-`, then two written below its comment.
        let comments = Comments {
            head: vec![
                HeadComment::above("above"),
                HeadComment::below("below"),
                HeadComment::below("further"),
            ],
            ..Default::default()
        };
        assert_eq!(
            comments
                .view()
                .head_above_introducer()
                .map(|comment| &*comment.text)
                .collect::<Vec<_>>(),
            ["above"]
        );
        assert_eq!(
            comments
                .view()
                .head_below_introducer()
                .map(|comment| &*comment.text)
                .collect::<Vec<_>>(),
            ["below", "further"]
        );
    }

    #[test]
    fn a_replacement_adopts_the_trivia_of_its_position() {
        let replaced = Comments {
            blank_before: 2,
            head: vec![HeadComment::above("section")],
            inline: Some("note".to_owned()),
            inline_spaces: 4,
            inline_unspaced: true,
            inline_before_value: true,
            value_pad: 3,
            compact: true,
            raw: Some("|\n  old\n".to_owned()),
            foot: vec![
                FootComment::in_brackets("inside"),
                FootComment::below("after"),
            ],
            modified: false,
            blanks_behind_value: "  ".into(),
            blanks_behind_inline: "\t".into(),
            blanks_before_inline: " \t  ".into(),
            whitespace_before: "\n ".into(),
        };
        let mut replacement = Comments {
            raw: Some("new".to_owned()),
            modified: true,
            ..Default::default()
        };
        replacement.adopt_position_from(replaced);

        // The surroundings of the slot carry over.
        assert_eq!(replacement.blank_before, 2);
        assert_eq!(&*replacement.whitespace_before, "\n ");
        assert_eq!(replacement.head[0].text.as_ref(), "section");
        assert_eq!(replacement.inline.as_deref(), Some("note"));
        assert_eq!(replacement.inline_spaces, 4);
        assert!(replacement.inline_unspaced);
        assert!(replacement.inline_before_value);
        assert_eq!(replacement.value_pad, 3);
        assert_eq!(replacement.foot, [FootComment::below("after")]);
        assert_eq!(&*replacement.blanks_behind_inline, "\t");
        assert_eq!(&*replacement.blanks_before_inline, " \t  ");
        assert_eq!(&*replacement.blanks_behind_value, "  ");

        // The old value's own text does not (a comment inside its brackets
        // is part of that), and the replacement keeps its own.
        assert!(!replacement.compact);
        assert_eq!(replacement.raw.as_deref(), Some("new"));
        assert!(replacement.modified);
    }

    #[test]
    fn mark_modified_sets_the_flag() {
        let mut node = YamlNode::new(YamlNodeKind::Null, span());
        node.mark_modified();
        assert!(node.modified);
    }

    /// Loaded items are told apart by file and offset, an edit's by serial,
    /// and the two kinds never meet.
    #[test]
    fn item_ids_tell_items_apart() {
        let at = |file_id, offset| {
            YamlNode::new(YamlNodeKind::Null, Span::new(file_id, 1, 1, offset)).item_id()
        };
        assert_eq!(at(0, 4), at(0, 4));
        assert_ne!(at(0, 4), at(0, 5));
        assert_ne!(at(0, 4), at(1, 4));

        let created = YamlNode::new(YamlNodeKind::Null, Span::default()).with_fresh_serial();
        let other = YamlNode::new(YamlNodeKind::Null, Span::default()).with_fresh_serial();
        assert_ne!(created.item_id(), other.item_id());
        assert_ne!(created.item_id(), at(0, 0));
    }

    /// A replacement answers to the identity of the item it replaced, loaded
    /// or not, and stays a node the emitter treats as new.
    #[test]
    fn a_replacement_takes_over_the_item_id() {
        let loaded = YamlNode::new(YamlNodeKind::Null, Span::new(0, 3, 5, 20));
        let mut replacement =
            YamlNode::new(YamlNodeKind::Null, Span::default()).with_fresh_serial();
        replacement.take_over_item_id(loaded.item_id());
        assert_eq!(replacement.item_id(), loaded.item_id());
        assert_ne!(replacement.serial(), 0);
        assert_eq!(replacement.span, Span::default());

        let mut again = YamlNode::new(YamlNodeKind::Null, Span::default()).with_fresh_serial();
        again.take_over_item_id(replacement.item_id());
        assert_eq!(again.item_id(), loaded.item_id());
    }

    /// A document holds one node per value, so the node's size is the memory
    /// cost of the round-trip tree. What only some nodes need lives behind a
    /// box, like the include directive a resolved node came from, or the
    /// files a directory include read.
    fn scalar(text: &str, offset: usize) -> YamlNode {
        YamlNode::new(
            YamlNodeKind::Scalar(text.to_owned(), ScalarStyle::Plain),
            Span { offset, ..span() },
        )
    }

    fn removed_positions(node: &YamlNode) -> Vec<usize> {
        match node.source_place() {
            Some(SourcePlace::WithoutEntries { removed, .. }) => {
                removed.iter().map(|entry| entry.position).collect()
            }
            _ => Vec::new(),
        }
    }

    #[test]
    fn an_inserted_item_is_counted_among_the_removed_ones() {
        let mut sequence = YamlNode::new(
            YamlNodeKind::Sequence(vec![scalar("a", 4), scalar("c", 12)]),
            span(),
        );
        let text = ReplacedText {
            range: 0..16,
            anchor: None,
            tag: None,
            is_block_collection: true,
            last_block_column: None,
            keeps_line_breaks: false,
            style: None,
        };
        let gone = RemovedEntry {
            position: 1,
            key: None,
            node: scalar("b", 8),
        };
        sequence.mark_entries_removed(Some(text), vec![gone]);
        assert_eq!(removed_positions(&sequence), [1]);

        // At index 1, in front of `c`: behind `b`, which went before `c`.
        sequence.note_entry_inserted(1);
        assert_eq!(removed_positions(&sequence), [1]);
        // At index 0, in front of `a`: `b` is a place further on.
        sequence.note_entry_inserted(0);
        assert_eq!(removed_positions(&sequence), [2]);

        // Gone again, the first new item takes no place anymore.
        let mut added = scalar("n", 0);
        added.set_source_place(Some(Box::new(SourcePlace::Added)));
        let new_item = RemovedEntry {
            position: 0,
            key: None,
            node: added,
        };
        sequence.mark_entries_removed(None, vec![new_item]);
        assert_eq!(removed_positions(&sequence), [1]);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn a_node_stays_small() {
        // A document holds one node per key and value; anything rare belongs in `NodeExtras`.
        assert!(std::mem::size_of::<YamlNode>() <= 96);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn a_comment_line_stays_small() {
        // A file can be mostly comments, each with one of these.
        assert!(std::mem::size_of::<HeadComment>() <= 64);
        assert!(std::mem::size_of::<FootComment>() <= 56);
    }

    /// A tree far deeper than the nesting cap, alternating mappings and
    /// sequences, with a scalar sibling at every level.
    fn deep_tree(depth: usize) -> YamlNode {
        let scalar = || YamlNode::new(YamlNodeKind::Scalar("x".into(), ScalarStyle::Plain), span());
        let mut node = scalar();
        for level in 0..depth {
            let kind = if level % 2 == 0 {
                YamlNodeKind::Sequence(vec![node, scalar()])
            } else {
                YamlNodeKind::Mapping(vec![(scalar(), node)])
            };
            node = YamlNode::new(kind, span());
        }
        node
    }

    /// Copying and freeing a tree recurse once per level in their derived
    /// forms; on a small thread stack both have to grow the stack or not
    /// recurse at all.
    #[test]
    fn a_deep_tree_clones_and_drops_on_a_small_stack() {
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(|| {
                let tree = deep_tree(20_000);
                let copy = tree.clone();
                drop(tree);
                drop(copy);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// The hand-written `clone` is still a deep copy: dropping the original,
    /// which takes it apart, leaves the copy whole.
    #[test]
    fn a_clone_is_independent_of_its_original() {
        let tree = deep_tree(3);
        let copy = tree.clone();
        drop(tree);

        let YamlNodeKind::Sequence(items) = &copy.kind else {
            panic!("not a sequence: {:?}", copy.kind);
        };
        assert_eq!(items.len(), 2);
        assert!(matches!(&items[0].kind, YamlNodeKind::Mapping(pairs) if pairs.len() == 1));
    }
}
