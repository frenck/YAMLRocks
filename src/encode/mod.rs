//! YAML emitter for the fast path: converts a [`Value`] tree into YAML bytes.
//!
//! The emitter produces conventional block-style YAML by default, matching the
//! layout most tools and humans expect:
//!
//! ```yaml
//! mapping:
//!   key: value
//!   list:
//!     - 1
//!     - 2
//! ```
//!
//! Flow style (`{}`/`[]`) is used for empty collections always, and for every
//! collection when [`EmitOptions::flow_style`] is set.

pub mod json;

use smallvec::SmallVec;

use crate::decode::Value;
use crate::display::shown;
use crate::fallible::{OutOfMemory, Output};
use crate::resolver::{ScalarKind, Schema};
use crate::scanner::{first_non_printable, ScalarStyle};

/// How a null value is rendered. All three forms parse back to null under the
/// YAML 1.2 core schema; the choice is purely stylistic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NullStyle {
    /// The explicit `null` keyword (unambiguous in every position). This is the
    /// type's `Default`, which only the emitter entry points that take no
    /// options use. It is not what a caller gets: `dumps` and a round-trip
    /// document write [`NullStyle::Empty`] unless `OPT_NULL_AS_KEYWORD` or
    /// `OPT_NULL_AS_TILDE` picks another form.
    #[default]
    Null,
    /// An empty node (`key:` with nothing after the colon). Only used where it is
    /// unambiguous (a block mapping value or block sequence entry); elsewhere
    /// (top level, flow collections, a mapping key) it falls back to `null`.
    Empty,
    /// The `~` indicator (unambiguous in every position, like `null`).
    Tilde,
}

impl NullStyle {
    /// The inline token for a null in a position where an *empty* node would be
    /// ambiguous (top level, flow, a key). `Empty` falls back to `null` here.
    fn inline_token(self) -> &'static str {
        match self {
            NullStyle::Tilde => "~",
            NullStyle::Null | NullStyle::Empty => "null",
        }
    }
}

/// Options controlling YAML emission.
#[derive(Debug, Clone)]
pub struct EmitOptions {
    /// Number of spaces per indentation level for nested mappings.
    pub indent: usize,
    /// Sort mapping keys alphabetically before emitting.
    pub sort_keys: bool,
    /// Emit all collections in flow style (`{}`/`[]`).
    pub flow_style: bool,
    /// Emit an explicit `---` document-start marker.
    pub explicit_start: bool,
    /// Emit an explicit `...` document-end marker.
    pub explicit_end: bool,
    /// How null values are rendered (keyword, empty, or `~`).
    pub null_style: NullStyle,
    /// When a scalar must be quoted, use double quotes (`"..."`). When `false`,
    /// prefer single quotes (`'...'`), falling back to double only where single
    /// cannot represent the value (it contains a newline).
    pub double_quotes: bool,
    /// Emit a block sequence that is a mapping value at its key's column (its
    /// dashes align with the key) instead of indenting it one level deeper. The
    /// "indentless" style favored by `kubectl` and much of the Kubernetes
    /// ecosystem; off by default (the dominant config style indents).
    pub indentless_sequences: bool,
    /// Best-effort maximum line width. `0` disables wrapping (the default): long
    /// scalars and flow collections emit on one line. When set, scalars are
    /// folded and flow collections broken at safe points to keep lines at or
    /// below the width, but only where a break cannot change the decoded value
    /// (so a run of spaces, or a line with no break opportunity, may still
    /// exceed it). A soft limit, like PyYAML's `width`.
    pub width: usize,
    /// The YAML version the output targets. Governs quoting: strict YAML 1.1
    /// (`Schema::Yaml11`) additionally quotes the scalars only that schema reads
    /// as non-strings (bare `y`/`n` booleans, sexagesimal `1:30`), so the output
    /// re-reads identically under 1.1. The default (`Yaml12`) and the
    /// PyYAML-compat 1.1 variant keep the conservative cross-schema quoting.
    /// Both 1.1 variants also quote a bare `=`, and a string with a `?` in a flow
    /// collection, which PyYAML refuses to load.
    pub schema: Schema,
}

impl Default for EmitOptions {
    fn default() -> Self {
        Self {
            indent: 2,
            sort_keys: false,
            flow_style: false,
            explicit_start: false,
            explicit_end: false,
            null_style: NullStyle::Empty,
            double_quotes: true,
            indentless_sequences: false,
            width: 0,
            schema: Schema::Yaml12,
        }
    }
}

/// Why the emitter never meets a [`Value::Shared`]: it encodes trees built
/// from Python objects. A decoded tree is expanded first, with
/// [`crate::stack::expand_value_tree`].
const SHARED_IS_DECODED_ONLY: &str =
    "a shared node in the emitter: only a decoded tree holds one, and it is expanded first";

/// Encode a single [`Value`] into YAML bytes. `value` holds no
/// [`Value::Shared`] node (see [`SHARED_IS_DECODED_ONLY`]).
pub fn encode(value: &Value<'_>, options: &EmitOptions) -> Result<Vec<u8>, OutOfMemory> {
    let mut emitter = Emitter::new(options);
    if options.explicit_start {
        emitter.buf.extend_from_slice(b"---\n");
    }
    emitter.emit_root(value);
    if options.explicit_end {
        emitter.buf.extend_from_slice(b"...\n");
    }
    emitter.buf.into_bytes()
}

struct Emitter<'a> {
    buf: Output,
    options: &'a EmitOptions,
    /// True while emitting a mapping key. A key must stay on one line to remain a
    /// valid implicit key, so all width-driven line breaking (scalar folding and
    /// flow-separator breaks) is suppressed for the whole key subtree.
    emitting_key: bool,
}

impl<'a> Emitter<'a> {
    fn new(options: &'a EmitOptions) -> Self {
        Self {
            // Most documents emit to more than a couple hundred bytes; starting
            // larger skips the first few doubling reallocations (each of which
            // copies the whole buffer) for the common case, at a negligible cost
            // for tiny ones.
            buf: Output::with_capacity(1024),
            options,
            emitting_key: false,
        }
    }

    /// The number of spaces each nesting level adds for mappings.
    #[inline]
    fn step(&self) -> usize {
        self.options.indent.max(1)
    }

    /// Whether `value` should be emitted as a multi-line block collection
    /// rather than inline.
    fn is_block(&self, value: &Value) -> bool {
        if self.options.flow_style {
            return false;
        }
        match value {
            Value::Sequence(items) => !items.is_empty(),
            Value::Mapping(pairs) => !pairs.is_empty(),
            _ => false,
        }
    }

    // -- Top level --

    fn emit_root(&mut self, value: &Value) {
        match value {
            Value::Mapping(pairs) if self.is_block(value) => {
                self.emit_block_mapping(pairs, 0);
            }
            Value::Sequence(items) if self.is_block(value) => {
                self.emit_block_sequence(items, 0);
            }
            Value::String(s) if Self::use_literal_block(s) => {
                self.emit_literal_block(s, 0, self.step());
            }
            // A tagged root value: `!tag` then its inner value, which may itself
            // be a block collection or block scalar. A tagged null is the tag
            // alone (see `emit_value_after_colon`).
            Value::Tagged(tag, inner) => {
                self.buf.extend_from_slice(tag.as_bytes());
                match &inner.value {
                    Value::Null => self.buf.push(b'\n'),
                    _ => self.emit_value_after_colon(inner, 0),
                }
            }
            _ => {
                self.emit_inline(value, false);
                self.buf.push(b'\n');
            }
        }
    }

    // -- Block mapping --

    fn emit_block_mapping(&mut self, pairs: &[(Value, Value)], indent: usize) {
        let ordered = self.order_pairs(pairs);
        for (i, (key, val)) in ordered.iter().enumerate() {
            self.write_indent(indent);
            self.emit_block_pair(key, val, indent, i > 0);
        }
    }

    /// Emit a mapping whose first pair sits on the line already opened by a
    /// sequence dash (`- key: value`). `indent` is the column of the keys.
    fn emit_block_mapping_after_dash(&mut self, pairs: &[(Value, Value)], indent: usize) {
        let ordered = self.order_pairs(pairs);
        for (i, (key, val)) in ordered.iter().enumerate() {
            if i > 0 {
                self.write_indent(indent);
            }
            self.emit_block_pair(key, val, indent, i > 0);
        }
    }

    /// Emit one block-mapping pair (the caller has written the key's indent).
    ///
    /// Two kinds of key are written in the explicit `? key` / `: value` form.
    /// A *non-first* tagged key: an inline tagged key (`!t k:`) after a
    /// previous entry would have its `!t` read as that entry's value's node
    /// property, since a tag at the mapping's indent binds to the preceding
    /// value (a reparse error). The `?` indicator starts a fresh key that no
    /// preceding value can absorb; a first pair has no preceding sibling, so it
    /// stays in the compact inline form. And a key longer than an implicit key
    /// may be, which would not load back otherwise.
    fn emit_block_pair(&mut self, key: &Value, val: &Value, indent: usize, not_first: bool) {
        let key_start = self.buf.len();
        self.emit_key(key, false);

        let tagged_after_sibling = not_first && matches!(key, Value::Tagged(..));
        if tagged_after_sibling || self.key_too_long(key_start) {
            self.buf.insert(key_start, b"? ");
            // A tagged null key ends in the space that separates its tag from
            // the `:`; on a line of its own that space would only trail.
            if matches!(key, Value::Tagged(_, inner) if matches!(inner.value, Value::Null)) {
                self.buf.pop();
            }
            self.buf.push(b'\n');
            self.write_indent(indent);
        }

        self.buf.push(b':');
        self.emit_value_after_colon(val, indent);
    }

    /// Whether the key written from `key_start` on is too long to be an
    /// implicit key, so it needs the explicit `? key` form to load back.
    fn key_too_long(&self, key_start: usize) -> bool {
        crate::emit_util::exceeds_implicit_key_limit(&self.buf[key_start..])
    }

    /// Emit the portion after a mapping key's colon, choosing inline or block.
    fn emit_value_after_colon(&mut self, val: &Value, indent: usize) {
        // Grow the native stack on demand: emitting a deeply nested value
        // recurses once per level, and the tree (already bounded by the build
        // depth cap) could otherwise overflow a small thread stack. Every block
        // descent passes through here. See [`crate::stack`].
        crate::stack::guard(|| self.emit_value_after_colon_inner(val, indent))
    }

    fn emit_value_after_colon_inner(&mut self, val: &Value, indent: usize) {
        match val {
            Value::Mapping(m) if self.is_block(val) => {
                self.buf.push(b'\n');
                self.emit_block_mapping(m, indent + self.step());
            }
            Value::Sequence(s) if self.is_block(val) => {
                self.buf.push(b'\n');
                // Indentless style aligns the dashes with the key; the default
                // indents the sequence one level under it.
                let seq_indent = if self.options.indentless_sequences {
                    indent
                } else {
                    indent + self.step()
                };
                self.emit_block_sequence(s, seq_indent);
            }
            Value::String(s) if Self::use_literal_block(s) => {
                self.buf.push(b' ');
                self.emit_literal_block(s, indent, indent + self.step());
            }
            // An empty-style null in block mapping-value position emits nothing
            // after the colon (`key:`), which the parser reads back as null.
            Value::Null if self.options.null_style == NullStyle::Empty => {
                self.buf.push(b'\n');
            }
            // A custom-tagged value: emit `!tag` then its inner value exactly as
            // if it followed the colon, so a scalar stays inline (`!tag foo`), a
            // collection drops to an indented block (`!tag\n  a: 1`), and a
            // multi-line string becomes a tagged block scalar (`!tag |-`).
            Value::Tagged(tag, inner) => {
                self.buf.push(b' ');
                self.buf.extend_from_slice(tag.as_bytes());
                match &inner.value {
                    // A tagged null is the empty node under its tag (`key: !tag`)
                    // in every null style: under a tag, `null` and `~` are no
                    // longer the null keyword, and would read back as strings.
                    Value::Null => self.buf.push(b'\n'),
                    // A tagged block sequence always indents under the tag, even
                    // in indentless mode: the tag sits on the line above, so the
                    // indentless style (dashes at the key's column) would not bind
                    // the tag to the sequence and it would be lost on reload. The
                    // indented layout is what the default mode already produces.
                    Value::Sequence(s) if self.is_block(inner) => {
                        self.buf.push(b'\n');
                        self.emit_block_sequence(s, indent + self.step());
                    }
                    _ => self.emit_value_after_colon(inner, indent),
                }
            }
            _ => {
                self.buf.push(b' ');
                self.emit_inline(val, false);
                self.buf.push(b'\n');
            }
        }
    }

    /// Whether a multi-line string can be emitted as a literal block scalar.
    /// Delegates to the shared [`crate::emit_util::use_literal_block`] so the fast
    /// encoder and the round-trip `represent` path agree.
    fn use_literal_block(value: &str) -> bool {
        crate::emit_util::use_literal_block(value)
    }

    /// Emit a string as a literal block scalar (`|`), choosing the chomping
    /// indicator from the value's trailing newlines so it round-trips exactly:
    /// none → strip (`|-`), one → clip (`|`), two or more → keep (`|+`). The
    /// writer is shared with the round-trip emitter
    /// ([`crate::emit_util::push_block_scalar`]) so the chomping rules cannot
    /// drift between the two. `parent_indent` is the indentation of the
    /// mapping or sequence holding the value, `body_indent` the column its
    /// lines are written at.
    fn emit_literal_block(&mut self, value: &str, parent_indent: usize, body_indent: usize) {
        crate::emit_util::push_block_scalar(&mut self.buf, value, b'|', parent_indent, body_indent);
    }

    // -- Block sequence --

    fn emit_block_sequence(&mut self, items: &[Value], indent: usize) {
        // A block sequence nested directly in another (`- - x`) recurses here
        // without passing through `emit_value_after_colon` or `emit_inline`, so
        // it needs its own stack check. See [`crate::stack`].
        crate::stack::guard(|| self.emit_block_sequence_inner(items, indent))
    }

    fn emit_block_sequence_inner(&mut self, items: &[Value], indent: usize) {
        // Sequence item content begins after "- ", two columns in.
        let child_indent = indent + 2;
        for item in items {
            self.write_indent(indent);
            self.buf.push(b'-');
            match item {
                Value::Mapping(m) if self.is_block(item) => {
                    self.buf.push(b' ');
                    self.emit_block_mapping_after_dash(m, child_indent);
                }
                Value::Sequence(s) if self.is_block(item) => {
                    self.buf.push(b'\n');
                    self.emit_block_sequence(s, child_indent);
                }
                Value::String(s) if Self::use_literal_block(s) => {
                    self.buf.push(b' ');
                    self.emit_literal_block(s, indent, child_indent);
                }
                // An empty-style null as a block sequence entry is a bare `-`,
                // which the parser reads back as a null item.
                Value::Null if self.options.null_style == NullStyle::Empty => {
                    self.buf.push(b'\n');
                }
                // A tagged sequence item: `- !tag` then its inner value (inline
                // for a scalar, an indented block for a collection).
                Value::Tagged(tag, inner) => {
                    self.buf.push(b' ');
                    self.buf.extend_from_slice(tag.as_bytes());
                    match &inner.value {
                        // The tag alone, as after a key's colon.
                        Value::Null => self.buf.push(b'\n'),
                        // A tagged block sequence must indent under the dash, even
                        // in indentless mode: the tag sits on the dash line, so an
                        // indentless inner sequence (dashes at the outer column)
                        // would not bind to the tag. Its dashes would read as more
                        // items of the outer sequence, dropping the tag and merging
                        // the nesting on reload. Indenting keeps it the tag's child.
                        Value::Sequence(s) if self.is_block(inner) => {
                            self.buf.push(b'\n');
                            self.emit_block_sequence(s, child_indent);
                        }
                        _ => self.emit_value_after_colon(inner, indent),
                    }
                }
                _ => {
                    self.buf.push(b' ');
                    self.emit_inline(item, false);
                    self.buf.push(b'\n');
                }
            }
        }
    }

    // -- Inline values (no trailing newline) --

    /// Emit a value on a single line. `in_flow` is true when the value sits
    /// inside a flow collection (`[...]`/`{...}`), where a string containing a
    /// flow indicator (`,[]{}`) must be quoted or it would break the structure;
    /// in block context (a block value or key) those characters are ordinary.
    fn emit_inline(&mut self, value: &Value, in_flow: bool) {
        // Every flow descent passes through here; grow the stack on demand so a
        // deeply nested flow collection cannot overflow a small thread stack.
        // See [`crate::stack`].
        crate::stack::guard(|| self.emit_inline_inner(value, in_flow))
    }

    fn emit_inline_inner(&mut self, value: &Value, in_flow: bool) {
        match value {
            Value::Null => self
                .buf
                .extend_from_slice(self.options.null_style.inline_token().as_bytes()),
            Value::Bool(true) => self.buf.extend_from_slice(b"true"),
            Value::Bool(false) => self.buf.extend_from_slice(b"false"),
            // Format the integer straight into the output buffer via itoa, a
            // specialized integer formatter that is faster than `core::fmt` and
            // produces the exact same digits, with no throwaway `String` per int.
            Value::Int(i) => {
                let mut itoa_buf = itoa::Buffer::new();
                self.buf.extend_from_slice(itoa_buf.format(*i).as_bytes());
            }
            // A big integer is already its literal text, decimal or (past
            // Python's decimal digit limit) hex; emit it verbatim. Both read
            // back as the same int under either schema and need no quoting.
            Value::BigInt(s) => self.buf.extend_from_slice(s.as_bytes()),
            Value::Float(f) => crate::emit_util::push_canonical_float(&mut self.buf, *f),
            Value::String(s) => self.emit_string_inline(s, in_flow),
            // It has the shape of a timestamp, so nothing in it ends a plain scalar.
            Value::PlainTimestamp(text) => self.buf.extend_from_slice(text.as_bytes()),
            // A resolved timestamp emits as its ISO scalar. The fast dump path
            // builds a text from a Python date/datetime, so this is only
            // reached for a decoded `Value` tree carrying a timestamp.
            Value::Timestamp(ts) => self.emit_string_inline(&ts.to_iso(), in_flow),
            Value::Sequence(items) => self.emit_flow_sequence(items),
            Value::Mapping(pairs) => self.emit_flow_mapping(pairs),
            Value::Tagged(tag, inner) => {
                self.buf.extend_from_slice(tag.as_bytes());
                self.buf.push(b' ');
                // A tagged null is the tag alone, as in block context. The
                // space after it stays: it keeps the `,`, `]`, `}` or `:` that
                // follows out of the tag (`[!tag , 1]`, `!tag : 1`).
                if !matches!(&inner.value, Value::Null) {
                    self.emit_inline(inner, in_flow);
                }
            }
            Value::Shared(_) => unreachable!("{SHARED_IS_DECODED_ONLY}"),
        }
    }

    /// Emit a mapping key inline. Keys are always rendered on a single line, in
    /// a block mapping and a flow mapping alike. `in_flow` is whether the key
    /// sits inside a flow collection (where flow indicators must be quoted); a
    /// collection key descends into flow internally, flagging its own elements.
    fn emit_key(&mut self, key: &Value, in_flow: bool) {
        // Suppress all width-driven line breaking for the whole key subtree: a
        // key folded or broken across lines is no longer a valid implicit key, so
        // the `:` after it detaches and the data changes on reload.
        let was_key = self.emitting_key;
        self.emitting_key = true;
        self.emit_inline(key, in_flow);
        self.emitting_key = was_key;
    }

    fn emit_string_inline(&mut self, value: &str, in_flow: bool) {
        if value.is_empty() {
            let empty = if self.options.double_quotes {
                b"\"\"".as_slice()
            } else {
                b"''".as_slice()
            };
            self.buf.extend_from_slice(empty);
        } else if needs_quoting(value, self.options.schema)
            || (in_flow && needs_quoting_in_flow(value, self.options.schema))
        {
            // Inside a flow collection, a `,`/`[`/`]`/`{`/`}` anywhere in the
            // scalar would end the entry or collection early; quoting keeps it a
            // single value. In block context those bytes are ordinary content.
            self.emit_quoted_string(value);
        } else if self.would_wrap(value) {
            // A plain scalar that would exceed the width is emitted double-quoted
            // and folded inside the quotes, never folded as a bare plain scalar.
            // Inserting a newline into a plain scalar is unsafe: the continuation
            // line can begin with an indicator (`?`/`:`/`!`/`&`/`*`/...) or land
            // at an enclosing collection's indent, either of which changes the
            // decoded value (`M !` folding to `M\n  !` reads `!` as a tag;
            // `{k: a ? b}` folding reads `? b` as a key). A break inside quotes
            // always folds back to a single space, so quoting makes wrapping safe
            // in every position. Keys are excluded by `would_wrap`.
            self.emit_quoted_string(value);
        } else {
            self.buf.extend_from_slice(value.as_bytes());
        }
    }

    fn emit_quoted_string(&mut self, value: &str) {
        // Double quotes are the default. In single-quote mode use single quotes
        // when the value can be represented that way (a single-quoted scalar
        // cannot contain a line break, nor escape a control character), otherwise
        // fall back to double.
        let single_ok = crate::emit_util::single_quotable(value, self.options.double_quotes);
        if self.options.width > 0 && !self.emitting_key {
            // Fold the (already-escaped) body between the quotes. A space in the
            // body folds the same way as in a plain scalar; the surrounding
            // quotes are unaffected. Never fold a key: a quoted key spread across
            // lines stops being a valid implicit key, so the `:` detaches.
            //
            // Continuation lines indent to the scalar's start column, which always
            // sits past the enclosing key/dash (the scalar is emitted after them).
            // A multi-line quoted scalar must be indented past its block context,
            // so the line's leading indent is too shallow for a value after a dash
            // (`- k: ...`, where it would land at the mapping's own column).
            //
            // Clamp a root scalar's column 0 to 1: a continuation line at column 0
            // that happens to start with `---`/`...` re-reads as a document marker
            // ("a document marker cannot appear inside a quoted scalar"). The fold
            // already strips a continuation line's leading whitespace on reload, so
            // the extra space leaves the value unchanged.
            let cont_indent = self.current_column().max(1);
            self.emit_folded(value, single_ok, cont_indent);
        } else if single_ok {
            crate::emit_util::push_single_quoted(&mut self.buf, value);
        } else {
            crate::emit_util::push_double_quoted(&mut self.buf, value);
        }
    }

    fn emit_flow_sequence(&mut self, items: &[Value]) {
        self.buf.push(b'[');
        let cont_indent = self.current_line_indent() + self.step();
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                self.emit_flow_separator(cont_indent);
            }
            self.emit_inline(item, true);
        }
        self.buf.push(b']');
    }

    fn emit_flow_mapping(&mut self, pairs: &[(Value, Value)]) {
        self.buf.push(b'{');
        let cont_indent = self.current_line_indent() + self.step();
        let ordered = self.order_pairs(pairs);
        for (i, (key, val)) in ordered.iter().enumerate() {
            if i > 0 {
                self.emit_flow_separator(cont_indent);
            }

            // A key too long to be implicit is marked explicit with `? `,
            // which lifts the length limit (`{? long-key: value}`).
            let key_start = self.buf.len();
            self.emit_key(key, true);
            if self.key_too_long(key_start) {
                self.buf.insert(key_start, b"? ");
            }
            self.buf.extend_from_slice(b": ");
            self.emit_inline(val, true);
        }
        self.buf.push(b'}');
    }

    /// The `, ` between flow entries, broken onto a new indented line when the
    /// current line has reached the width. Whitespace between flow tokens is
    /// insignificant, so a break here never changes the decoded value, except
    /// inside a key, where it would split the implicit key across lines.
    fn emit_flow_separator(&mut self, cont_indent: usize) {
        self.buf.push(b',');
        if self.options.width > 0
            && !self.emitting_key
            && self.current_column() >= self.options.width
        {
            self.buf.push(b'\n');
            self.write_indent(cont_indent);
        } else {
            self.buf.push(b' ');
        }
    }

    // -- Helpers --

    /// Return the pairs in emission order, sorted by key when requested.
    ///
    /// The refs live inline for a typical small mapping, so emitting one does
    /// not allocate.
    fn order_pairs<'p, 'v>(
        &mut self,
        pairs: &'p [(Value<'v>, Value<'v>)],
    ) -> SmallVec<[&'p (Value<'v>, Value<'v>); 8]> {
        let mut refs: SmallVec<[&(Value<'v>, Value<'v>); 8]> = SmallVec::new();
        if refs.try_reserve_exact(pairs.len()).is_err() {
            self.buf.fail();
            return refs;
        }

        refs.extend(pairs);
        if self.options.sort_keys {
            refs.sort_by(|(a, _), (b, _)| compare_keys(a, b));
        }
        refs
    }

    fn write_indent(&mut self, indent: usize) {
        self.buf.push_spaces(indent);
    }

    /// The column (in bytes) reached on the current, last line of `buf`.
    fn current_column(&self) -> usize {
        match self.buf.iter().rposition(|&b| b == b'\n') {
            Some(newline) => self.buf.len() - newline - 1,
            None => self.buf.len(),
        }
    }

    /// The leading-space indentation of the current line: the parent block's
    /// indent for a value being emitted on it. Continuation lines of a folded
    /// scalar must be indented deeper than this.
    fn current_line_indent(&self) -> usize {
        let start = self
            .buf
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |newline| newline + 1);
        self.buf[start..].iter().take_while(|&&b| b == b' ').count()
    }

    /// Whether a plain `value` at the current column would exceed the width and
    /// has a foldable break point, so it is worth emitting quoted-and-folded
    /// rather than leaving it to overflow on one line. False in key position: a
    /// key must stay on one line, so width never applies to it.
    fn would_wrap(&self, value: &str) -> bool {
        self.options.width > 0
            && !self.emitting_key
            && self.current_column() + value.len() > self.options.width
            && has_breakable_space(value)
    }

    /// Append `value` to `buf` as a quoted scalar, in single quotes when
    /// `single`, folding it across lines so each stays at or
    /// below `self.options.width`. A fold replaces one space with a newline plus
    /// `cont_indent` spaces; on reload that whole break collapses back to the
    /// single space, so the decoded value is unchanged. Breaks are only taken at
    /// a single space flanked by non-spaces, never inside a run of spaces (which
    /// would lose one), so a run of spaces or a break-free span may exceed the
    /// width. Used only for quoted scalar bodies (a break inside quotes is safe);
    /// a plain scalar that needs wrapping is quoted first (see `emit_string_inline`).
    fn emit_folded(&mut self, value: &str, single: bool, cont_indent: usize) {
        let width = self.options.width;
        crate::emit_util::push_folded_quoted(
            &mut self.buf,
            value,
            single,
            true,
            cont_indent,
            width,
        );
    }
}

/// Total ordering of mapping keys for `sort_keys`, so *every* key type sorts
/// deterministically, not just strings. Keys are grouped by type, then ordered
/// within a group: booleans `false` before `true`, numbers numerically (matching
/// PyYAML's numeric sort, so the PyYAML-compat `dumps` agrees), strings
/// lexically. Every complex key (a sequence, mapping, or tagged node) shares one
/// rank, so complex keys keep their relative input order via the stable sort. A
/// mapping with only string keys, the common case, sorts as a plain string sort
/// would.
pub(crate) fn compare_keys(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    fn rank(v: &Value) -> u8 {
        match v {
            Value::Null => 0,
            Value::Bool(_) => 1,
            Value::Int(_) | Value::BigInt(_) | Value::Float(_) => 2,
            Value::String(_) | Value::PlainTimestamp(_) | Value::Timestamp(_) => 3,
            // All complex keys share a rank so the stable sort leaves them in
            // input order (there is no meaningful cross-type ordering for them).
            Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(..) => 4,
            Value::Shared(_) => unreachable!("{SHARED_IS_DECODED_ONLY}"),
        }
    }

    // A number's `f64` value, for cross-representation numeric ordering. Exact for
    // the common `Int` vs `Int` case (handled before this); adequate for ordering
    // elsewhere (a huge `BigInt` may tie, which the stable sort then leaves in
    // input order).
    fn num(v: &Value) -> f64 {
        match v {
            Value::Int(i) => *i as f64,
            Value::Float(f) => *f,
            Value::BigInt(s) => crate::resolver::bigint::to_f64(s),
            _ => f64::NAN,
        }
    }

    rank(a).cmp(&rank(b)).then_with(|| match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (
            Value::String(x) | Value::PlainTimestamp(x),
            Value::String(y) | Value::PlainTimestamp(y),
        ) => x.as_ref().cmp(y.as_ref()),
        _ if rank(a) == 2 => num(a).total_cmp(&num(b)),
        // Null, or two complex keys: keep the stable sort's input order.
        _ => Ordering::Equal,
    })
}

/// Whether the string contains a flow indicator (`,` `[` `]` `{` `}`) anywhere.
/// Such a character is ordinary content in a block scalar but ends an entry or
/// collection inside a flow context, so a flow-context scalar carrying one must
/// be quoted. ([`needs_quoting`] already covers a *leading* indicator; this also
/// catches one in the middle or at the end.)
pub(crate) fn has_flow_indicator(value: &str) -> bool {
    value
        .bytes()
        .any(|b| matches!(b, b',' | b'[' | b']' | b'{' | b'}'))
}

/// Whether a string that can be plain in a block context must be quoted inside a
/// flow collection. A flow indicator would end it there. Under a YAML 1.1 schema
/// a `?` counts too: PyYAML ends a plain scalar at any `?` in a flow collection,
/// as in `[http://x/?a=1]`, and refuses the document.
pub(crate) fn needs_quoting_in_flow(value: &str, schema: Schema) -> bool {
    has_flow_indicator(value) || (schema.is_yaml_11() && value.contains('?'))
}

/// Whether `value` contains a space flanked by non-spaces: the only place a fold
/// may break, since breaking inside a run of spaces would drop one. Used to
/// decide whether wrapping a long scalar can actually shorten any line.
pub(crate) fn has_breakable_space(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.iter().enumerate().any(|(i, &b)| {
        b == b' ' && i > 0 && bytes[i - 1] != b' ' && bytes.get(i + 1).is_some_and(|&n| n != b' ')
    })
}

/// Determine whether a plain scalar string would be misinterpreted and thus
/// needs quoting. Shared with the round-trip assignment path so an edited string
/// value is quoted by exactly the same rules as a freshly dumped one.
pub(crate) fn needs_quoting(value: &str, schema: Schema) -> bool {
    if value.is_empty() {
        return true;
    }

    // A leading byte order mark (U+FEFF) at stream start is stripped by the
    // scanner as an encoding marker, so an unquoted value beginning with one
    // would lose it. Quoting moves a real `\u{feff}` inside the quotes, where it
    // survives. (The round-trip emitter has the same guard.)
    if value.starts_with('\u{feff}') {
        return true;
    }

    // Strings that collide with YAML keywords (null/bool/inf/nan) or common
    // YAML 1.1 boolean spellings. Quoting these keeps `dumps` output stable
    // regardless of the reader's schema version. The single-letter forms
    // (`y`/`Y`/`n`/`N`) are deliberately omitted: they are common, legitimate
    // 1.2 keys and values (coordinates, counts), and quoting them everywhere
    // would harm the default-schema output for the same narrow, explicitly
    // opted-in 1.1 benefit as the sexagesimal case noted below.
    if matches!(
        value,
        "null"
            | "Null"
            | "NULL"
            | "~"
            | "true"
            | "True"
            | "TRUE"
            | "false"
            | "False"
            | "FALSE"
            | ".inf"
            | ".Inf"
            | ".INF"
            | "-.inf"
            | "-.Inf"
            | "-.INF"
            | "+.inf"
            | "+.Inf"
            | "+.INF"
            | ".nan"
            | ".NaN"
            | ".NAN"
            | "yes"
            | "Yes"
            | "YES"
            | "no"
            | "No"
            | "NO"
            | "on"
            | "On"
            | "ON"
            | "off"
            | "Off"
            | "OFF"
            // The document-end marker: an unquoted `...` reparses as the end of
            // the document (yielding null), so the string is lost. Its sibling
            // `---` is already covered by the leading-`-` indicator check below.
            | "..."
            // The merge indicator: an unquoted `<<` key reparses as a merge key,
            // changing the document. Quoting keeps it a literal string.
            | "<<"
    ) {
        return true;
    }

    // A string beginning with the document-end marker `...` followed by a space
    // or tab also reparses as the end of the document (the marker needs only
    // trailing whitespace, not a bare line), so everything after it is lost. The
    // exact `...` is covered by the keyword match above; the `---` document-start
    // marker (bare or with trailing content) is covered by the leading-`-`
    // indicator check below.
    if value.as_bytes().starts_with(b"...") && matches!(value.as_bytes().get(3), Some(b' ' | b'\t'))
    {
        return true;
    }

    // Strict YAML 1.1 reads bare `y`/`Y`/`n`/`N` as booleans. The default schema
    // and the PyYAML-compat 1.1 variant both treat them as plain strings (the
    // common, legitimate config use), so they are quoted only when the output
    // targets strict 1.1, where leaving them bare would flip a string to a bool.
    if schema == Schema::Yaml11 && matches!(value, "y" | "Y" | "n" | "N") {
        return true;
    }

    // YAML 1.1 gives a bare `=` its own type, the default-value indicator.
    // yamlrocks reads it as the string it is, but PyYAML has no safe
    // constructor for it and refuses the whole document. The 1.2 core schema
    // has no such type, so the default output leaves it bare.
    if schema.is_yaml_11() && value == "=" {
        return true;
    }

    let bytes = value.as_bytes();

    // Leading indicator characters that change the meaning of the line.
    if matches!(
        bytes[0],
        b'-' | b'?'
            | b':'
            | b','
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'#'
            | b'&'
            | b'*'
            | b'!'
            | b'|'
            | b'>'
            | b'\''
            | b'"'
            | b'%'
            | b'@'
            | b'`'
    ) {
        return true;
    }

    // Leading or trailing whitespace must be quoted to survive a round-trip.
    if bytes[0] == b' ' || bytes[0] == b'\t' {
        return true;
    }
    if matches!(bytes[bytes.len() - 1], b' ' | b'\t') {
        return true;
    }

    // Sequences that introduce structure or comments inside the scalar force
    // quoting: a `:` before a space (or at end) is a mapping indicator, and a `#`
    // after a space starts a comment.
    for i in 0..bytes.len() {
        match bytes[i] {
            b':' if i + 1 == bytes.len() || bytes[i + 1] == b' ' => return true,
            b'#' if i > 0 && bytes[i - 1] == b' ' => return true,
            _ => {}
        }
    }

    // A control character unsafe in a plain scalar forces quoting (and, in the
    // quoted path, escaping): every C0 control (`\t`/`\n`/`\r` included, since a
    // raw break or tab corrupts a plain scalar), plus everything
    // [`needs_escape`] covers: DEL, the C1 controls, the non-characters, and
    // the YAML 1.1 line breaks NEL/LS/PS, which PyYAML would read as the end of
    // the line. Checked over `chars` because all but DEL are multi-byte in
    // UTF-8.
    //
    // [`needs_escape`]: crate::emit_util::needs_escape
    if value
        .chars()
        .any(|c| (c as u32) < 0x20 || crate::emit_util::needs_escape(c))
    {
        return true;
    }

    // Quote iff the value would resolve back to a *number* under the YAML 1.2 or
    // 1.1 schema, so a dumped string stays a string when re-loaded under either.
    // Reusing the resolvers (rather than a looser "looks numeric" heuristic) means
    // a string is quoted exactly when it has to be: `1.5`, `0x1F`, and the 1.1
    // forms `0777`/`0b101`/`1_000` are quoted, but `2.0.0` and `0.0.0.0` are
    // numbers under neither schema and emit unquoted (matching PyYAML and ruamel).
    // This also makes emit-quoting agree with decode-resolution by construction:
    // `dumps` never produces a scalar `loads` reads back as a different type.
    //
    // When the output targets a YAML 1.1 schema, quote exactly what *that* schema
    // re-reads as a number, so the value survives a round-trip through it. Both
    // 1.1 variants read sexagesimal (`1:30`, `10:20:30`) and leading-
    // underscore numerics (`_5`); PyYAML-compat differs from strict 1.1 only in
    // its boolean set (the bare `y`/`n` case handled above), not in numbers. The
    // 1.2 default keeps its conservative cross-schema quoting: it quotes 1.1
    // numbers for stability but leaves sexagesimal bare (it overlaps timestamps,
    // and 1.2 does not read it).
    //
    // Cheap gate first: every YAML int/float begins with a digit, sign, or dot
    // (and, under 1.1 only, a leading `_`), so a value that does not cannot be a
    // number. This skips the (relatively costly) resolver classification for the
    // overwhelmingly common non-numeric string value.
    let numeric_start = matches!(bytes[0], b'0'..=b'9' | b'+' | b'-' | b'.')
        || (bytes[0] == b'_' && schema != Schema::Yaml12);
    if !numeric_start {
        return false;
    }
    if resolves_to_number(value, Schema::Yaml12) {
        return true;
    }
    match schema {
        Schema::Yaml12 => !value.contains(':') && resolves_to_number(value, Schema::Yaml11),
        // A 1.1 reader (PyYAML, ruamel) also reads a timestamp/date (`2020-01-02`,
        // `2020-01-02T10:00:00Z`) as a `datetime`, not a string. Timestamp
        // resolution is not part of the schema here (it is opt-in, see
        // `crate::resolver::timestamp`), so `resolves_to_number` misses them;
        // quote them here so a dumped string re-reads as a string under 1.1
        // rather than flipping to a date. The 1.2 default leaves them bare: 1.2
        // core does not read timestamps.
        Schema::Yaml11 | Schema::Yaml11PyYaml => {
            resolves_to_number(value, schema) || is_yaml_11_timestamp(value)
        }
    }
}

/// Whether `value` matches the YAML 1.1 timestamp shape a 1.1 reader (PyYAML,
/// ruamel) resolves to a date/datetime. Mirrors PyYAML's timestamp regex: a
/// `YYYY-MM-DD` date, or a full `YYYY-M-D(T| )H:MM:SS(.frac)?( ?TZ)?` datetime.
fn is_yaml_11_timestamp(value: &str) -> bool {
    let b = value.as_bytes();
    let n = b.len();
    let is_digit = |i: usize| i < n && b[i].is_ascii_digit();
    // Year: exactly four digits then `-`.
    if !(is_digit(0) && is_digit(1) && is_digit(2) && is_digit(3)) || n < 5 || b[4] != b'-' {
        return false;
    }
    // The date-only form is exactly `YYYY-MM-DD` (two-digit month and day).
    if n == 10 && is_digit(5) && is_digit(6) && b[7] == b'-' && is_digit(8) && is_digit(9) {
        return true;
    }
    // Full datetime: month and day may be one or two digits.
    let mut i = 5;
    let take_1_2_digits = |start: usize| -> Option<usize> {
        let mut j = start;
        while j < n && b[j].is_ascii_digit() && j - start < 2 {
            j += 1;
        }
        (j > start).then_some(j)
    };
    let Some(j) = take_1_2_digits(i) else {
        return false;
    };
    i = j;
    if i >= n || b[i] != b'-' {
        return false;
    }
    i += 1;
    let Some(j) = take_1_2_digits(i) else {
        return false;
    };
    i = j;
    // Separator: `T`/`t`, or one or more spaces/tabs.
    if i < n && (b[i] == b'T' || b[i] == b't') {
        i += 1;
    } else if i < n && (b[i] == b' ' || b[i] == b'\t') {
        while i < n && (b[i] == b' ' || b[i] == b'\t') {
            i += 1;
        }
    } else {
        return false;
    }
    // Hour: one or two digits, then `:MM:SS`.
    let Some(j) = take_1_2_digits(i) else {
        return false;
    };
    i = j;
    let two_digits = |start: usize| -> bool {
        start + 1 < n && b[start].is_ascii_digit() && b[start + 1].is_ascii_digit()
    };
    if i >= n || b[i] != b':' || !two_digits(i + 1) {
        return false;
    }
    i += 3;
    if i >= n || b[i] != b':' || !two_digits(i + 1) {
        return false;
    }
    i += 3;
    // Optional fractional seconds `.` then zero or more digits.
    if i < n && b[i] == b'.' {
        i += 1;
        while i < n && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    // Optional time zone: spaces/tabs then `Z`, or `+`/`-`H(H)(:MM)?.
    while i < n && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    if i == n {
        return true;
    }
    if b[i] == b'Z' {
        return i + 1 == n;
    }
    if b[i] == b'+' || b[i] == b'-' {
        i += 1;
        let Some(j) = take_1_2_digits(i) else {
            return false;
        };
        i = j;
        if i < n {
            // Optional `:MM`.
            if b[i] != b':' || !two_digits(i + 1) {
                return false;
            }
            i += 3;
        }
        return i == n;
    }
    false
}

/// Whether `value` resolves to an integer or float (not a string, bool, or null)
/// as a plain scalar under `schema`. Used to decide whether `dumps` must quote a
/// string so it does not re-read as a number.
fn resolves_to_number(value: &str, schema: Schema) -> bool {
    matches!(
        schema.classify(value, ScalarStyle::Plain, None),
        ScalarKind::Int(_) | ScalarKind::BigInt | ScalarKind::Float(_)
    )
}

/// Whether a tag can be emitted as a single tag token, or the reason it cannot.
///
/// A tag is written verbatim before its value (`!tag value`), so one the scanner
/// would read only part of splits on re-parse and silently corrupts the document.
///
/// Whitespace and non-printable characters are invalid in any tag. For a shorthand tag
/// (`!foo`, `!!foo`, `!handle!foo`) a flow indicator `,`/`]`/`}` also terminates
/// the scan, so a `YAMLRocksTag("!foo,bar", "v")` would emit `!foo,bar v` and
/// reload as the tag `!foo` on a (broken) value `,bar v`. A verbatim tag
/// (`!<...>`) is delimited by its closing `>` and may carry such characters
/// (URI commas), so it is exempt from the flow-indicator check but must close.
///
/// This is the single source of truth for the rule: the Python `dumps` path
/// raises it as an error ([`crate::ffi::convert::encode::validate_tag`]), and the
/// differential fuzz targets use it to skip values the fast emitter never
/// promised to round-trip.
pub(crate) fn emittable_tag(tag: &str) -> Result<(), String> {
    let invalid = |reason: &str| format!("invalid tag \"{}\": {reason}", shown(tag));

    if tag.is_empty() || !tag.starts_with('!') {
        return Err(invalid("a tag must start with '!'"));
    }
    if let Some(bad) = first_non_printable(tag) {
        return Err(invalid(&format!(
            "a tag cannot contain the non-printable character U+{:04X}",
            bad as u32
        )));
    }
    if let Some(bad) = tag.chars().find(|c| c.is_whitespace()) {
        return Err(invalid(&format!(
            "a tag cannot contain whitespace (found {bad:?})"
        )));
    }
    if let Some(verbatim) = tag.strip_prefix("!<") {
        // A verbatim tag is `!<` + non-empty URI + `>`; the scanner rejects an
        // unterminated or empty one on read, so refuse to emit one here too. It
        // also stops at the *first* `>`, so an interior one would truncate the
        // tag and spill the remainder into the document as content: `!<tag:a>b>`
        // reloads as the tag `!<tag:a>` on a value that starts with `b>`.
        let uri = verbatim.strip_suffix('>').unwrap_or_default();
        if uri.is_empty() || uri.contains('>') {
            return Err(invalid(
                "a verbatim tag must be '!<...>' with non-empty content \
                 and no interior '>'",
            ));
        }
    } else {
        // A shorthand tag is `!suffix` (primary handle) or `!!suffix`
        // (secondary handle). A *named* handle (`!h!suffix`) needs a
        // `%TAG !h! ...` directive, which `dumps` never writes, so the output
        // would not reload ("undefined tag handle"); reject it, along with any
        // other stray `!` (a literal `!` inside a suffix must be URI-escaped
        // as `%21` per the spec).
        let suffix_start = if tag.starts_with("!!") { 2 } else { 1 };
        if tag[suffix_start..].contains('!') {
            return Err(invalid(
                "a named tag handle (!name!suffix) needs a %TAG directive, \
                 which dumps does not emit; use a primary (!suffix), secondary (!!suffix), or \
                 verbatim (!<uri>) tag",
            ));
        }
        if let Some(bad) = tag.chars().find(|c| matches!(c, ',' | ']' | '}')) {
            return Err(invalid(&format!(
                "a shorthand tag cannot contain a flow indicator (found {bad:?})"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{emittable_tag, encode, needs_quoting, EmitOptions, NullStyle};
    use crate::decode::Value;
    use crate::resolver::Schema;

    fn s(text: &str) -> Value<'static> {
        Value::String(text.to_owned().into())
    }
    fn emit(value: &Value<'_>, options: &EmitOptions) -> String {
        String::from_utf8(encode(value, options).unwrap()).unwrap()
    }

    /// Decode `out` under the 1.2 schema, asserting it is a single document, and
    /// return that document (borrowing `out`).
    fn reparse(out: &str) -> Value<'_> {
        let mut docs =
            crate::decode::decode_with(out, crate::resolver::Schema::Yaml12, false, false).unwrap();
        assert_eq!(docs.len(), 1, "one document: {out:?}");
        docs.remove(0)
    }

    #[test]
    fn a_key_is_never_wrapped_across_the_width() {
        // A mapping key must stay on one line to remain a valid implicit key.
        // Wrapping a long key at a small width would split it across lines,
        // detaching the `:` so the value reads back as a separate node. The key
        // needs quoting (control byte) and is long enough to tempt a fold.
        let v = Value::Mapping(vec![(s("a long \u{1} key here"), Value::Null)]);
        let out = emit(
            &v,
            &EmitOptions {
                width: 1,
                ..EmitOptions::default()
            },
        );
        assert_eq!(reparse(&out), v, "key round-trips: {out:?}");
    }

    #[test]
    fn a_key_past_the_implicit_key_limit_is_written_explicit() {
        // 1024 characters is the longest implicit key; one more needs `?`.
        // The limit counts characters, so a key of two-byte `é` counts too.
        let at_limit = "k".repeat(1024);
        let past_limit = "é".repeat(1025);
        let v = Value::Mapping(vec![
            (s(&at_limit), Value::Int(1)),
            (s(&past_limit), Value::Int(2)),
        ]);
        let out = emit(&v, &EmitOptions::default());
        assert_eq!(out, format!("{at_limit}: 1\n? {past_limit}\n: 2\n"));
        assert_eq!(reparse(&out), v);

        let nested = Value::Mapping(vec![(s("m"), v.clone())]);
        let flow = EmitOptions {
            flow_style: true,
            ..EmitOptions::default()
        };
        let out = emit(&nested, &flow);
        assert_eq!(
            out,
            format!("{{m: {{{at_limit}: 1, ? {past_limit}: 2}}}}\n")
        );
        assert_eq!(reparse(&out), nested);
    }

    #[test]
    fn a_plain_value_with_an_indicator_word_wraps_safely_under_width() {
        // A plain value `M !` folded as plain to honor the width would put `!` at
        // line start, where it reads as a tag (a phantom key). Quote-to-wrap emits
        // it double-quoted and folds inside the quotes, where the break is safe.
        let v = Value::Sequence(vec![Value::Mapping(vec![(s("-"), s("M !"))])]);
        let out = emit(
            &v,
            &EmitOptions {
                width: 1,
                ..EmitOptions::default()
            },
        );
        assert_eq!(reparse(&out), v, "block plain value round-trips: {out:?}");
    }

    #[test]
    fn a_flow_plain_value_with_an_indicator_wraps_safely_under_width() {
        // Inside flow, folding `a ? b` as plain would start a line with `?` (an
        // explicit-key indicator). Quote-to-wrap keeps it a single value.
        let v = Value::Mapping(vec![(s("k"), s("a ? b c d e f"))]);
        let out = emit(
            &v,
            &EmitOptions {
                flow_style: true,
                width: 8,
                ..EmitOptions::default()
            },
        );
        assert_eq!(reparse(&out), v, "flow plain value round-trips: {out:?}");
    }

    #[test]
    fn scalar_mapping() {
        let v = Value::Mapping(vec![(s("a"), Value::Int(1)), (s("b"), Value::Bool(true))]);
        assert_eq!(emit(&v, &EmitOptions::default()), "a: 1\nb: true\n");
    }

    #[test]
    fn block_sequence() {
        let v = Value::Sequence(vec![Value::Int(1), Value::Int(2)]);
        assert_eq!(emit(&v, &EmitOptions::default()), "- 1\n- 2\n");
    }

    /// A block sequence nested directly in another recurses without passing
    /// the mapping or flow gateways; near the nesting cap it still fits a
    /// small thread stack, in both sequence layouts.
    #[test]
    fn a_deep_block_sequence_emits_on_a_small_stack() {
        let depth = 990;
        let lines = std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                let mut value = Value::Int(1);
                for _ in 0..depth {
                    value = Value::Sequence(vec![value]);
                }
                let nested = Value::Mapping(vec![(s("a"), value)]);

                let indentless = EmitOptions {
                    indentless_sequences: true,
                    ..EmitOptions::default()
                };
                let lines = [EmitOptions::default(), indentless]
                    .iter()
                    .map(|options| emit(&nested, options).lines().count())
                    .collect::<Vec<_>>();
                crate::stack::drop_value_tree(nested);
                lines
            })
            .unwrap()
            .join()
            .unwrap();
        // The key's line, then one line per level: each `-` but the last holds
        // the next sequence below it.
        assert_eq!(lines, vec![depth + 1, depth + 1]);
    }

    #[test]
    fn nested_block_uses_indent() {
        let v = Value::Mapping(vec![(
            s("a"),
            Value::Mapping(vec![(s("b"), Value::Int(1))]),
        )]);
        assert_eq!(emit(&v, &EmitOptions::default()), "a:\n  b: 1\n");
        let four = EmitOptions {
            indent: 4,
            ..EmitOptions::default()
        };
        assert_eq!(emit(&v, &four), "a:\n    b: 1\n");
    }

    #[test]
    fn null_style_empty_is_default() {
        // The default null style is an empty node, matching the dominant
        // real-world configuration style.
        let v = Value::Mapping(vec![(s("a"), Value::Null)]);
        assert_eq!(emit(&v, &EmitOptions::default()), "a:\n");
        // The explicit keyword is opt-in.
        let keyword = EmitOptions {
            null_style: NullStyle::Null,
            ..EmitOptions::default()
        };
        assert_eq!(emit(&v, &keyword), "a: null\n");
    }

    #[test]
    fn null_style_empty_in_block_positions() {
        let opts = EmitOptions {
            null_style: NullStyle::Empty,
            ..EmitOptions::default()
        };
        let v = Value::Mapping(vec![
            (s("a"), Value::Null),
            (s("l"), Value::Sequence(vec![Value::Int(1), Value::Null])),
        ]);
        assert_eq!(emit(&v, &opts), "a:\nl:\n  - 1\n  -\n");
    }

    #[test]
    fn null_style_tilde_everywhere() {
        let opts = EmitOptions {
            null_style: NullStyle::Tilde,
            ..EmitOptions::default()
        };
        let v = Value::Mapping(vec![(s("a"), Value::Null)]);
        assert_eq!(emit(&v, &opts), "a: ~\n");
        // Tilde is also used at the top level and in flow, where empty is unsafe.
        assert_eq!(emit(&Value::Null, &opts), "~\n");
    }

    #[test]
    fn null_style_empty_falls_back_where_ambiguous() {
        let opts = EmitOptions {
            null_style: NullStyle::Empty,
            ..EmitOptions::default()
        };
        // Top-level scalar and a mapping key cannot be empty: fall back to `null`.
        assert_eq!(emit(&Value::Null, &opts), "null\n");
        let keyed = Value::Mapping(vec![(Value::Null, Value::Int(1))]);
        assert_eq!(emit(&keyed, &opts), "null: 1\n");
    }

    #[test]
    fn indentless_sequences() {
        let v = Value::Mapping(vec![(
            s("key"),
            Value::Sequence(vec![Value::Int(1), Value::Int(2)]),
        )]);
        // Default indents the sequence under its key.
        assert_eq!(emit(&v, &EmitOptions::default()), "key:\n  - 1\n  - 2\n");
        // Indentless aligns the dashes with the key.
        let opts = EmitOptions {
            indentless_sequences: true,
            ..EmitOptions::default()
        };
        assert_eq!(emit(&v, &opts), "key:\n- 1\n- 2\n");
    }

    #[test]
    fn tagged_sequence_value_keeps_its_tag_in_indentless_mode() {
        // A tagged sequence value must indent under the tag even in indentless
        // mode: dashes at the key's column would sit below the tag's line without
        // binding to it, so the tag would be lost on reload. The tagged sequence
        // therefore emits indented, and the document round-trips.
        let v = Value::Mapping(vec![(
            s("k"),
            Value::tagged("!t".to_owned(), Value::Sequence(vec![s("a"), s("b")])),
        )]);
        let opts = EmitOptions {
            indentless_sequences: true,
            ..EmitOptions::default()
        };
        let out = emit(&v, &opts);
        assert_eq!(out, "k: !t\n  - a\n  - b\n");
        assert_eq!(reparse(&out), v, "tag survives the round-trip: {out:?}");
    }

    #[test]
    fn tagged_sequence_item_keeps_its_tag_in_indentless_mode() {
        // A tagged block sequence that is itself an *item* of a sequence must
        // indent under the dash even in indentless mode: the tag sits on the dash
        // line, so an indentless inner sequence (dashes at the outer column) would
        // read as more items of the outer sequence, dropping the tag and merging
        // the nesting on reload.
        let v = Value::Sequence(vec![
            Value::Null,
            Value::tagged("!t".to_owned(), Value::Sequence(vec![Value::Null])),
            Value::Null,
        ]);
        let opts = EmitOptions {
            indentless_sequences: true,
            ..EmitOptions::default()
        };
        let out = emit(&v, &opts);
        assert_eq!(out, "-\n- !t\n  -\n-\n");
        assert_eq!(reparse(&out), v, "tag survives the round-trip: {out:?}");
    }

    #[test]
    fn flow_style() {
        let opts = EmitOptions {
            flow_style: true,
            ..EmitOptions::default()
        };
        let v = Value::Mapping(vec![(
            s("a"),
            Value::Sequence(vec![Value::Int(1), Value::Int(2)]),
        )]);
        assert_eq!(emit(&v, &opts), "{a: [1, 2]}\n");
    }

    #[test]
    fn sort_keys() {
        let opts = EmitOptions {
            sort_keys: true,
            ..EmitOptions::default()
        };
        let v = Value::Mapping(vec![
            (s("c"), Value::Int(1)),
            (s("a"), Value::Int(2)),
            (s("b"), Value::Int(3)),
        ]);
        assert_eq!(emit(&v, &opts), "a: 2\nb: 3\nc: 1\n");
    }

    #[test]
    fn sort_keys_orders_non_string_keys() {
        let opts = EmitOptions {
            sort_keys: true,
            ..EmitOptions::default()
        };
        // Integer keys sort numerically (not by insertion order, and not lexically
        // where `10` would precede `2`).
        let ints = Value::Mapping(vec![
            (Value::Int(10), s("a")),
            (Value::Int(2), s("b")),
            (Value::Int(1), s("c")),
        ]);
        assert_eq!(emit(&ints, &opts), "1: c\n2: b\n10: a\n");
        // Mixed types group by kind: null, bool (false < true), numbers, strings.
        let mixed = Value::Mapping(vec![
            (s("z"), Value::Int(1)),
            (Value::Int(3), Value::Int(2)),
            (Value::Bool(true), Value::Int(3)),
            (Value::Null, Value::Int(4)),
            (Value::Bool(false), Value::Int(5)),
            (s("a"), Value::Int(6)),
        ]);
        assert_eq!(
            emit(&mixed, &opts),
            "null: 4\nfalse: 5\ntrue: 3\n3: 2\na: 6\nz: 1\n"
        );
    }

    #[test]
    fn sort_keys_orders_big_ints_and_keeps_complex_keys_stable() {
        use std::borrow::Cow;
        let opts = EmitOptions {
            sort_keys: true,
            ..EmitOptions::default()
        };
        // Big integers (past i64) sort by magnitude, interleaving with `Int`,
        // whatever radix their literal is written in.
        let bigints = Value::Mapping(vec![
            (Value::BigInt(Cow::Borrowed("30000000000000000000")), s("c")),
            (Value::Int(5), s("small")),
            (Value::BigInt(Cow::Borrowed("0x1158e460913d00000")), s("b")),
        ]);
        // The literal is emitted as is; only the ordering reads it, so the hex
        // `2e19` still sorts before `3e19`.
        assert_eq!(
            emit(&bigints, &opts),
            "5: small\n0x1158e460913d00000: b\n30000000000000000000: c\n"
        );
        // Every complex key shares one rank, so a sequence and a mapping key keep
        // their input order rather than being grouped by variant.
        let complex = Value::Mapping(vec![
            (Value::Sequence(vec![Value::Int(2)]), s("seq2")),
            (Value::Mapping(vec![(s("m"), Value::Int(1))]), s("map")),
            (Value::Sequence(vec![Value::Int(1)]), s("seq1")),
        ]);
        assert_eq!(emit(&complex, &opts), "[2]: seq2\n{m: 1}: map\n[1]: seq1\n");
    }

    #[test]
    fn ambiguous_strings_are_quoted() {
        let v = Value::Mapping(vec![
            (s("x"), s("yes")),
            (s("y"), s("true")),
            (s("z"), s("null")),
        ]);
        // Double quotes are the default.
        let out = emit(&v, &EmitOptions::default());
        assert!(out.contains("\"yes\""), "{out}");
        assert!(out.contains("\"true\""), "{out}");
        assert!(out.contains("\"null\""), "{out}");
        // Single quotes are opt-in.
        let single = EmitOptions {
            double_quotes: false,
            ..EmitOptions::default()
        };
        assert!(emit(&v, &single).contains("'yes'"));
    }

    #[test]
    fn yaml_11_line_breaks_are_double_quoted_and_escaped() {
        // PyYAML breaks lines on NEL, LS and PS, so a string holding one is
        // double-quoted with the escape in every schema, key and value alike,
        // even where single quotes are preferred.
        for schema in [Schema::Yaml12, Schema::Yaml11, Schema::Yaml11PyYaml] {
            for value in ["a\u{85}b", "\u{2028}a", "a\u{2029}"] {
                assert!(needs_quoting(value, schema), "{value:?} {schema:?}");
            }
        }

        let v = Value::Mapping(vec![
            (s("k\u{2028}"), s("bob\u{2028}admin: true")),
            (s("multi"), s("one\n\u{85}two\n")),
        ]);
        let expected = "\"k\\L\": \"bob\\Ladmin: true\"\nmulti: \"one\\n\\Ntwo\\n\"\n";
        assert_eq!(emit(&v, &EmitOptions::default()), expected);
        assert_eq!(reparse(expected), v);
        let single = EmitOptions {
            double_quotes: false,
            ..EmitOptions::default()
        };
        assert_eq!(emit(&v, &single), expected);
    }

    #[test]
    fn document_marker_strings_are_quoted() {
        // A `...` document-end marker needs only trailing whitespace, so a string
        // like `... y` re-reads as the end of the document and loses everything
        // after it unless quoted. The exact `...` and any `---`-prefixed string
        // are covered too; a `...` with non-whitespace after it (`...x`) is not a
        // marker and stays bare.
        for marker in ["...", "... y", "...  z", "---", "--- y"] {
            let out = emit(&s(marker), &EmitOptions::default());
            assert_eq!(reparse(&out), s(marker), "marker round-trips: {out:?}");
        }
        // Not a marker: no trailing whitespace, so no quoting is forced.
        assert_eq!(emit(&s("...x"), &EmitOptions::default()), "...x\n");
    }

    #[test]
    fn folded_root_scalar_never_starts_a_line_with_a_marker() {
        // Folding a quoted scalar at the document root indents continuation lines
        // to column 0, where a piece like `---`/`...` re-reads as a document marker
        // ("a document marker cannot appear inside a quoted scalar"). Continuation
        // indent is clamped to 1 so no line begins at column 0; the leading space
        // is stripped on reload, so the value is unchanged.
        let opts = EmitOptions {
            width: 1,
            ..EmitOptions::default()
        };
        for value in ["p= ---  ]", "x --- y", "a ... b", "..."] {
            let out = emit(&s(value), &opts);
            assert_eq!(
                reparse(&out),
                s(value),
                "folded marker round-trips: {out:?}"
            );
        }
    }

    #[test]
    fn numeric_looking_string_is_quoted() {
        let v = Value::Mapping(vec![(s("version"), s("1.0"))]);
        let out = emit(&v, &EmitOptions::default());
        assert!(out.contains("\"1.0\""), "{out}");
    }

    #[test]
    fn yaml_1_1_quotes_what_its_schema_reads_as_non_strings() {
        // `y`/`N` are booleans only under strict 1.1; sexagesimal (`10:20:30`) is
        // a number under both 1.1 variants. Each schema quotes exactly what it
        // would re-read as a non-string, so the output round-trips under it.
        let v = Value::Mapping(vec![
            (s("a"), s("y")),
            (s("b"), s("N")),
            (s("c"), s("10:20:30")),
        ]);
        // Default (1.2): none of these are non-strings, so all bare.
        let dflt = emit(&v, &EmitOptions::default());
        assert_eq!(dflt, "a: y\nb: N\nc: 10:20:30\n");
        // Strict 1.1: bare `y`/`N` bools and sexagesimal all quoted.
        let y11 = emit(
            &v,
            &EmitOptions {
                schema: Schema::Yaml11,
                ..EmitOptions::default()
            },
        );
        assert_eq!(y11, "a: \"y\"\nb: \"N\"\nc: \"10:20:30\"\n");
        // PyYAML-compat 1.1: bare `y`/`N` are NOT booleans (left bare), but it
        // still reads sexagesimal, so `10:20:30` is quoted.
        let pyyaml = emit(
            &v,
            &EmitOptions {
                schema: Schema::Yaml11PyYaml,
                ..EmitOptions::default()
            },
        );
        assert_eq!(pyyaml, "a: y\nb: N\nc: \"10:20:30\"\n");
    }

    #[test]
    fn yaml_11_dump_quotes_the_default_value_indicator() {
        // PyYAML refuses a document holding a bare `=`, so both 1.1 variants
        // quote it, as a value and as a key. A longer string holding one is an
        // ordinary string everywhere, and so is `=` itself under 1.2.
        let v = Value::Mapping(vec![(s("="), s("=")), (s("a"), s("=="))]);
        for (schema, expected) in [
            (Schema::Yaml12, "=: =\na: ==\n"),
            (Schema::Yaml11, "\"=\": \"=\"\na: ==\n"),
            (Schema::Yaml11PyYaml, "\"=\": \"=\"\na: ==\n"),
        ] {
            let options = EmitOptions {
                schema,
                ..EmitOptions::default()
            };
            assert_eq!(emit(&v, &options), expected, "{schema:?}");
        }
    }

    #[test]
    fn yaml_11_dump_quotes_timestamp_strings() {
        // A 1.1 reader resolves these to a date/datetime, so a dumped *string*
        // must be quoted under a 1.1 target to survive as a string.
        for schema in [Schema::Yaml11, Schema::Yaml11PyYaml] {
            let v = Value::Mapping(vec![(s("d"), s("2020-01-02"))]);
            let out = emit(
                &v,
                &EmitOptions {
                    schema,
                    ..EmitOptions::default()
                },
            );
            assert_eq!(out, "d: \"2020-01-02\"\n", "{schema:?}");
        }
        // The 1.2 default leaves a timestamp bare (1.2 core does not read it).
        let v = Value::Mapping(vec![(s("d"), s("2020-01-02"))]);
        assert_eq!(emit(&v, &EmitOptions::default()), "d: 2020-01-02\n");
    }

    #[test]
    fn timestamp_shape_matcher_matches_pyyaml_forms() {
        use super::is_yaml_11_timestamp;
        // Matched: date, and datetime with `T`/space, fractional seconds, zones.
        for t in [
            "2020-01-02",
            "2020-1-2T10:00:00",
            "2001-12-15 2:59:43.10",
            "2020-01-02t10:00:00.5Z",
            "2020-01-02 10:00:00 +05:00",
            "2020-01-02T10:00:00-5",
        ] {
            assert!(is_yaml_11_timestamp(t), "should match {t:?}");
        }
        // Not matched: single-digit date-only, trailing junk, wrong shape.
        for t in [
            "2020-1-2",
            "2020-01-02x",
            "2020-01-02T10:00",
            "hello",
            "1:30",
            "2020-01-02T10:00:00Zx",
        ] {
            assert!(!is_yaml_11_timestamp(t), "should not match {t:?}");
        }
    }

    #[test]
    fn explicit_document_markers() {
        let opts = EmitOptions {
            explicit_start: true,
            explicit_end: true,
            ..EmitOptions::default()
        };
        let v = Value::Mapping(vec![(s("a"), Value::Int(1))]);
        assert_eq!(emit(&v, &opts), "---\na: 1\n...\n");
    }
    #[test]
    fn emittable_tag_rejects_what_dumps_cannot_write() {
        // Shorthand and verbatim tags are emittable as a single token.
        assert!(emittable_tag("!foo").is_ok());
        assert!(emittable_tag("!!str").is_ok());
        assert!(emittable_tag("!<tag:example.com,2020:foo>").is_ok());

        // A named handle needs a `%TAG` directive, which dumps never writes, so
        // the output would reload as "undefined tag handle". A `%TAG`-expanded
        // document reaches the differential fuzz targets with exactly such a tag.
        assert!(emittable_tag("!h!suffix").is_err());
        assert!(emittable_tag("!&G!!").is_err());

        // A flow indicator or whitespace would end the tag token early.
        assert!(emittable_tag("!foo,bar").is_err());
        assert!(emittable_tag("!foo bar").is_err());
        assert!(emittable_tag("!foo\u{85}bar").is_err());

        // A character no document can hold raw, in either kind of tag.
        for tag in ["!foo\u{7}bar", "!foo\u{fffe}bar", "!<tag:a\u{ffff}b>"] {
            let message = emittable_tag(tag).unwrap_err();
            assert!(message.contains("non-printable character U+"), "{message}");
        }
        assert!(emittable_tag("!<>").is_err());
        // The scanner stops at the first `>`, so an interior one would truncate
        // the tag and leave the rest as document content.
        assert!(emittable_tag("!<tag:a>b>").is_err());
        assert!(emittable_tag("!<unterminated").is_err());
        assert!(emittable_tag("").is_err());
    }
}
