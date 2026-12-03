//! The stream-level rules of YAML the parser checks as its grammar reaches
//! them, with their messages.
//!
//! - a well-formed `%YAML` directive ([`is_yaml_directive`]);
//! - a named tag handle defined by its own document ([`check_tag_handle`]);
//! - at most one anchor on a node, no anchor or tag on an alias, and the
//!   nesting depth cap ([`two_anchors`], [`alias_with_properties`],
//!   [`MAX_DEPTH`]).
//!
//! The rest of the directive run (one `%YAML`, one `%TAG` per handle, a `---`
//! after it) and the document boundary are checked where the parser reads
//! them, see [`super::Parser`]. Where a directive may stand (at the start of
//! the stream or after `...`) is the scanner's rule.

use crate::scanner::{ScanError, Span};

use super::tags::{named_tag_handle, TagHandles};

/// Maximum nesting depth, to bound recursion and prevent a stack overflow from
/// pathological input such as `[[[[...`. A level per collection.
pub(crate) const MAX_DEPTH: usize = 1000;

/// Validate a directive's text, returning whether it is a `%YAML` directive.
///
/// `%YAML` must name exactly one `major.minor` version and nothing more. `%TAG`
/// and reserved (unknown) directives are accepted, since the spec says an
/// unknown directive is ignored with a warning, not an error.
pub(crate) fn is_yaml_directive(text: &str, span: Span) -> Result<bool, ScanError> {
    // A directive line may end with a comment (a whitespace-separated token
    // starting with `#`); it is not part of the directive itself.
    let mut parts = text.split_whitespace().take_while(|p| !p.starts_with('#'));
    if parts.next() != Some("YAML") {
        return Ok(false);
    }

    let valid_version = parts.next().is_some_and(|v| {
        let mut segments = v.split('.');
        let major = segments.next();
        let minor = segments.next();
        let is_num = |s: Option<&str>| {
            s.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        };
        is_num(major) && is_num(minor) && segments.next().is_none()
    });
    // No version, a malformed one, or trailing content is all invalid.
    if !valid_version || parts.next().is_some() {
        return Err(ScanError::new("invalid %YAML directive", span));
    }

    Ok(true)
}

/// A named tag handle (`!e!suffix`) must be defined by a `%TAG` directive of
/// the document it is used in. The primary `!`, the secondary `!!` and a
/// verbatim `!<...>` tag need no directive.
#[inline]
pub(crate) fn check_tag_handle(
    tag: &str,
    handles: &TagHandles,
    span: Span,
) -> Result<(), ScanError> {
    match named_tag_handle(tag) {
        Some(handle) if !handles.contains_key(handle) => Err(ScanError::new(
            format!("undefined tag handle: {handle}"),
            span,
        )),
        _ => Ok(()),
    }
}

/// The error for a second anchor on one node (`&a &b value`).
pub(crate) fn two_anchors(span: Span) -> ScanError {
    ScanError::new("a node cannot have two anchors", span)
}

/// The error for an alias with an anchor or tag of its own (`&b *a`, `!t *a`).
/// An alias is a bare reference to a node that already has its properties.
pub(crate) fn alias_with_properties(span: Span) -> ScanError {
    ScanError::new("an alias node cannot have an anchor or tag", span)
}

/// The error for nesting deeper than [`MAX_DEPTH`].
pub(crate) fn nesting_too_deep(span: Span) -> ScanError {
    ScanError::new(
        format!("maximum nesting depth ({MAX_DEPTH}) exceeded"),
        span,
    )
}

#[cfg(test)]
mod tests {
    use super::{check_tag_handle, is_yaml_directive};
    use crate::parser::test_event::read_events;
    use crate::parser::{ParseOptions, TagHandles};
    use crate::scanner::{ScanError, Span};

    /// The error the parser reports for `input`: message, line and column,
    /// the last two zero-based.
    fn parse_error(input: &str) -> (String, u32, u32) {
        error_at(read_events(input, ParseOptions::default()))
    }

    fn error_at(result: Result<impl std::fmt::Debug, ScanError>) -> (String, u32, u32) {
        let error = result.expect_err("the rule rejects it");
        (error.message, error.span.line, error.span.column)
    }

    #[test]
    fn a_directive_run_ends_at_its_document_start() {
        let events = read_events(
            "%YAML 1.2\n%TAG !e! tag:example.com,2000:\n--- !e!x a\n",
            ParseOptions::default(),
        )
        .unwrap();

        assert_eq!(events[1], "+DOC ---");
        assert_eq!(events[2], "=VAL <tag:example.com,2000:x> :a");
    }

    #[test]
    fn a_reserved_directive_is_ignored() {
        assert!(read_events("%FOO bar baz\n--- a\n", ParseOptions::default()).is_ok());
    }

    #[test]
    fn a_yaml_directive_may_end_with_a_comment() {
        assert!(is_yaml_directive("YAML 1.2 # the version", Span::default()).unwrap());
        assert!(!is_yaml_directive("TAG ! x:", Span::default()).unwrap());
    }

    #[test]
    fn a_malformed_yaml_directive_is_rejected() {
        for input in [
            "%YAML\n--- a\n",
            "%YAML 1\n--- a\n",
            "%YAML 1.2.3\n--- a\n",
            "%YAML 1.x\n--- a\n",
            "%YAML 1.2 foo\n--- a\n",
            "%YAML 1.1#comment\n--- a\n",
        ] {
            assert_eq!(
                parse_error(input),
                ("invalid %YAML directive".to_owned(), 0, 0),
                "{input:?}"
            );
        }
    }

    #[test]
    fn a_second_yaml_directive_is_rejected_where_it_stands() {
        assert_eq!(
            parse_error("%YAML 1.2\n%YAML 1.2\n--- a\n"),
            ("duplicate %YAML directive".to_owned(), 1, 0)
        );
    }

    #[test]
    fn a_second_tag_directive_for_one_handle_is_rejected() {
        assert_eq!(
            parse_error("%TAG !e! tag:a:\n%TAG !e! tag:b:\n--- a\n"),
            ("duplicate %TAG directive for handle '!e!'".to_owned(), 1, 0)
        );
    }

    #[test]
    fn tag_directives_for_different_handles_are_fine() {
        let events = read_events(
            "%TAG !a! tag:a:\n%TAG !b! tag:b:\n%TAG ! tag:c:\n--- [!a!x 1, !b!y 2, !z 3]\n",
            ParseOptions::default(),
        )
        .unwrap();

        assert_eq!(
            events[3..6],
            [
                "=VAL <tag:a:x> :1",
                "=VAL <tag:b:y> :2",
                "=VAL <tag:c:z> :3"
            ]
        );
    }

    #[test]
    fn a_directive_run_needs_a_document_start_after_it() {
        // The error points at the start of the run, not at what follows it.
        for input in ["%YAML 1.2\n", "%YAML 1.2\n...\n", "%FOO\n%TAG ! x:\n"] {
            assert_eq!(
                parse_error(input),
                (
                    "directive must be followed by a document start (---)".to_owned(),
                    0,
                    0
                ),
                "{input:?}"
            );
        }
    }

    #[test]
    fn a_document_boundary_is_a_marker_or_the_end() {
        // After each root node: `---`, `...`, a directive, and the stream end.
        let events = read_events("a\n---\nb\n...\n%FOO\n--- c\n", ParseOptions::default()).unwrap();

        assert_eq!(
            events,
            [
                "+STR", "+DOC", "=VAL :a", "-DOC", "+DOC ---", "=VAL :b", "-DOC ...", "+DOC ---",
                "=VAL :c", "-DOC", "-STR",
            ]
        );
    }

    #[test]
    fn content_after_a_root_node_is_trailing() {
        assert_eq!(
            parse_error("[a]\nb\n"),
            ("trailing content after document".to_owned(), 1, 0)
        );
    }

    #[test]
    fn a_named_tag_handle_needs_a_directive() {
        let mut handles = TagHandles::new();
        let span = Span::default();

        assert_eq!(
            error_at(check_tag_handle("!e!x", &handles, span)),
            ("undefined tag handle: !e!".to_owned(), 0, 0)
        );

        handles.insert("!e!".to_owned(), "tag:example.com,2000:".to_owned());
        assert!(check_tag_handle("!e!x", &handles, span).is_ok());
    }

    #[test]
    fn the_default_handles_and_verbatim_tags_need_no_directive() {
        let handles = TagHandles::new();
        for tag in ["!local", "!!str", "!<tag:example.com,2000:x>", "!"] {
            assert!(
                check_tag_handle(tag, &handles, Span::default()).is_ok(),
                "{tag:?}"
            );
        }
    }
}
