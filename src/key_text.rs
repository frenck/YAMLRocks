//! Mapping keys as short, readable text for diagnostics.
//!
//! A repeated key is named in the duplicate-key error and warning. A plain
//! string key is shown as written, but any other key needs rendering: a float,
//! a bool, or a whole collection used as a key. Both readers (the fast decoder
//! over a [`Value`] and the composer over a [`YamlNode`]) render through the
//! same [`KeyText`] writer, so the same key reads the same on either path.
//!
//! The text is compact YAML flow style: `1.0`, `true`, `null`, `[a, 1.0]`,
//! `{b: c}`, `!tag value`. An alias is shown as the value it stands for, as
//! the fast decoder sees it, so `*k` after `&k [a]` reads `[a]`. A string
//! nested in a collection or under a tag is double-quoted when it would not
//! read back as that string: when it is empty, holds a flow indicator
//! (`,[]{}`), or is quoted by `dumps` anyway (it looks like a number, a bool,
//! or null under the document's schema, or holds `: `, ` #`, a control
//! character, or edge whitespace). A bare string key is never quoted: that is
//! the long-standing message, and nothing around it can make it ambiguous.
//!
//! A key can be huge (a long string, or a collection nested as deep as the
//! depth cap allows), and a message only needs enough of it to find it again.
//! So the text stops at [`MAX_CHARS`] characters and ends in `...`, and the
//! walk stops descending the moment the text is full. Every collection level
//! writes at least one character before it descends, so the walk is never
//! deeper than that bound either, however deep the key is.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::decode::{is_custom_tag, Value};
use crate::emit_util::{canonical_float, double_quoted_body};
use crate::encode::{has_flow_indicator, needs_quoting};
use crate::resolver::timestamp::Timestamp;
use crate::resolver::{ResolvedValue, Schema};
use crate::roundtrip::anchors::AnchorIndex;
use crate::roundtrip::read::plain_timestamp;
use crate::roundtrip::{YamlNode, YamlNodeKind};
use crate::scanner::ScalarStyle;

/// How many characters of a key a message shows before it cuts it off.
pub(crate) const MAX_CHARS: usize = 100;

/// A decoded mapping key as message text, its strings quoted the way they
/// read back under `schema`.
pub(crate) fn value_key_text(key: &Value<'_>, reading: Reading) -> String {
    let mut text = KeyText::new(reading);
    match key.resolved() {
        Value::String(string) => text.push_bare_string(string),
        other => write_value(&mut text, other),
    }
    text.finish()
}

/// A composed mapping key as message text, its scalars resolved under
/// `schema` (and a plain timestamp read as one when `resolve_timestamps` is
/// set) so it reads the way the fast decoder shows the same key. An alias
/// `aliases` resolves is shown as the node it refers to; without them, or
/// when it does not resolve, it is shown as written (`*k`).
pub(crate) fn node_key_text(
    key: &YamlNode,
    schema: Schema,
    resolve_timestamps: bool,
    aliases: Option<Aliases<'_, '_>>,
) -> String {
    let reading = Reading {
        schema,
        resolve_timestamps,
    };

    let mut text = KeyText::new(reading);
    match aliases.and_then(|aliases| Some((aliases, aliases.index.target(key)?))) {
        Some((aliases, target)) => write_alias_target(&mut text, target, Place::Key, aliases),
        None => write_key(&mut text, key, aliases),
    }
    text.finish()
}

/// Where the aliases of a document lead, and the text of every target already
/// put into words. A key can repeat an alias any number of times, and every
/// repeat is a duplicate with a message of its own, while the target can be a
/// long scalar or a big collection. Resolving and quoting it runs over all of
/// it before the cap applies, so each target is written once and reused.
#[derive(Clone, Copy)]
pub(crate) struct Aliases<'index, 'tree> {
    pub(crate) index: &'index AnchorIndex<'tree>,
    pub(crate) written: &'index WrittenTargets,
}

/// The text of each alias target written so far, by the target, by where it
/// stood (a whole key reads bare, a nested one may need quotes), and by how
/// many characters came before it. The target is written in the room the key
/// has left, so the walk stays as shallow as the cap makes it. A repeated key
/// puts its alias at the same spot, so it finds the text all the same.
#[derive(Default)]
pub(crate) struct WrittenTargets(RefCell<HashMap<TargetSlot, Written>>);

/// A target, where it stood, and the characters written before it.
type TargetSlot = (*const YamlNode, Place, usize);

impl WrittenTargets {
    /// Forget every target, for the next document.
    pub(crate) fn clear(&mut self) {
        self.0.get_mut().clear();
    }
}

/// Where a node stands in a key, which decides how a string in it is written.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Place {
    /// The whole key: a string is written bare.
    Key,
    /// Inside a collection: a string is quoted when it would not read back.
    Nested,
}

/// A target's text, as far as it fits, and whether it was cut off there.
#[derive(Clone)]
struct Written {
    text: String,
    cut: bool,
}

#[cfg(test)]
thread_local! {
    /// How many alias targets this thread put into words, so a test can tell
    /// a target written once from one written again for every warning.
    static ALIAS_TARGETS_WRITTEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many alias targets this thread has put into words so far. A test reads
/// it before and after to count the writing a check did.
#[cfg(test)]
pub(crate) fn alias_targets_written() -> usize {
    ALIAS_TARGETS_WRITTEN.get()
}

/// Write `target`, the node an alias at `place` refers to, from the text kept
/// for it, or write it and keep the text.
fn write_alias_target(
    text: &mut KeyText,
    target: &YamlNode,
    place: Place,
    aliases: Aliases<'_, '_>,
) {
    if text.full {
        return;
    }

    let slot = (target as *const YamlNode, place, text.chars);
    let kept = aliases.written.0.borrow().get(&slot).cloned();

    let written = match kept {
        Some(written) => written,
        None => {
            #[cfg(test)]
            ALIAS_TARGETS_WRITTEN.set(ALIAS_TARGETS_WRITTEN.get() + 1);

            let mut own = KeyText::after(text);
            match place {
                Place::Key => write_key(&mut own, target, Some(aliases)),
                Place::Nested => write_node(&mut own, target, text.reading, Some(aliases)),
            }
            let written = Written {
                text: own.text,
                cut: own.full,
            };
            aliases.written.0.borrow_mut().insert(slot, written.clone());
            written
        }
    };

    text.push(&written.text);
    if written.cut {
        text.cut();
    }
}

/// Write a whole key: a string bare, anything else as a nested node would be.
fn write_key(text: &mut KeyText, key: &YamlNode, aliases: Option<Aliases<'_, '_>>) {
    match plain_string(key, text.reading) {
        Some(string) => text.push_bare_string(&string),
        None => write_node(text, key, text.reading, aliases),
    }
}

/// How a document's scalars read: the schema they resolve under, and whether
/// a plain timestamp is a date or datetime rather than a string.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Reading {
    pub(crate) schema: Schema,
    pub(crate) resolve_timestamps: bool,
}

/// Key text under construction, capped at [`MAX_CHARS`] characters.
struct KeyText {
    /// How a nested string must read back.
    reading: Reading,
    text: String,
    /// Characters written so far (not bytes: a non-ASCII key gets the same
    /// room as an ASCII one).
    chars: usize,
    /// Whether something did not fit. Once set, every write is ignored.
    full: bool,
}

impl KeyText {
    fn new(reading: Reading) -> Self {
        Self {
            reading,
            text: String::new(),
            chars: 0,
            full: false,
        }
    }

    /// An empty text with the room `text` has left, to write a part of it on
    /// its own: pushed onto `text`, it fits exactly.
    fn after(text: &KeyText) -> Self {
        Self {
            chars: text.chars,
            ..Self::new(text.reading)
        }
    }

    /// Append `piece`, or as much of it as still fits.
    fn push(&mut self, piece: &str) {
        if self.full {
            return;
        }

        // Look at most one character past the room left: enough to know
        // whether the piece fits, without scanning a huge one to its end.
        let room = MAX_CHARS - self.chars;
        match piece.char_indices().nth(room) {
            Some((cut, _)) => {
                self.text.push_str(&piece[..cut]);
                self.chars = MAX_CHARS;
                self.full = true;
            }
            None => {
                self.text.push_str(piece);
                self.chars += piece.chars().count();
            }
        }
    }

    /// Mark the text as cut off: what was written in its place did not fit.
    fn cut(&mut self) {
        self.full = true;
    }

    /// Append a whole key that is a string: as written, except that an empty
    /// one shows as `""`, or the message would name nothing at all.
    fn push_bare_string(&mut self, string: &str) {
        if string.is_empty() {
            self.push("\"\"");
        } else {
            self.push(string);
        }
    }

    /// Append a string nested in a collection or under a tag, quoted when it
    /// would not read back as that string (see the module docs).
    fn push_nested_string(&mut self, string: &str) {
        // A string that looks like a timestamp reads back as a date when the
        // document resolves timestamps, so it is quoted then too.
        let reads_as_timestamp =
            self.reading.resolve_timestamps && crate::resolver::timestamp::parse(string).is_some();
        if !needs_quoting(string, self.reading.schema)
            && !has_flow_indicator(string)
            && !reads_as_timestamp
        {
            self.push(string);
            return;
        }

        // Escape only the part that can still show: each character escapes to
        // at least one, so one past the cap is enough to overflow it.
        let shown = match string.char_indices().nth(MAX_CHARS + 1) {
            Some((cut, _)) => &string[..cut],
            None => string,
        };
        self.push("\"");
        self.push(&double_quoted_body(shown));
        self.push("\"");
    }

    /// Append a custom tag ahead of the value it wraps. Only a tag that reads
    /// back as written is shown as shorthand (see [`reads_as_shorthand`]);
    /// any other (a `%TAG` expansion, a verbatim URI) is shown verbatim.
    fn push_tag(&mut self, tag: &str) {
        // A tag written verbatim (`!<tag:example.com,2000:x>`) keeps its
        // wrapper once resolved, so it is shown as it stands.
        let verbatim = tag.starts_with("!<") && tag.ends_with('>');
        if verbatim || reads_as_shorthand(tag) {
            self.push(tag);
        } else {
            self.push("!<");
            self.push(tag);
            self.push(">");
        }
        self.push(" ");
    }

    fn push_float(&mut self, float: f64) {
        self.push(&canonical_float(float));
    }

    fn push_int(&mut self, int: i64) {
        self.push(itoa::Buffer::new().format(int));
    }

    /// The finished text, with `...` where it was cut off.
    fn finish(mut self) -> String {
        if self.full {
            self.text.push_str("...");
        }
        self.text
    }
}

/// Whether a resolved `tag` reads back as itself when written as shorthand:
/// a local `!name`. A further `!` would make it a named handle (`!e!x`), and a
/// flow indicator or whitespace would end it early, so a `%TAG` expansion like
/// `!foo,bar` needs the verbatim form.
fn reads_as_shorthand(tag: &str) -> bool {
    let Some(name) = tag.strip_prefix('!') else {
        return false;
    };

    !has_flow_indicator(name)
        && !name
            .chars()
            .any(|character| character == '!' || character.is_whitespace())
}

fn write_value(text: &mut KeyText, value: &Value<'_>) {
    match value {
        Value::Null => text.push("null"),
        Value::Bool(bool) => text.push(if *bool { "true" } else { "false" }),
        Value::Int(int) => text.push_int(*int),
        Value::BigInt(digits) => text.push(digits),
        Value::Float(float) => text.push_float(*float),
        Value::String(string) | Value::PlainTimestamp(string) => {
            text.push_nested_string(string);
        }
        Value::Timestamp(timestamp) => text.push(&timestamp.to_iso()),

        // The cap bounds the depth (see the module docs), and the guard keeps
        // even that off a nearly spent stack: a duplicate can sit at any depth.
        Value::Sequence(items) => crate::stack::guard(|| {
            text.push("[");
            for (index, item) in items.iter().enumerate() {
                if text.full {
                    return;
                }
                if index > 0 {
                    text.push(", ");
                }
                write_value(text, item);
            }
            text.push("]");
        }),
        Value::Mapping(pairs) => crate::stack::guard(|| {
            text.push("{");
            for (index, (key, val)) in pairs.iter().enumerate() {
                if text.full {
                    return;
                }
                if index > 0 {
                    text.push(", ");
                }
                write_value(text, key);
                text.push(": ");
                write_value(text, val);
            }
            text.push("}");
        }),
        // Only a custom tag is part of the key. Any other is the decoder's own
        // bookkeeping (the merge key's marker), which the composer never shows.
        Value::Tagged(tag, inner) => crate::stack::guard(|| {
            if is_custom_tag(tag) {
                text.push_tag(tag);
            }
            if !text.full {
                write_value(text, inner);
            }
        }),
        // An alias shows as the node it names, as the composer shows it.
        Value::Shared(shared) => write_value(text, shared.value()),
    }
}

fn write_node(
    text: &mut KeyText,
    node: &YamlNode,
    reading: Reading,
    aliases: Option<Aliases<'_, '_>>,
) {
    if let Some(aliases) = aliases {
        if let Some(target) = aliases.index.target(node) {
            write_alias_target(text, target, Place::Nested, aliases);
            return;
        }
    }

    // A custom tag is part of the key, as the fast decoder keeps it around the
    // value; a core tag (`!!str`) only steers how the scalar resolves.
    if let Some(tag) = node.resolved_tag().filter(|tag| is_custom_tag(tag)) {
        text.push_tag(tag);
    }

    // Shown as the fast decoder shows the date or datetime it reads.
    if let Some(timestamp) = timestamp(node, reading) {
        text.push(&timestamp.to_iso());
        return;
    }

    if let Some(resolved) = resolve_scalar(node, reading.schema) {
        match resolved {
            ResolvedValue::Null => text.push("null"),
            ResolvedValue::Bool(bool) => text.push(if bool { "true" } else { "false" }),
            ResolvedValue::Int(int) => text.push_int(int),
            ResolvedValue::BigInt(digits) => text.push(&digits),
            ResolvedValue::Float(float) => text.push_float(float),
            ResolvedValue::String(string) => text.push_nested_string(&string),
        }
        return;
    }

    match &node.kind {
        // Resolved and written above.
        YamlNodeKind::Scalar(..) | YamlNodeKind::Null => {}
        // An alias that does not resolve has nothing to stand for, so it is
        // shown as written.
        YamlNodeKind::Alias(name) => {
            text.push("*");
            text.push(name);
        }

        // Bounded by the cap and guarded, as for a decoded value.
        YamlNodeKind::Sequence(items) => crate::stack::guard(|| {
            text.push("[");
            for (index, item) in items.iter().enumerate() {
                if text.full {
                    return;
                }
                if index > 0 {
                    text.push(", ");
                }
                write_node(text, item, reading, aliases);
            }
            text.push("]");
        }),
        YamlNodeKind::Mapping(pairs) => crate::stack::guard(|| {
            text.push("{");
            for (index, (key, val)) in pairs.iter().enumerate() {
                if text.full {
                    return;
                }
                if index > 0 {
                    text.push(", ");
                }
                write_node(text, key, reading, aliases);
                text.push(": ");
                write_node(text, val, reading, aliases);
            }
            text.push("}");
        }),
    }
}

/// The string a composed key resolves to, when it is a bare string key: an
/// untagged scalar (or one under a core tag) that resolves as a string, and
/// is not read as a timestamp.
fn plain_string(node: &YamlNode, reading: Reading) -> Option<String> {
    if node.resolved_tag().is_some_and(is_custom_tag) || timestamp(node, reading).is_some() {
        return None;
    }

    match resolve_scalar(node, reading.schema)? {
        ResolvedValue::String(string) => Some(string),
        _ => None,
    }
}

/// The date or datetime a plain, untagged scalar reads as, the way the value
/// conversion reads it.
fn timestamp(node: &YamlNode, reading: Reading) -> Option<Timestamp> {
    match &node.kind {
        YamlNodeKind::Scalar(source, style) => plain_timestamp(
            source,
            *style,
            node.resolved_tag(),
            reading.resolve_timestamps,
        ),
        _ => None,
    }
}

/// What a scalar or empty node resolves to under `schema`, or `None` for a
/// collection or an alias. An empty node is null unless a tag says otherwise
/// (`? !!str` is the empty string), the way the value conversion reads it.
fn resolve_scalar(node: &YamlNode, schema: Schema) -> Option<ResolvedValue> {
    match &node.kind {
        YamlNodeKind::Scalar(source, style) => {
            Some(schema.resolve(source, *style, node.resolved_tag()))
        }
        YamlNodeKind::Null => Some(match node.resolved_tag() {
            Some(tag) => schema.resolve("", ScalarStyle::Plain, Some(tag)),
            None => ResolvedValue::Null,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::WarnOptions;
    use crate::parser::ParseOptions;
    use crate::roundtrip::composer;

    /// The default reading: YAML 1.2, timestamps left as strings.
    const YAML_12: Reading = Reading {
        schema: Schema::Yaml12,
        resolve_timestamps: false,
    };

    /// The text the fast decoder's message shows for the first key of
    /// `input`, read the way `reading` says.
    fn decoded_with(input: &str, reading: Reading) -> String {
        let (documents, _) = crate::decode::decode_collecting(
            input,
            reading.schema,
            false,
            false,
            reading.resolve_timestamps,
            false,
            WarnOptions::default(),
            crate::decode::HandledTags::None,
        )
        .expect("valid YAML");
        let Value::Mapping(pairs) = &documents[0] else {
            panic!("not a mapping: {input:?}");
        };
        value_key_text(&pairs[0].0, reading)
    }

    /// The text the composer's message shows for the first key of `input`,
    /// read the way `reading` says.
    fn composed_with(input: &str, reading: Reading) -> String {
        let nodes = composer::compose_with(input, ParseOptions::for_schema(reading.schema))
            .expect("valid YAML");
        let YamlNodeKind::Mapping(pairs) = &nodes[0].kind else {
            panic!("not a mapping: {input:?}");
        };
        let index = AnchorIndex::build(&nodes);
        let written = WrittenTargets::default();
        node_key_text(
            &pairs[0].0,
            reading.schema,
            reading.resolve_timestamps,
            Some(Aliases {
                index: &index,
                written: &written,
            }),
        )
    }

    /// Both renderings of the first key of `input`, checked to agree.
    fn rendered_with(input: &str, reading: Reading) -> String {
        let text = decoded_with(input, reading);
        assert_eq!(composed_with(input, reading), text, "{input:?}");
        text
    }

    fn rendered(input: &str) -> String {
        rendered_with(input, YAML_12)
    }

    #[test]
    fn scalars_read_as_yaml() {
        assert_eq!(rendered("a: x\n"), "a");
        assert_eq!(rendered("1: x\n"), "1");
        assert_eq!(rendered("0x10: x\n"), "16");
        assert_eq!(rendered("true: x\n"), "true");
        assert_eq!(rendered("~: x\n"), "null");
        assert_eq!(rendered("? \n: x\n"), "null");
        assert_eq!(
            rendered("99999999999999999999: x\n"),
            "99999999999999999999"
        );
    }

    #[test]
    fn floats_read_the_way_dumps_writes_them() {
        assert_eq!(rendered("1.0: x\n"), "1.0");
        assert_eq!(rendered("1.50: x\n"), "1.5");
        assert_eq!(rendered("1e20: x\n"), "1.0e+20");
        assert_eq!(rendered(".inf: x\n"), ".inf");
        assert_eq!(rendered("-.inf: x\n"), "-.inf");
        assert_eq!(rendered(".nan: x\n"), ".nan");
    }

    #[test]
    fn a_bare_string_key_is_never_quoted() {
        assert_eq!(rendered("'1': x\n"), "1");
        assert_eq!(rendered("'a, b': x\n"), "a, b");
        assert_eq!(rendered("\"a: b\": x\n"), "a: b");
    }

    #[test]
    fn an_empty_key_still_names_something() {
        // An empty string key shows as `""`; an empty node is null unless a
        // tag makes it a string, on both paths.
        assert_eq!(rendered("'': x\n"), "\"\"");
        assert_eq!(rendered("? !!str\n: x\n"), "\"\"");
        assert_eq!(rendered("!!str : x\n"), "\"\"");
        assert_eq!(rendered("? !!null\n: x\n"), "null");
        assert_eq!(rendered("? !t\n: x\n"), "!t \"\"");
        assert_eq!(rendered("[!!str , ~]: x\n"), "[\"\", null]");
    }

    #[test]
    fn collections_read_as_flow_yaml() {
        assert_eq!(rendered("[]: x\n"), "[]");
        assert_eq!(rendered("{}: x\n"), "{}");
        assert_eq!(rendered("[a, 1.0, true]: x\n"), "[a, 1.0, true]");
        assert_eq!(rendered("{b: c}: x\n"), "{b: c}");
        assert_eq!(
            rendered("? [a, {b: [c, {d: e}]}, []]\n: x\n"),
            "[a, {b: [c, {d: e}]}, []]"
        );
        assert_eq!(rendered("? - a\n  - b: 1\n: x\n"), "[a, {b: 1}]");
    }

    #[test]
    fn a_nested_string_is_quoted_when_it_would_misread() {
        assert_eq!(rendered("['1', 1]: x\n"), "[\"1\", 1]");
        assert_eq!(
            rendered("['', 'true', null]: x\n"),
            "[\"\", \"true\", null]"
        );
        assert_eq!(rendered("['a, b', 'c]']: x\n"), "[\"a, b\", \"c]\"]");
        assert_eq!(
            rendered("{'a: b': ' x\"y'}: x\n"),
            "{\"a: b\": \" x\\\"y\"}"
        );

        // A quote or backslash inside a string is ordinary plain content.
        assert_eq!(rendered("['x\"y\\z']: x\n"), "[x\"y\\z]");
        assert_eq!(rendered("[\"line\\nbreak\"]: x\n"), "[\"line\\nbreak\"]");
        assert_eq!(rendered("[a:b, c#d]: x\n"), "[a:b, c#d]");
    }

    #[test]
    fn a_custom_tag_is_shown_with_its_value() {
        assert_eq!(rendered("!t a: x\n"), "!t a");
        assert_eq!(rendered("!t 1: x\n"), "!t \"1\"");
        assert_eq!(rendered("? !t [a]\n: x\n"), "!t [a]");
        assert_eq!(rendered("[!t a, !!str 1]: x\n"), "[!t a, \"1\"]");
        assert_eq!(rendered("!!str 1: x\n"), "1");
        assert_eq!(
            rendered("%TAG !e! tag:example.com,2000:\n---\n!e!t a: x\n"),
            "!<tag:example.com,2000:t> a"
        );
    }

    #[test]
    fn a_nested_string_is_quoted_by_the_documents_schema() {
        // A bare `y` is a bool under YAML 1.1, so the string needs quotes
        // there, and only there.
        let yaml_11 = Reading {
            schema: Schema::Yaml11,
            resolve_timestamps: false,
        };
        assert_eq!(rendered_with("['y']: x\n", yaml_11), "[\"y\"]");
        assert_eq!(rendered_with("['y']: x\n", YAML_12), "[y]");

        // A bare key stays bare, whatever the schema.
        assert_eq!(rendered_with("'y': x\n", yaml_11), "y");
    }

    #[test]
    fn a_tag_is_shorthand_only_when_it_reads_back() {
        // `!foo,bar` would end at the comma, so it is shown verbatim.
        assert_eq!(
            rendered("%TAG !e! !foo,\n---\n!e!bar a: x\n"),
            "!<!foo,bar> a"
        );
        assert_eq!(
            rendered("%TAG !e! !foo!\n---\n!e!bar a: x\n"),
            "!<!foo!bar> a"
        );
        assert_eq!(rendered("%TAG !e! !foo\n---\n!e!bar a: x\n"), "!foobar a");
        assert_eq!(rendered("!t a: x\n"), "!t a");

        // A tag already written verbatim is shown once, not wrapped again.
        assert_eq!(
            rendered("!<tag:example.com,2000:x> a: x\n"),
            "!<tag:example.com,2000:x> a"
        );
        assert_eq!(rendered("!<!a,b> a: x\n"), "!<!a,b> a");
    }

    #[test]
    fn a_nested_merge_key_shows_no_internal_tag() {
        assert_eq!(rendered("? [<<]\n: x\n"), "[\"<<\"]");
        assert_eq!(rendered("? {<<: a}\n: x\n"), "{\"<<\": a}");
    }

    #[test]
    fn a_timestamp_key_reads_as_the_instant_it_resolves_to() {
        let timestamps = Reading {
            schema: Schema::Yaml12,
            resolve_timestamps: true,
        };
        for input in [
            "2001-12-15 02:59:43Z: x\n",
            "2001-12-15T02:59:43+00:00: x\n",
        ] {
            assert_eq!(
                rendered_with(input, timestamps),
                "2001-12-15T02:59:43+00:00"
            );
        }
        assert_eq!(
            rendered_with("[2001-12-15]: x\n", timestamps),
            "[2001-12-15]"
        );

        // A quoted one is a string, and so is any one with timestamps off.
        // Nested in a collection it stays quoted while timestamps resolve, or
        // it would read back as the date it only looks like.
        assert_eq!(
            rendered_with("'2001-12-15 02:59:43Z': x\n", timestamps),
            "2001-12-15 02:59:43Z"
        );
        assert_eq!(
            rendered_with("['2001-12-15']: x\n", timestamps),
            "[\"2001-12-15\"]"
        );
        assert_eq!(rendered("['2001-12-15']: x\n"), "[2001-12-15]");
        assert_eq!(
            rendered("2001-12-15 02:59:43Z: x\n"),
            "2001-12-15 02:59:43Z"
        );
        assert_eq!(
            rendered("[2001-12-15 02:59:43Z]: x\n"),
            "[2001-12-15 02:59:43Z]"
        );
    }

    /// The text both paths show for the last key of `input`.
    fn last_key_rendered(input: &str) -> String {
        let (documents, _) = crate::decode::decode_collecting(
            input,
            Schema::Yaml12,
            false,
            false,
            false,
            false,
            WarnOptions::default(),
            crate::decode::HandledTags::None,
        )
        .expect("valid YAML");
        let Value::Mapping(pairs) = &documents[0] else {
            panic!("not a mapping: {input:?}");
        };
        let decoded = value_key_text(&pairs[pairs.len() - 1].0, YAML_12);

        let nodes = composer::compose(input).expect("valid YAML");
        let YamlNodeKind::Mapping(node_pairs) = &nodes[0].kind else {
            panic!("not a mapping: {input:?}");
        };
        let index = AnchorIndex::build(&nodes);
        let written = WrittenTargets::default();
        let composed = node_key_text(
            &node_pairs[node_pairs.len() - 1].0,
            Schema::Yaml12,
            false,
            Some(Aliases {
                index: &index,
                written: &written,
            }),
        );
        assert_eq!(composed, decoded, "{input:?}");
        composed
    }

    #[test]
    fn an_alias_shows_the_value_it_stands_for() {
        assert_eq!(last_key_rendered("? &k [a]\n: x\n? *k\n: y\n"), "[a]");
        assert_eq!(last_key_rendered("? &k {a: 1}\n: x\n? *k\n: y\n"), "{a: 1}");
        assert_eq!(last_key_rendered("&k a: x\n*k : y\n"), "a");
        assert_eq!(last_key_rendered("&k '': x\n*k : y\n"), "\"\"");
        assert_eq!(
            last_key_rendered("&k a: x\n? [*k, '1']\n: y\n"),
            "[a, \"1\"]"
        );
        // The nearest definition before the alias is the one it names.
        assert_eq!(last_key_rendered("&k a: x\n&k b: y\n*k : z\n"), "b");
    }

    #[test]
    fn an_alias_without_anchors_shows_as_written() {
        let nodes = composer::compose("? &k [a]\n: x\n? *k\n: y\n").expect("valid YAML");
        let YamlNodeKind::Mapping(pairs) = &nodes[0].kind else {
            panic!("{nodes:?}");
        };
        assert_eq!(
            node_key_text(&pairs[1].0, Schema::Yaml12, false, None),
            "*k"
        );
    }

    #[test]
    fn a_long_key_is_cut_off() {
        // Longer than an implicit key may be, so written as an explicit one.
        let long = "x".repeat(10_000);
        let text = rendered(&format!("? {long}\n: x\n"));
        assert_eq!(text, format!("{}...", "x".repeat(MAX_CHARS)));

        // A key of exactly the cap is shown whole.
        let exact = "y".repeat(MAX_CHARS);
        assert_eq!(rendered(&format!("{exact}: x\n")), exact);

        // The cap counts characters, and never splits one.
        let wide = "é".repeat(MAX_CHARS + 5);
        assert_eq!(
            rendered(&format!("{wide}: x\n")),
            format!("{}...", "é".repeat(MAX_CHARS))
        );

        // A quoted string escapes only what can still show.
        let quoted = format!("? [\"{}\"]\n: x\n", ", ".repeat(5_000));
        let text = rendered(&quoted);
        assert_eq!(text.chars().count(), MAX_CHARS + 3);
        assert!(text.starts_with("[\", , "), "{text}");
        assert!(text.ends_with("..."), "{text}");
    }

    #[test]
    fn a_wide_collection_stops_at_the_cap() {
        let items = vec!["item"; 10_000].join(", ");
        let text = rendered(&format!("? [{items}]\n: x\n"));
        assert_eq!(text.chars().count(), MAX_CHARS + 3);
        assert!(text.starts_with("[item, item, "), "{text}");
        assert!(text.ends_with("..."), "{text}");
    }

    /// A key nested `depth` levels deep, as a flow sequence.
    fn deep_key(depth: usize) -> String {
        format!("? {}a{}\n: x\n", "[".repeat(depth), "]".repeat(depth))
    }

    #[test]
    fn a_deep_key_is_cut_off_at_the_cap() {
        let text = rendered(&deep_key(990));
        assert_eq!(text, format!("{}...", "[".repeat(MAX_CHARS)));

        // A shallow one is shown whole.
        assert_eq!(rendered(&deep_key(3)), "[[[a]]]");
    }

    #[test]
    fn a_deep_key_renders_on_a_small_stack() {
        // musl's default thread stack. A walk that recursed the whole key, as
        // the derived `Debug` did, would overflow it.
        let input = deep_key(990);
        let documents =
            crate::decode::decode_with(&input, Schema::Yaml12, false, false).expect("valid YAML");
        let nodes = composer::compose(&input).expect("valid YAML");

        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(128 * 1024)
                .spawn_scoped(scope, || {
                    let Value::Mapping(pairs) = &documents[0] else {
                        panic!("not a mapping");
                    };
                    let YamlNodeKind::Mapping(node_pairs) = &nodes[0].kind else {
                        panic!("not a mapping");
                    };
                    let expected = format!("{}...", "[".repeat(MAX_CHARS));
                    assert_eq!(value_key_text(&pairs[0].0, YAML_12), expected);
                    assert_eq!(
                        node_key_text(&node_pairs[0].0, Schema::Yaml12, false, None),
                        expected
                    );
                })
                .expect("spawn")
                .join()
                .expect("renders without overflowing");
        });
    }
}
