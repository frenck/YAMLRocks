//! The stream-level rules of YAML, shared by both readers.
//!
//! The fast decoder (behind `loads`) and the round-trip composer (behind
//! round-trip, annotated, include, secret, env-var and schema loads) each walk
//! the parser's events on their own. The rules that do not depend on what a
//! reader builds live here, so both readers reject the same input with the
//! same message at the same position:
//!
//! - a directive run: a well-formed `%YAML`, at most one `%YAML` and one
//!   `%TAG` per handle, and a `---` after it ([`directive_run`]);
//! - nothing after a complete root node without a document marker
//!   ([`expect_document_boundary`]);
//! - a named tag handle defined by its own document ([`check_tag_handle`]);
//! - at most one anchor on a node, no anchor or tag on an alias, and the
//!   nesting depth cap ([`two_anchors`], [`alias_with_properties`],
//!   [`MAX_DEPTH`]).
//!
//! Each reader calls these at the point its own walk reaches the construct, so
//! no rule costs a second pass over the events. What stays with the readers is
//! what needs their state: unknown aliases (the anchor table), duplicate keys,
//! the rules on the data a document holds (the alias expansion budget and
//! complex keys, which the composer applies through
//! [`crate::roundtrip::data_rules`] for a load that wants them), and the
//! single-document rule of `OPT_PYYAML_COMPAT` (decided by the decoder for
//! every load path). Where a directive may stand (at the
//! start of the stream or after `...`) is the scanner's rule, so no event
//! stream breaks it.

use crate::decode::{named_tag_handle, tag_directive_handle, TagHandles};
use crate::scanner::{ScanError, Span};

use super::{Event, EventKind};

/// Maximum nesting depth, to bound recursion and prevent a stack overflow from
/// pathological input such as `[[[[...`. Both readers count a level per node.
pub(crate) const MAX_DEPTH: usize = 1000;

/// The directives in front of one document, once checked.
#[derive(Debug)]
pub(crate) struct DirectiveRun {
    /// The position of the `---` that follows the run.
    pub end: usize,
    /// The `%TAG` handles the run defines, in scope for that document only.
    pub tag_handles: TagHandles,
}

/// Check the run of directives that starts at `start`.
///
/// `%YAML` must name exactly one `major.minor` version and appear at most once.
/// `%TAG` may define each handle once. Any other (reserved) directive is
/// ignored, as the spec says. The run must be followed by a `---`, since a
/// directive applies to the document that marker opens.
pub(crate) fn directive_run(events: &[Event<'_>], start: usize) -> Result<DirectiveRun, ScanError> {
    let mut tag_handles = TagHandles::new();
    let mut seen_yaml = false;
    let mut pos = start;

    while let Some(Event {
        kind: EventKind::Directive(text),
        span,
        ..
    }) = events.get(pos)
    {
        if is_yaml_directive(text, *span)? {
            if seen_yaml {
                return Err(ScanError::new("duplicate %YAML directive", *span));
            }
            seen_yaml = true;
        } else if let Some((handle, prefix)) = tag_directive_handle(text) {
            if tag_handles.contains_key(&handle) {
                return Err(ScanError::new(
                    format!("duplicate %TAG directive for handle '{handle}'"),
                    *span,
                ));
            }
            tag_handles.insert(handle, prefix);
        }
        pos += 1;
    }

    if !matches!(
        events.get(pos).map(|event| &event.kind),
        Some(EventKind::DocumentStart)
    ) {
        return Err(ScanError::new(
            "directive must be followed by a document start (---)",
            events[start].span,
        ));
    }

    Ok(DirectiveRun {
        end: pos,
        tag_handles,
    })
}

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

/// After a document's root node, only the end of the stream or a document
/// marker (`---`, `...`, or a directive) may follow, at `pos`. Anything else is
/// a second root node with no separator (trailing content), which is an error.
pub(crate) fn expect_document_boundary(events: &[Event<'_>], pos: usize) -> Result<(), ScanError> {
    let Some(event) = events.get(pos) else {
        return Ok(());
    };

    match &event.kind {
        EventKind::StreamEnd
        | EventKind::DocumentStart
        | EventKind::DocumentEnd
        | EventKind::Directive(_) => Ok(()),
        _ => Err(ScanError::new(
            "trailing content after document",
            event.span,
        )),
    }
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
    use super::{check_tag_handle, directive_run, expect_document_boundary};
    use crate::decode::TagHandles;
    use crate::parser::{Event, Parser};
    use crate::scanner::{ScanError, Span};

    fn events(input: &str) -> Vec<Event<'_>> {
        Parser::new(input).parse_all().expect("the input scans")
    }

    /// Check the directive run that starts the event stream, right after the
    /// stream start.
    fn first_run(input: &str) -> Result<super::DirectiveRun, ScanError> {
        directive_run(&events(input), 1)
    }

    fn error_at(result: Result<impl std::fmt::Debug, ScanError>) -> (String, u32, u32) {
        let error = result.expect_err("the rule rejects it");
        (error.message, error.span.line, error.span.column)
    }

    #[test]
    fn a_directive_run_ends_at_its_document_start() {
        let run = first_run("%YAML 1.2\n%TAG !e! tag:example.com,2000:\n--- a\n").unwrap();

        assert_eq!(run.end, 3);
        assert_eq!(
            run.tag_handles.get("!e!").map(String::as_str),
            Some("tag:example.com,2000:")
        );
    }

    #[test]
    fn a_reserved_directive_is_ignored() {
        let run = first_run("%FOO bar baz\n--- a\n").unwrap();

        assert!(run.tag_handles.is_empty());
    }

    #[test]
    fn a_yaml_directive_may_end_with_a_comment() {
        assert!(first_run("%YAML 1.2 # the version\n--- a\n").is_ok());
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
                error_at(first_run(input)),
                ("invalid %YAML directive".to_owned(), 0, 0),
                "{input:?}"
            );
        }
    }

    #[test]
    fn a_second_yaml_directive_is_rejected_where_it_stands() {
        assert_eq!(
            error_at(first_run("%YAML 1.2\n%YAML 1.2\n--- a\n")),
            ("duplicate %YAML directive".to_owned(), 1, 0)
        );
    }

    #[test]
    fn a_second_tag_directive_for_one_handle_is_rejected() {
        assert_eq!(
            error_at(first_run("%TAG !e! tag:a:\n%TAG !e! tag:b:\n--- a\n")),
            ("duplicate %TAG directive for handle '!e!'".to_owned(), 1, 0)
        );
    }

    #[test]
    fn tag_directives_for_different_handles_are_fine() {
        let run = first_run("%TAG !a! tag:a:\n%TAG !b! tag:b:\n%TAG ! tag:c:\n--- x\n").unwrap();

        assert_eq!(run.tag_handles.len(), 3);
    }

    #[test]
    fn a_directive_run_needs_a_document_start_after_it() {
        // The error points at the start of the run, not at what follows it.
        for input in ["%YAML 1.2\n", "%YAML 1.2\n...\n", "%FOO\n%TAG ! x:\n"] {
            assert_eq!(
                error_at(first_run(input)),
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
        let events = events("a\n---\nb\n...\n%FOO\n--- c\n");

        // After each root node: `---`, `...`, and the stream end.
        for pos in [2, 4, 6] {
            assert!(expect_document_boundary(&events, pos).is_ok(), "{pos}");
        }
        // Past the last event is the end of the input too.
        assert!(expect_document_boundary(&events, events.len()).is_ok());
    }

    #[test]
    fn content_after_a_root_node_is_trailing() {
        let events = events("[a]\nb\n");
        // The events: stream start, `[`, `a`, `]`, then the trailing `b`.
        assert_eq!(
            error_at(expect_document_boundary(&events, 4)),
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
