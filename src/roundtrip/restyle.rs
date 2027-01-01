//! The rules for giving a node of a round-trip document another tag or
//! another scalar style.
//!
//! A tag is part of the data: `!!str 5` is the string `"5"`, and `5` the
//! integer. So a new tag is taken when the node's text, written under it,
//! reads back as what the tag says, and the data the document holds follows
//! it, as a load of that text would. A style is only presentation: a new one
//! is taken when the node's text, written in it, reads back as the very same
//! value. Both are refused, with the reason, before anything changes.

use crate::display::shown;
use crate::include::ResolveTags;
use crate::key_text;
use crate::parser::{named_tag_handle, tag_directive_handle, TagHandles};
use crate::resolver::bigint;
use crate::resolver::timestamp::Timestamp;
use crate::resolver::{ResolvedValue, ScalarKind, Schema};
use crate::roundtrip::anchors::tag_written_under;
use crate::roundtrip::ast::{is_include_tag, NodeTag, SourcePlace, YamlNode, YamlNodeKind};
use crate::roundtrip::value::is_written_merge_key;
use crate::scanner::ScalarStyle;

/// The prefix of the tags of the YAML core schema, which `!!` stands for.
const CORE_PREFIX: &str = "tag:yaml.org,2002:";

/// The tag handles a file's `%TAG` directives, among `directives`, define.
pub(crate) fn tag_handles(directives: &[String]) -> TagHandles {
    directives
        .iter()
        .filter_map(|directive| tag_directive_handle(directive))
        .collect()
}

/// `tag` with a core tag spelled as its URI (`tag:yaml.org,2002:str`), which
/// YAML cannot write as a tag, spelled as one: its `!!str` shorthand, or
/// `!<tag:yaml.org,2002:str>` where the document, through `handles`, gives
/// `!!` a meaning of its own. Any other tag as it is.
pub(crate) fn core_uri_tag(tag: String, handles: &TagHandles) -> String {
    match tag.strip_prefix(CORE_PREFIX) {
        Some(suffix) if !handles.contains_key("!!") => format!("!!{suffix}"),
        Some(_) => format!("!<{tag}>"),
        None => tag,
    }
}

/// The tag of a value object as written into a document whose `%TAG`
/// directives define `handles`. Its `!!str` names the core tag, as it does
/// for `dumps`, so where the document gives `!!` a meaning of its own it is
/// written `!<tag:yaml.org,2002:str>`, as the URI is.
pub(crate) fn value_object_tag(tag: String, handles: &TagHandles) -> String {
    match tag.strip_prefix("!!") {
        Some(suffix) if handles.contains_key("!!") => format!("!<{CORE_PREFIX}{suffix}>"),
        _ => core_uri_tag(tag, handles),
    }
}

/// `tag` as the tag of a node in a document whose `%TAG` directives define
/// `handles`, resolved against them. A core tag spelled as its URI
/// (`tag:yaml.org,2002:str`), which YAML cannot write as a tag, becomes its
/// `!!str` shorthand, or `!<tag:yaml.org,2002:str>` where the document gives
/// `!!` a meaning of its own.
///
/// `Err` holds why `tag` cannot be written as one tag that reads back as
/// itself: the rules `dumps` writes a tag by, except that a named handle
/// (`!e!x`) is fine where the document defines it.
pub(crate) fn node_tag(tag: String, handles: &TagHandles) -> Result<NodeTag, String> {
    let tag = core_uri_tag(tag, handles);

    match named_tag_handle(&tag) {
        Some(handle) if handles.contains_key(handle) => {
            // The rest is a suffix, which the scanner reads as it reads the
            // one of the secondary handle. Not as a primary one: `!<` would
            // make the check one of a verbatim tag, where `,` passes.
            let suffix = &tag[handle.len()..];
            if suffix.contains('!') {
                return Err(format!(
                    "invalid tag \"{}\": a '!' in the suffix of a tag is written as '%21'",
                    shown(&tag)
                ));
            }
            let secondary = format!("!!{suffix}");
            crate::encode::emittable_tag(&secondary)
                .map_err(|message| message.replacen(&*shown(&secondary), &shown(&tag), 1))?;
        }
        Some(handle) => {
            return Err(format!(
                "invalid tag \"{}\": the document has no %TAG directive for the handle \
                 '{}'",
                shown(&tag),
                shown(handle)
            ));
        }
        None => crate::encode::emittable_tag(&tag)?,
    }
    Ok(NodeTag::resolving(tag, handles))
}

/// `tag`, read in one document, as a document whose `%TAG` directives define
/// `handles` writes it so that it names the same there. `None` where nothing
/// does, for a tag that cannot be written in full.
///
/// Written as it is where that still names it, else through a handle of that
/// document, else in full (`!<tag:example.com,2000:x>`).
pub(crate) fn tag_naming(tag: &NodeTag, handles: &TagHandles) -> Option<NodeTag> {
    let resolved = tag.resolved();
    let spelled = tag_written_under(tag, handles);
    if spelled.is_some() {
        return spelled;
    }

    // `!!str` is short for a URI, and names it in every document.
    let uri = match resolved.strip_prefix("!!") {
        Some(suffix) => format!("{CORE_PREFIX}{suffix}"),
        None => resolved.to_owned(),
    };
    // The brackets stay on an application tag that is written in full. It names
    // the same one, and a tag handler finds it by either.
    let writable = !uri.is_empty() && !uri.contains(['<', '>']);
    writable.then(|| NodeTag::resolving(format!("!<{uri}>"), handles))
}

/// Whether the tag `resolved` stands for what an option resolves, rather
/// than for a type: an include, a secret, or an environment variable, read
/// by `OPT_INCLUDES`, `OPT_SECRETS` or `OPT_ENV_VAR`.
pub(crate) fn is_resolved_by(resolved: &str, resolve_tags: ResolveTags) -> bool {
    (resolve_tags.includes && is_include_tag(Some(resolved)))
        || (resolve_tags.secrets && resolved == "!secret")
        || (resolve_tags.env_var && resolved == "!env_var")
}

/// Whether `resolved` is the merge key tag, which makes a key the `<<` that
/// merges a mapping in.
fn is_merge_tag(resolved: &str) -> bool {
    matches!(resolved, "!!merge" | "tag:yaml.org,2002:merge")
}

/// The kind of node a tag of the core schema is for. `None` for any other
/// tag, which can go on a node of every kind.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TagKind {
    Scalar,
    Mapping,
    Sequence,
}

/// The kind of node the core tag `resolved` names, if it is one of those.
fn tag_kind(resolved: &str) -> Option<TagKind> {
    let name = resolved
        .strip_prefix(CORE_PREFIX)
        .or_else(|| resolved.strip_prefix("!!"))?;
    match name {
        "null" | "bool" | "int" | "float" | "str" | "binary" | "timestamp" => Some(TagKind::Scalar),
        "map" | "set" => Some(TagKind::Mapping),
        "seq" | "omap" | "pairs" => Some(TagKind::Sequence),
        _ => None,
    }
}

/// Why a node whose being a merge key would change is not changed.
const MERGE_KEY_REFUSAL: &str = "an anchored '<<' that an alias can use as a mapping key would \
     change whether it merges a mapping in";

/// Whether `change` would make the anchored scalar or empty `node` a merge
/// key, or stop it being one: a plain `<<` is one, a quoted one or one under
/// another tag is not. Its own value stays `<<` either way, but an alias of it
/// used as a key (`*k : {a: 1}`) merges or not, so data elsewhere would
/// change. Without an anchor, nothing but the node itself can be a key, and
/// a key's tag and style are not changed.
fn changes_merge_key(node: &YamlNode, change: impl FnOnce(&mut YamlNode)) -> bool {
    if node.anchor().is_none()
        || !matches!(node.kind, YamlNodeKind::Scalar(..) | YamlNodeKind::Null)
    {
        return false;
    }

    let mut changed = node.clone();
    change(&mut changed);
    is_written_merge_key(node) != is_written_merge_key(&changed)
}

/// Why `node` cannot take the tag `tag`, or lose its tag for `None`, in a
/// document that reads under each of `schemas` and resolves the tags of
/// `resolve_tags`. `None` when it can.
///
/// The text of the node stays as it is, so the tag has to fit it: a core
/// type tag on a node of its kind, and on a scalar whose text reads as that
/// type (`!!int` on `abc` would only be the string `abc`). The merge key tag
/// and a tag an option resolves change what the node is, so they are neither
/// set nor taken away.
pub(crate) fn tag_refusal(
    node: &YamlNode,
    tag: Option<&NodeTag>,
    schemas: &[Schema],
    resolve_tags: ResolveTags,
) -> Option<String> {
    if changes_merge_key(node, |node| node.set_tag(tag.cloned())) {
        return Some(MERGE_KEY_REFUSAL.to_owned());
    }

    let old = node.resolved_tag();
    let new = tag.map(NodeTag::resolved);
    for resolved in [old, new].into_iter().flatten() {
        if is_merge_tag(resolved) {
            return Some(
                "the merge key tag (!!merge) makes a key the '<<' that merges a mapping in; \
                 it is neither set nor removed on a node"
                    .to_owned(),
            );
        }
        if is_resolved_by(resolved, resolve_tags) {
            return Some(format!(
                "'{resolved}' is resolved by the load options, so it decides what the node \
                 is; edit the directive's value instead"
            ));
        }
    }

    let (Some(tag), Some(resolved)) = (tag, new) else {
        return untagged_refusal(node, schemas);
    };
    let kind = match &node.kind {
        YamlNodeKind::Scalar(..) | YamlNodeKind::Null => TagKind::Scalar,
        YamlNodeKind::Mapping(_) => TagKind::Mapping,
        YamlNodeKind::Sequence(_) => TagKind::Sequence,
        YamlNodeKind::Alias(_) => return Some("an alias cannot carry a tag".to_owned()),
    };
    if let Some(wanted) = tag_kind(resolved) {
        if wanted != kind {
            let what = match kind {
                TagKind::Scalar => "a scalar",
                TagKind::Mapping => "a mapping",
                TagKind::Sequence => "a sequence",
            };
            return Some(format!("{} is not a tag for {what}", shown(tag.written())));
        }
    }

    let text = match &node.kind {
        YamlNodeKind::Scalar(text, style) => Some((text.as_str(), *style)),
        YamlNodeKind::Null => Some(("", ScalarStyle::Plain)),
        _ => None,
    };
    if let Some((text, style)) = text {
        for schema in schemas {
            if !reads_as_its_tag(schema.classify(text, style, Some(resolved)), resolved) {
                let text = shown(text);
                return Some(format!(
                    "the text \"{text}\" does not read as {}: it would only be the string \
                     \"{text}\"",
                    shown(tag.written())
                ));
            }
        }
    }
    None
}

/// Why the scalar `node` cannot lose its tag, or `None` when it can.
///
/// Without a tag a plain text reads as what its schema makes of it, and a
/// file written under another YAML version than the document reads it on its
/// own: `yes` is `True` under YAML 1.1 and the string `"yes"` under 1.2. Such
/// a text keeps its tag, unless the file wrote it without one: taking a tag
/// set since away again only goes back to what was loaded. That only holds
/// for the loaded node itself, in the style it was loaded in: a value
/// assigned in its place (serial set) keeps the record of the text it
/// replaced, which says nothing about its own.
fn untagged_refusal(node: &YamlNode, schemas: &[Schema]) -> Option<String> {
    let YamlNodeKind::Scalar(text, style) = &node.kind else {
        return None;
    };

    let loaded_untagged = node.serial() == 0
        && node.modified
        && node
            .source_place()
            .and_then(SourcePlace::text)
            .is_some_and(|loaded| loaded.tag.is_none() && loaded.style == Some(*style));
    if loaded_untagged {
        return None;
    }

    let [first, rest @ ..] = schemas else {
        return None;
    };
    let reading = Reading::of(text, *style, None, *first, false);
    if rest
        .iter()
        .all(|&schema| reading.same_as(&Reading::of(text, *style, None, schema, false)))
    {
        return None;
    }
    Some(format!(
        "without a tag, the text \"{}\" reads as another value in the file it is written in \
         than in the document, which reads under another YAML version",
        shown(text)
    ))
}

/// Whether `kind`, what a scalar reads as under the tag `resolved`, is the
/// type a core type tag names. Every other tag reads any text.
fn reads_as_its_tag(kind: ScalarKind, resolved: &str) -> bool {
    let name = resolved
        .strip_prefix(CORE_PREFIX)
        .or_else(|| resolved.strip_prefix("!!"));
    match name {
        Some("null") => matches!(kind, ScalarKind::Null),
        Some("bool") => matches!(kind, ScalarKind::Bool(_)),
        Some("int") => matches!(kind, ScalarKind::Int(_) | ScalarKind::BigInt),
        Some("float") => matches!(kind, ScalarKind::Float(_)),
        _ => true,
    }
}

/// How a document reads its scalars, and where the node is that a style is
/// asked for.
#[derive(Clone, Copy)]
pub(crate) struct StyleContext<'s> {
    /// The schemas the document reads the node under: its own, and the one
    /// of the file it is written in.
    pub schemas: &'s [Schema],
    /// Whether a plain timestamp reads as a `date` or `datetime`.
    pub resolve_timestamps: bool,
    /// Whether the node is inside a flow collection.
    pub in_flow: bool,
}

/// Why the scalar `node` (or empty value) cannot be written in `style`, or
/// `None` when it can.
///
/// The decision rule: the emitter writes the node's text in exactly that
/// style, where it is, and the written text reads back as the very value the
/// node reads as now. A style the emitter would leave for another one, like
/// single quotes for a text with a line break, is refused, as is one that
/// reads as something else, like `5` written plain where it is the string
/// `"5"`.
pub(crate) fn style_refusal(
    node: &YamlNode,
    style: ScalarStyle,
    context: StyleContext<'_>,
) -> Option<String> {
    let (text, written) = match &node.kind {
        YamlNodeKind::Scalar(text, written) => (text.as_str(), Some(*written)),
        YamlNodeKind::Null => ("", None),
        _ => return Some("only a scalar has a scalar style".to_owned()),
    };

    if let Some(reason) = unwritable_in(text, style, context.in_flow) {
        return Some(reason.to_owned());
    }
    if changes_merge_key(node, |node| {
        node.kind = YamlNodeKind::Scalar(text.to_owned(), style)
    }) {
        return Some(MERGE_KEY_REFUSAL.to_owned());
    }

    let tag = node.resolved_tag();
    for &schema in context.schemas {
        let now = match written {
            Some(written) => Reading::of(text, written, tag, schema, context.resolve_timestamps),
            None => Reading::of_empty(tag, schema),
        };
        let then = Reading::of(text, style, tag, schema, context.resolve_timestamps);
        if !now.same_as(&then) {
            return Some(format!("\"{}\" would read as another value", shown(text)));
        }
    }
    None
}

/// Why the scalar `node` cannot be written as an empty value, with no text
/// at all, or `None` when it can: its text is empty, and an empty value
/// reads as the same value, as `!!str` does and `''` does not.
pub(crate) fn empty_refusal(node: &YamlNode, context: StyleContext<'_>) -> Option<String> {
    let YamlNodeKind::Scalar(text, written) = &node.kind else {
        return None;
    };
    if !text.is_empty() {
        return Some(format!(
            "only an empty text can be left out, and this one is \"{}\"",
            shown(text)
        ));
    }

    let tag = node.resolved_tag();
    for &schema in context.schemas {
        let now = Reading::of(text, *written, tag, schema, context.resolve_timestamps);
        if !now.same_as(&Reading::of_empty(tag, schema)) {
            return Some("an empty value would read as another value".to_owned());
        }
    }
    None
}

/// Why the emitter would not write `text` in `style`, inside a flow
/// collection when `in_flow`, so that the scanner reads it back as that text
/// in that style. `None` when it would.
pub(crate) fn unwritable_in(text: &str, style: ScalarStyle, in_flow: bool) -> Option<&'static str> {
    if let Some(reason) = crate::ffi::style_lossiness(text, style) {
        return Some(reason);
    }

    match style {
        // The emitter quotes a plain text the scanner would read some other
        // way: next to a flow indicator, or opening a line as a directive or
        // a document marker would.
        ScalarStyle::Plain if in_flow && super::emit::plain_unsafe_in_flow(text) => {
            Some("it holds a flow indicator, which ends a plain scalar in a flow collection")
        }
        ScalarStyle::Plain if !super::emit::plain_reads_back(text, false, true) => {
            Some("it would read as an indicator, a directive or a document marker")
        }
        ScalarStyle::Literal | ScalarStyle::Folded if in_flow => {
            Some("a block scalar cannot be written inside a flow collection")
        }
        ScalarStyle::Literal | ScalarStyle::Folded
            if !crate::emit_util::block_scalar_capable(text) =>
        {
            Some("it holds a carriage return or a control character")
        }
        _ => None,
    }
}

/// Whether `new`, a value assigned in the place of `old`, is the very value
/// `old` reads as under `tag`, which a document can spell in more ways than
/// one: `0x1F` and `31`, or `"\x41"` and `"A"`. A string counts only over a
/// quoted one: over any other it is written as a changed one is.
///
/// Both are compared as they read, so `1`, `1.0` and `true` are three values,
/// and `-0.0` is not `0.0`. They have to agree under each of the schemas in
/// `context`: a file that reads `010` as another number on its own is written
/// a spelling it reads as the assigned one.
///
/// An empty value has no spelling to keep. A new value with a tag or a style
/// of its own says how it is written, and a value a directive resolved to is
/// written as that directive.
pub(crate) fn restates(
    old: &YamlNode,
    tag: Option<&str>,
    new: &YamlNode,
    context: StyleContext<'_>,
) -> bool {
    let YamlNodeKind::Scalar(old_text, old_style) = &old.kind else {
        return false;
    };
    if old.source().is_some() || new.tag().is_some() || new.style_chosen() {
        return false;
    }

    context.schemas.iter().all(|&schema| {
        let read = |text: &str, style, tag| {
            Reading::of(text, style, tag, schema, context.resolve_timestamps)
        };
        let assigned = match &new.kind {
            YamlNodeKind::Scalar(text, style) => read(text, *style, None),
            YamlNodeKind::Null => Reading::of_empty(None, schema),
            _ => return false,
        };
        let is_string = matches!(assigned, Reading::Value(ResolvedValue::String(_)));
        (!is_string || is_quoted(*old_style)) && read(old_text, *old_style, tag).same_as(&assigned)
    })
}

/// Write `new`, a scalar inside an assigned collection, with the text of
/// `old`, the scalar at its place in the collection that one replaces, when
/// it states the same value (see [`restates`]), and another string in the
/// quotes of `old`. Only the text and the quotes stay: the tag, the anchor
/// and the comments of `old` go with the collection it was in, so its text
/// has to read as that value with its tag and without.
///
/// `source` is `old` as the file has it, if that is known. A quoted scalar
/// takes its escapes and line breaks from there: its node holds the text they
/// stand for.
pub(crate) fn keep_text(
    old: &YamlNode,
    source: Option<&str>,
    new: &mut YamlNode,
    context: StyleContext<'_>,
) {
    // Without its tag, `!!str 0x1F` would read as `31`, which it never was.
    let was_the_value = restates(old, old.resolved_tag(), new, context);
    if was_the_value && restates(old, None, new, context) {
        new.kind = old.kind.clone();
        if let Some(source) = source.filter(|source| is_source_to_keep(source, old)) {
            new.set_raw(Some(source.to_owned()));
            new.copy_text_floor_of(old);
        }
        return;
    }

    let picks_its_own = new.tag().is_none() && !new.style_chosen();
    if let (true, YamlNodeKind::Scalar(old_text, old_style)) = (picks_its_own, &old.kind) {
        if old.source().is_none() && is_quoted(*old_style) {
            keep_quotes(old_text, *old_style, new, context);
        }
    }
}

/// Whether `source` is what the quoted scalar `node` was read from, and the
/// emitter could write it another way.
///
/// An edit can leave a node with the place of a text that is no longer its
/// own, so `source` is read again and has to give the same text.
fn is_source_to_keep(source: &str, node: &YamlNode) -> bool {
    let YamlNodeKind::Scalar(text, style) = &node.kind else {
        return false;
    };
    let quote = match style {
        ScalarStyle::SingleQuoted => '\'',
        ScalarStyle::DoubleQuoted => '"',
        _ => return false,
    };
    if !source.starts_with(quote) {
        return false;
    }

    // Most strings hold nothing to escape or fold, and are rebuilt as they are.
    let is_rebuilt_the_same = source.get(1..source.len() - 1) == Some(text.as_str())
        && text.bytes().all(|byte| matches!(byte, b' '..=b'~'));
    if is_rebuilt_the_same {
        return false;
    }

    // Without the memory to read it, the text is written anew, which is right
    // as well.
    crate::scanner::reread_quoted_scalar(source)
        .ok()
        .flatten()
        .is_some_and(|reread| reread == *text)
}

/// Whether `style` is one of the two quoted ones.
fn is_quoted(style: ScalarStyle) -> bool {
    matches!(style, ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted)
}

/// Give `node`, a string assigned in the place of the scalar `old_text`
/// written in `old_style`, the style of that one where it can be written so
/// (see [`keep_block_style`] and [`keep_quotes`]). A string over a plain
/// scalar keeps the style it was given.
pub(crate) fn keep_style(
    old_text: &str,
    old_style: ScalarStyle,
    node: &mut YamlNode,
    context: StyleContext<'_>,
) {
    if is_quoted(old_style) {
        keep_quotes(old_text, old_style, node, context);
    } else {
        keep_block_style(old_style, node, context);
    }
}

/// Give `node`, a string assigned in the place of the quoted scalar
/// `old_text`, the quotes of that one, `old_style`, where they can hold it.
///
/// A text over more lines that would be a block scalar stays one, unless the
/// old text held a line break too: its author chose to escape it.
fn keep_quotes(
    old_text: &str,
    old_style: ScalarStyle,
    node: &mut YamlNode,
    context: StyleContext<'_>,
) {
    let is_block = matches!(&node.kind, YamlNodeKind::Scalar(_, ScalarStyle::Literal));
    if is_block && !old_text.contains('\n') {
        return;
    }
    restyle(node, old_style, context);
}

/// Write the scalar `node` in `style`, if it reads back as the same value
/// that way (see [`style_refusal`]).
fn restyle(node: &mut YamlNode, wanted: ScalarStyle, context: StyleContext<'_>) {
    if style_refusal(node, wanted, context).is_some() {
        return;
    }
    if let YamlNodeKind::Scalar(_, style) = &mut node.kind {
        *style = wanted;
    }
}

/// Give `node`, a string assigned in the place of a block scalar written in
/// `old_style`, that block style where it can be written so: a literal one
/// stays literal, also for a text on one line. A folded one stays folded for
/// a text with no line break but at its end; a text over more lines becomes
/// literal, as folded would need a blank line between every two of them.
/// Where neither holds the text, it keeps the style it was given, and so
/// does an empty text, which a block scalar would write as a header over an
/// empty line.
fn keep_block_style(old_style: ScalarStyle, node: &mut YamlNode, context: StyleContext<'_>) {
    let YamlNodeKind::Scalar(text, _) = &node.kind else {
        return;
    };
    if text.is_empty() {
        return;
    }
    let wanted = match old_style {
        ScalarStyle::Literal => ScalarStyle::Literal,
        ScalarStyle::Folded if text.trim_end_matches('\n').contains('\n') => ScalarStyle::Literal,
        ScalarStyle::Folded => ScalarStyle::Folded,
        _ => return,
    };
    restyle(node, wanted, context);
}

/// The style a text takes for the style `auto`: the one it gets as a new
/// value, whatever style it has now (an assignment over a quoted or block
/// scalar keeps that, see [`keep_style`]). A literal block for a text over more
/// lines that `dumps` writes so, where a block scalar can stand; else plain
/// where `dumps` writes it plain, else in quotes, single ones where
/// the document prefers them (`double_quotes` off) and they can hold it.
/// `None` when no style holds it.
///
/// `write_schema` is the schema a new value there is quoted for. An untagged
/// string `dumps` quotes under it is quoted here too, also where a plain one
/// reads back as the same string: PyYAML refuses a bare `=`, for one.
pub(crate) fn auto_style(
    node: &YamlNode,
    double_quotes: bool,
    write_schema: Schema,
    context: StyleContext<'_>,
) -> Option<ScalarStyle> {
    // A text over more lines is written `|` where `dumps` writes it so, as a
    // new value of it is.
    let literal = match &node.kind {
        YamlNodeKind::Scalar(text, _) => crate::emit_util::use_literal_block(text),
        _ => false,
    };
    let mut candidates = Vec::with_capacity(4);
    if literal {
        candidates.push(ScalarStyle::Literal);
    }
    if !quoted_as_new_string(node, write_schema, context) {
        candidates.push(ScalarStyle::Plain);
    }
    if !double_quotes {
        candidates.push(ScalarStyle::SingleQuoted);
    }
    candidates.push(ScalarStyle::DoubleQuoted);
    candidates
        .into_iter()
        .find(|&style| style_refusal(node, style, context).is_none())
}

/// Whether `node` is a string that `dumps` quotes under `schema`. A tag settles
/// what a plain text reads as, so a tagged one is only quoted where a flow
/// collection asks for it. A scalar that double quotes would change, like a
/// plain `5`, is no string.
fn quoted_as_new_string(node: &YamlNode, schema: Schema, context: StyleContext<'_>) -> bool {
    let YamlNodeKind::Scalar(text, _) = &node.kind else {
        return false;
    };

    let untagged = node.resolved_tag().is_none();
    let quoted = (untagged && crate::encode::needs_quoting(text, schema))
        || (context.in_flow && crate::encode::needs_quoting_in_flow(text, schema));
    quoted && style_refusal(node, ScalarStyle::DoubleQuoted, context).is_none()
}

/// The value the scalar or empty `node` reads as in the document it is copied
/// from, which reads as `original` says, when it would read as another one
/// where `context` says it goes. `None` when it reads as the same there, and
/// for a date (see [`is_date_unread`]).
pub(crate) fn reads_otherwise(
    node: &YamlNode,
    original: key_text::Reading,
    context: StyleContext<'_>,
) -> Option<ResolvedValue> {
    let value = Reading::of_node(node, original.schema, original.resolve_timestamps)?;
    let alike = context.schemas.iter().all(|&schema| {
        Reading::of_node(node, schema, context.resolve_timestamps)
            .is_some_and(|there| there.same_as(&value))
    });
    match value {
        Reading::Value(value) if !alike => Some(value),
        _ => None,
    }
}

/// Whether the scalar `node` is a date in the document it is copied from, which
/// reads as `original` says, and a string where `context` says it goes.
pub(crate) fn is_date_unread(
    node: &YamlNode,
    original: key_text::Reading,
    context: StyleContext<'_>,
) -> bool {
    !context.resolve_timestamps
        && matches!(
            Reading::of_node(node, original.schema, original.resolve_timestamps),
            Some(Reading::Timestamp(_))
        )
}

/// Whether `copy` reads as the same value where `context` says it goes as
/// `node` does in its own document, which reads as `original` says.
pub(crate) fn reads_as_original(
    copy: &YamlNode,
    node: &YamlNode,
    original: key_text::Reading,
    context: StyleContext<'_>,
) -> bool {
    let Some(value) = Reading::of_node(node, original.schema, original.resolve_timestamps) else {
        return true;
    };
    context.schemas.iter().all(|&schema| {
        Reading::of_node(copy, schema, context.resolve_timestamps)
            .is_some_and(|there| there.same_as(&value))
    })
}

/// What a scalar reads as: a timestamp, where the document reads plain ones,
/// or a resolved value.
enum Reading {
    Timestamp(Timestamp),
    Value(ResolvedValue),
}

impl Reading {
    /// What `text`, written in `style` under `tag`, reads as.
    fn of(
        text: &str,
        style: ScalarStyle,
        tag: Option<&str>,
        schema: Schema,
        resolve_timestamps: bool,
    ) -> Self {
        if let Some(timestamp) =
            crate::roundtrip::read::plain_timestamp(text, style, tag, resolve_timestamps)
        {
            return Self::Timestamp(timestamp);
        }
        Self::Value(schema.resolve(text, style, tag))
    }

    /// What the scalar or empty `node` reads as. `None` for any other node.
    fn of_node(node: &YamlNode, schema: Schema, resolve_timestamps: bool) -> Option<Self> {
        let tag = node.resolved_tag();
        match &node.kind {
            YamlNodeKind::Scalar(text, style) => {
                Some(Self::of(text, *style, tag, schema, resolve_timestamps))
            }
            YamlNodeKind::Null => Some(Self::of_empty(tag, schema)),
            _ => None,
        }
    }

    /// What an empty value under `tag` reads as: the empty string, for a
    /// tag that types it, and nothing without one.
    fn of_empty(tag: Option<&str>, schema: Schema) -> Self {
        match tag {
            Some(tag) => Self::Value(schema.resolve("", ScalarStyle::Plain, Some(tag))),
            None => Self::Value(ResolvedValue::Null),
        }
    }

    /// Whether the two read as the same value. A float is compared by its
    /// bits, which tells `-0.0` from `0.0`, but one `nan` is any other: YAML
    /// has no sign for it, though `!!float -NaN` reads as a negative one. A
    /// big integer is compared by its value, as its literal keeps the base it
    /// was written in.
    fn same_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Timestamp(a), Self::Timestamp(b)) => a == b,
            (Self::Value(ResolvedValue::Float(a)), Self::Value(ResolvedValue::Float(b))) => {
                a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
            }
            (Self::Value(ResolvedValue::BigInt(a)), Self::Value(ResolvedValue::BigInt(b))) => {
                a == b || bigint::identity(a) == bigint::identity(b)
            }
            (Self::Value(a), Self::Value(b)) => a == b,
            _ => false,
        }
    }
}
