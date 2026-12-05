//! Tag handles: what a `%TAG` directive defines, and how a tag written with a
//! handle expands against them.
//!
//! The parser reads the directives and checks that every named handle a tag
//! uses is defined ([`super::rules::check_tag_handle`]). It hands a tag out as
//! written, with the document's handles on its `DocumentStart`; expanding the
//! tag ([`expand_tag`]) is up to the reader, which every reader does the same
//! way through this one function.

use std::collections::HashMap;

/// The `%TAG` handles one document defines (`!`, `!!` or `!name!`), each to
/// the prefix it expands to. A handle is in scope for that document only.
pub(crate) type TagHandles = HashMap<String, String>;

/// Extract the (handle, prefix) a `%TAG` directive defines, if the text is a
/// well-formed `%TAG` directive. Returns `None` for any other directive.
pub(crate) fn tag_directive_handle(text: &str) -> Option<(String, String)> {
    let mut parts = text.split_whitespace();
    if parts.next() != Some("TAG") {
        return None;
    }
    let handle = parts.next()?;
    let prefix = parts.next()?;
    // A tag handle is `!`, `!!`, or `!name!`: it starts and ends with `!`.
    if handle.starts_with('!') && handle.ends_with('!') {
        Some((handle.to_owned(), prefix.to_owned()))
    } else {
        None
    }
}

/// The named handle a node tag uses (`!name!suffix` -> `!name!`), if any. The
/// default primary (`!`) and secondary (`!!`) handles and verbatim tags
/// (`!<...>`) are always resolvable and return `None`.
pub(crate) fn named_tag_handle(tag: &str) -> Option<&str> {
    let rest = tag.strip_prefix('!')?;
    // `!!...` is the secondary handle; `!<...>` is verbatim; neither is a named
    // handle needing a `%TAG` definition.
    if rest.starts_with('!') || rest.starts_with('<') {
        return None;
    }
    // A named handle has a closing `!` before the suffix (`!name!suffix`).
    let end = rest.find('!')?;
    Some(&tag[..end + 2])
}

/// Expand a tag as written against its document's `%TAG` handles, giving the
/// tag it names. This is the one rule every reader resolves a tag by.
///
/// The secondary handle `!!` expands to `tag:yaml.org,2002:` unless a
/// directive redefines it, so `!!int` is the core int tag normally but an
/// application tag under `%TAG !! tag:example.com,2000:`. A named handle
/// (`!e!int`) and the primary handle (`!int`) expand only when a directive
/// defines them. A verbatim tag in the core namespace
/// (`!<tag:yaml.org,2002:int>`) unwraps to the URI it names, so it reads
/// exactly like its `!!int` shorthand. Any other verbatim `!<...>` tag, and
/// anything no directive applies to, comes back unchanged.
pub(crate) fn expand_tag(tag: &str, handles: &TagHandles) -> String {
    // Verbatim tags are already resolved. A core one still has to lose its
    // wrapper: every reader recognizes the core tags by their URI, and would
    // otherwise take `!<tag:yaml.org,2002:int>` for an application tag.
    if tag.starts_with("!<") {
        return core_verbatim_tag(tag).unwrap_or(tag).to_owned();
    }
    if let Some(suffix) = tag.strip_prefix("!!") {
        return match handles.get("!!") {
            Some(prefix) => format!("{prefix}{suffix}"),
            None => format!("tag:yaml.org,2002:{suffix}"),
        };
    }
    if let Some(handle) = named_tag_handle(tag) {
        if let Some(prefix) = handles.get(handle) {
            let suffix = &tag[handle.len()..];
            return format!("{prefix}{suffix}");
        }
    }
    // A primary `!foo` tag expands only if `!` was redefined.
    if let Some(suffix) = tag.strip_prefix('!') {
        if let Some(prefix) = handles.get("!") {
            return format!("{prefix}{suffix}");
        }
    }
    tag.to_owned()
}

/// The core-schema URI a verbatim tag names (`!<tag:yaml.org,2002:int>` ->
/// `tag:yaml.org,2002:int`), or `None` for any other tag. Only the core
/// namespace unwraps: a verbatim application tag keeps its `!<...>` spelling,
/// which tag handlers already see through.
fn core_verbatim_tag(tag: &str) -> Option<&str> {
    tag.strip_prefix("!<")?
        .strip_suffix('>')
        .filter(|uri| uri.starts_with("tag:yaml.org,2002:"))
}
