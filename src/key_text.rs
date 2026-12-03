//! Mapping keys as short, readable text for diagnostics.
//!
//! A repeated key is named in the duplicate-key error and warning. A plain
//! string key is shown as written, but any other key needs rendering: a float,
//! a bool, or a whole collection used as a key. Both readers (the fast decoder
//! over a [`Value`] and the composer over a [`YamlNode`]) render through the
//! same [`KeyText`] writer, so the same key reads the same on either path.
//!
//! The text is compact YAML flow style: `1.0`, `true`, `null`, `[a, 1.0]`,
//! `{b: c}`, `!tag value`, `*alias`. A string nested in a collection or under a
//! tag is double-quoted when it would not read back as that string: when it is
//! empty, holds a flow indicator (`,[]{}`), or is quoted by `dumps` anyway (it
//! looks like a number, a bool, or null, or holds `: `, ` #`, a control
//! character, or edge whitespace). A bare string key is never quoted: that is
//! the long-standing message, and nothing around it can make it ambiguous.
//!
//! A key can be huge (a long string, or a collection nested as deep as the
//! depth cap allows), and a message only needs enough of it to find it again.
//! So the text stops at [`MAX_CHARS`] characters and ends in `...`, and the
//! walk stops descending the moment the text is full. Every collection level
//! writes at least one character before it descends, so the walk is never
//! deeper than that bound either, however deep the key is.

use crate::decode::{is_custom_tag, Value};
use crate::emit_util::{canonical_float, double_quoted_body};
use crate::encode::{has_flow_indicator, needs_quoting};
use crate::resolver::{ResolvedValue, Schema};
use crate::roundtrip::{YamlNode, YamlNodeKind};
use crate::scanner::ScalarStyle;

/// How many characters of a key a message shows before it cuts it off.
const MAX_CHARS: usize = 100;

/// A decoded mapping key as message text.
pub(crate) fn value_key_text(key: &Value<'_>) -> String {
    let mut text = KeyText::default();
    match key {
        Value::String(string) => text.push_bare_string(string),
        other => write_value(&mut text, other),
    }
    text.finish()
}

/// A composed mapping key as message text, its scalars resolved under
/// `schema` so it reads the way the fast decoder shows the same key.
pub(crate) fn node_key_text(key: &YamlNode, schema: Schema) -> String {
    let mut text = KeyText::default();
    match plain_string(key, schema) {
        Some(string) => text.push_bare_string(&string),
        None => write_node(&mut text, key, schema),
    }
    text.finish()
}

/// Key text under construction, capped at [`MAX_CHARS`] characters.
#[derive(Default)]
struct KeyText {
    text: String,
    /// Characters written so far (not bytes: a non-ASCII key gets the same
    /// room as an ASCII one).
    chars: usize,
    /// Whether something did not fit. Once set, every write is ignored.
    full: bool,
}

impl KeyText {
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
        if !needs_quoting(string, Schema::Yaml12) && !has_flow_indicator(string) {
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

    /// Append a custom tag ahead of the value it wraps. A tag that is not a
    /// local `!name` (a `%TAG` expansion or a verbatim URI) is shown verbatim.
    fn push_tag(&mut self, tag: &str) {
        if tag.starts_with('!') {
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

fn write_value(text: &mut KeyText, value: &Value<'_>) {
    match value {
        Value::Null => text.push("null"),
        Value::Bool(bool) => text.push(if *bool { "true" } else { "false" }),
        Value::Int(int) => text.push_int(*int),
        Value::BigInt(digits) => text.push(digits),
        Value::Float(float) => text.push_float(*float),
        Value::String(string) => text.push_nested_string(string),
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
        Value::Tagged(tag, inner) => crate::stack::guard(|| {
            text.push_tag(tag);
            if !text.full {
                write_value(text, inner);
            }
        }),
    }
}

fn write_node(text: &mut KeyText, node: &YamlNode, schema: Schema) {
    // A custom tag is part of the key, as the fast decoder keeps it around the
    // value; a core tag (`!!str`) only steers how the scalar resolves.
    if let Some(tag) = node.resolved_tag().filter(|tag| is_custom_tag(tag)) {
        text.push_tag(tag);
    }

    if let Some(resolved) = resolve_scalar(node, schema) {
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
        // The composer keeps an alias as the reference it is, so show that.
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
                write_node(text, item, schema);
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
                write_node(text, key, schema);
                text.push(": ");
                write_node(text, val, schema);
            }
            text.push("}");
        }),
    }
}

/// The string a composed key resolves to, when it is a bare string key: an
/// untagged scalar (or one under a core tag) that resolves as a string.
fn plain_string(node: &YamlNode, schema: Schema) -> Option<String> {
    if node.resolved_tag().is_some_and(is_custom_tag) {
        return None;
    }

    match resolve_scalar(node, schema)? {
        ResolvedValue::String(string) => Some(string),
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
    use crate::roundtrip::composer;

    /// The text the fast decoder's message shows for the first key of `input`.
    fn decoded(input: &str) -> String {
        let documents =
            crate::decode::decode_with(input, Schema::Yaml12, false, false).expect("valid YAML");
        let Value::Mapping(pairs) = &documents[0] else {
            panic!("not a mapping: {input:?}");
        };
        value_key_text(&pairs[0].0)
    }

    /// The text the composer's message shows for the first key of `input`.
    fn composed(input: &str) -> String {
        let nodes = composer::compose(input).expect("valid YAML");
        let YamlNodeKind::Mapping(pairs) = &nodes[0].kind else {
            panic!("not a mapping: {input:?}");
        };
        node_key_text(&pairs[0].0, Schema::Yaml12)
    }

    /// Both renderings of the first key of `input`, checked to agree.
    fn rendered(input: &str) -> String {
        let text = decoded(input);
        assert_eq!(composed(input), text, "{input:?}");
        text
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
    fn the_composer_shows_an_alias_as_written() {
        assert_eq!(composed("? &k [a]\n: x\n? *k\n: y\n").as_str(), "[a]");
        let nodes = composer::compose("? &k [a]\n: x\n? *k\n: y\n").expect("valid YAML");
        let YamlNodeKind::Mapping(pairs) = &nodes[0].kind else {
            panic!("{nodes:?}");
        };
        assert_eq!(node_key_text(&pairs[1].0, Schema::Yaml12), "*k");
    }

    #[test]
    fn a_long_key_is_cut_off() {
        let long = "x".repeat(10_000);
        let text = rendered(&format!("{long}: x\n"));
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
        let quoted = format!("[\"{}\"]: x\n", ", ".repeat(5_000));
        let text = rendered(&quoted);
        assert_eq!(text.chars().count(), MAX_CHARS + 3);
        assert!(text.starts_with("[\", , "), "{text}");
        assert!(text.ends_with("..."), "{text}");
    }

    #[test]
    fn a_wide_collection_stops_at_the_cap() {
        let items = vec!["item"; 10_000].join(", ");
        let text = rendered(&format!("[{items}]: x\n"));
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
                    assert_eq!(value_key_text(&pairs[0].0), expected);
                    assert_eq!(node_key_text(&node_pairs[0].0, Schema::Yaml12), expected);
                })
                .expect("spawn")
                .join()
                .expect("renders without overflowing");
        });
    }
}
