//! Token-level tests for the scanner: each test feeds a short input and pins
//! the exact token stream, comment list or error the scanner produces, so the
//! scanner's rules read as documentation and a change to any of them fails
//! with a readable line diff.
//!
//! A token renders as one line: its kind, then where it starts as
//! `line:column@offset` (all zero-based), then `..end` when its `end_offset`
//! differs from its offset. A scalar shows its style and value, a property
//! or directive its text. An error renders as its position and message.

use super::{Comment, ScanError, Scanner, Span, Token, TokenKind, MAX_IMPLICIT_KEY_CHARS};

/// Render a span as `line:column@offset`.
fn position(span: Span) -> String {
    format!("{}:{}@{}", span.line, span.column, span.offset)
}

/// Render one token as a single line.
fn render_token(token: &Token<'_>) -> String {
    let kind = match &token.kind {
        TokenKind::StreamStart => "StreamStart".to_owned(),
        TokenKind::StreamEnd => "StreamEnd".to_owned(),
        TokenKind::DocumentStart => "DocumentStart".to_owned(),
        TokenKind::DocumentEnd => "DocumentEnd".to_owned(),
        TokenKind::Directive(text) => format!("Directive {text:?}"),
        TokenKind::BlockMappingStart => "BlockMappingStart".to_owned(),
        TokenKind::BlockSequenceStart => "BlockSequenceStart".to_owned(),
        TokenKind::BlockEnd => "BlockEnd".to_owned(),
        TokenKind::BlockEntry => "BlockEntry".to_owned(),
        TokenKind::FlowMappingStart => "FlowMappingStart".to_owned(),
        TokenKind::FlowMappingEnd => "FlowMappingEnd".to_owned(),
        TokenKind::FlowSequenceStart => "FlowSequenceStart".to_owned(),
        TokenKind::FlowSequenceEnd => "FlowSequenceEnd".to_owned(),
        TokenKind::FlowEntry => "FlowEntry".to_owned(),
        TokenKind::Key { explicit: false } => "Key".to_owned(),
        TokenKind::Key { explicit: true } => "Key explicit".to_owned(),
        TokenKind::Value => "Value".to_owned(),
        TokenKind::Scalar(value, style) => format!("Scalar {} {value:?}", style.name()),
        TokenKind::Anchor(name) => format!("Anchor {name:?}"),
        TokenKind::Alias(name) => format!("Alias {name:?}"),
        TokenKind::Tag(tag) => format!("Tag {tag:?}"),
    };

    let mut line = format!("{kind} {}", position(token.span));
    if token.end_offset != token.span.offset {
        line.push_str(&format!("..{}", token.end_offset));
    }
    line
}

/// Render an error as `line:column@offset message`.
fn render_error(error: &ScanError) -> String {
    format!("{} {}", position(error.span), error.message)
}

/// Render recorded comments, one per line, as `line:column@offset "text"`.
fn render_comments(comments: &[Comment]) -> String {
    comments
        .iter()
        .map(|comment| format!("{} {:?}", position(comment.span), comment.text))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Drain `scanner` through `peek_token` and `take_token`, the way the parser
/// reads it, rendering one line per token up to and including `StreamEnd`.
fn render_stream(scanner: &mut Scanner<'_>) -> Result<String, ScanError> {
    let mut lines = Vec::new();
    loop {
        let peeked = scanner.peek_token()?.clone();
        let token = scanner.take_token();
        assert_eq!(peeked, token, "take_token hands out the peeked token");

        lines.push(render_token(&token));
        if matches!(token.kind, TokenKind::StreamEnd) {
            return Ok(lines.join("\n"));
        }
    }
}

/// Drain `scanner` through `next_token` alone, rendered like
/// [`render_stream`].
fn render_stream_by_next_token(scanner: &mut Scanner<'_>) -> Result<String, ScanError> {
    let mut lines = Vec::new();
    loop {
        let token = scanner.next_token()?;
        lines.push(render_token(&token));
        if matches!(token.kind, TokenKind::StreamEnd) {
            return Ok(lines.join("\n"));
        }
    }
}

/// The expected text of a test, written indented inside a string literal:
/// each line trimmed, blank lines dropped.
fn expected_lines(expected: &str) -> String {
    expected
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Fail with a line diff (`-` expected, `+` actual) when the two differ.
#[track_caller]
fn assert_lines(input: &str, actual: &str, expected: &str) {
    if actual == expected {
        return;
    }

    let actual: Vec<&str> = actual.lines().collect();
    let expected: Vec<&str> = expected.lines().collect();

    // The longest common subsequence of the two, measured from each pair of
    // positions to the end, so the walk below can keep the shared lines.
    let mut common = vec![vec![0usize; actual.len() + 1]; expected.len() + 1];
    for e in (0..expected.len()).rev() {
        for a in (0..actual.len()).rev() {
            common[e][a] = if expected[e] == actual[a] {
                common[e + 1][a + 1] + 1
            } else {
                common[e + 1][a].max(common[e][a + 1])
            };
        }
    }

    let mut diff = String::new();
    let (mut e, mut a) = (0, 0);
    while e < expected.len() || a < actual.len() {
        if e < expected.len() && a < actual.len() && expected[e] == actual[a] {
            diff.push_str(&format!("  {}\n", expected[e]));
            e += 1;
            a += 1;
        } else if a < actual.len() && (e == expected.len() || common[e][a + 1] >= common[e + 1][a])
        {
            diff.push_str(&format!("+ {}\n", actual[a]));
            a += 1;
        } else {
            diff.push_str(&format!("- {}\n", expected[e]));
            e += 1;
        }
    }
    panic!("scanning {input:?} differs (- expected, + actual):\n{diff}");
}

/// Assert the token stream of `input` with the default settings.
#[track_caller]
fn assert_tokens(input: &str, expected: &str) {
    let actual = render_stream(&mut Scanner::new(input))
        .unwrap_or_else(|error| panic!("{input:?} should scan, got: {}", render_error(&error)));
    assert_lines(input, &actual, &expected_lines(expected));
}

/// Assert the token stream of `input` with the lenient flow indentation that
/// PyYAML compatibility turns on.
#[track_caller]
fn assert_lenient_tokens(input: &str, expected: &str) {
    let mut scanner = Scanner::new(input);
    scanner.set_lenient_flow_indent(true);
    let actual = render_stream(&mut scanner)
        .unwrap_or_else(|error| panic!("{input:?} should scan, got: {}", render_error(&error)));
    assert_lines(input, &actual, &expected_lines(expected));
}

/// Assert the comments `take_comments` returns after scanning `input` with
/// comment recording on (the round-trip path).
#[track_caller]
fn assert_comments(input: &str, expected: &str) {
    let mut scanner = Scanner::new(input);
    scanner.set_record_comments(true);
    render_stream(&mut scanner)
        .unwrap_or_else(|error| panic!("{input:?} should scan, got: {}", render_error(&error)));
    let actual = render_comments(&scanner.take_comments());
    assert_lines(input, &actual, &expected_lines(expected));
}

/// The error `scanner` stops with, as `line:column@offset message`.
#[track_caller]
fn error_from(mut scanner: Scanner<'_>) -> String {
    match render_stream(&mut scanner) {
        Ok(stream) => panic!("should be rejected, scanned to:\n{stream}"),
        Err(error) => render_error(&error),
    }
}

/// The error `input` is rejected with, as `line:column@offset message`.
#[track_caller]
fn error(input: &str) -> String {
    error_from(Scanner::new(input))
}

/// The error `input` is rejected with under the lenient flow indentation.
#[track_caller]
fn lenient_error(input: &str) -> String {
    let mut scanner = Scanner::new(input);
    scanner.set_lenient_flow_indent(true);
    error_from(scanner)
}

// -- Stream framing --

/// An input with no content scans to just `StreamStart` and `StreamEnd`, the
/// end placed after any blank lines.
#[test]
fn an_empty_input_is_only_the_stream_frame() {
    assert_tokens(
        "",
        r##"
        StreamStart 0:0@0
        StreamEnd 0:0@0
        "##,
    );

    assert_tokens(
        "\n\n",
        r##"
        StreamStart 0:0@0
        StreamEnd 2:0@2
        "##,
    );
}

// -- Block structure --

/// A block mapping emits `BlockMappingStart` and `Key` at its first key, and
/// its `BlockEnd` at the next line.
#[test]
fn a_block_mapping_opens_at_its_first_key() {
    assert_tokens(
        "a: b\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar plain "b" 0:3@3..4
        BlockEnd 1:0@5
        StreamEnd 1:0@5
        "##,
    );
}

/// Keys at the same indent continue one mapping; a dedent emits one `BlockEnd`
/// before the next sibling key.
#[test]
fn sibling_keys_share_one_mapping() {
    assert_tokens(
        "a:\n  b: c\n  d: e\nf: g\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        BlockMappingStart 1:2@5
        Key 1:2@5
        Scalar plain "b" 1:2@5..6
        Value 1:3@6
        Scalar plain "c" 1:5@8..9
        Key 2:2@12
        Scalar plain "d" 2:2@12..13
        Value 2:3@13
        Scalar plain "e" 2:5@15..16
        BlockEnd 3:0@17
        Key 3:0@17
        Scalar plain "f" 3:0@17..18
        Value 3:1@18
        Scalar plain "g" 3:3@20..21
        BlockEnd 4:0@22
        StreamEnd 4:0@22
        "##,
    );
}

/// A block sequence emits `BlockSequenceStart` at its first `-` and a
/// `BlockEntry` per item.
#[test]
fn a_block_sequence_opens_at_its_first_entry() {
    assert_tokens(
        "- a\n- b\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        Scalar plain "a" 0:2@2..3
        BlockEntry 1:0@4
        Scalar plain "b" 1:2@6..7
        BlockEnd 2:0@8
        StreamEnd 2:0@8
        "##,
    );
}

/// A sequence at its key's own indent emits bare `BlockEntry` tokens with no
/// `BlockSequenceStart` or `BlockEnd`, as libyaml does.
#[test]
fn an_indentless_sequence_under_a_key_has_no_sequence_start() {
    // The parser recognises the indentless sequence from the `BlockEntry` after
    // `Value`.
    assert_tokens(
        "key:\n- a\n- b\nnext: c\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "key" 0:0@0..3
        Value 0:3@3
        BlockEntry 1:0@5
        Scalar plain "a" 1:2@7..8
        BlockEntry 2:0@9
        Scalar plain "b" 2:2@11..12
        Key 3:0@13
        Scalar plain "next" 3:0@13..17
        Value 3:4@17
        Scalar plain "c" 3:6@19..20
        BlockEnd 4:0@21
        StreamEnd 4:0@21
        "##,
    );

    assert_tokens(
        "a:\n- b\n- c\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        BlockEntry 1:0@3
        Scalar plain "b" 1:2@5..6
        BlockEntry 2:0@7
        Scalar plain "c" 2:2@9..10
        BlockEnd 3:0@11
        StreamEnd 3:0@11
        "##,
    );
}

/// A sequence indented past its key opens its own level, closed before the
/// mapping's own `BlockEnd`.
#[test]
fn an_indented_sequence_under_a_key_opens_its_own_level() {
    assert_tokens(
        "key:\n - a\n - b\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "key" 0:0@0..3
        Value 0:3@3
        BlockSequenceStart 1:1@6
        BlockEntry 1:1@6
        Scalar plain "a" 1:3@8..9
        BlockEntry 2:1@11
        Scalar plain "b" 2:3@13..14
        BlockEnd 3:0@15
        BlockEnd 3:0@15
        StreamEnd 3:0@15
        "##,
    );

    assert_tokens(
        "a:\n  - b\n  - c\nd: e\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        BlockSequenceStart 1:2@5
        BlockEntry 1:2@5
        Scalar plain "b" 1:4@7..8
        BlockEntry 2:2@11
        Scalar plain "c" 2:4@13..14
        BlockEnd 3:0@15
        Key 3:0@15
        Scalar plain "d" 3:0@15..16
        Value 3:1@16
        Scalar plain "e" 3:3@18..19
        BlockEnd 4:0@20
        StreamEnd 4:0@20
        "##,
    );
}

/// Dedenting several levels at once emits one `BlockEnd` per closed level, all
/// at the start of the dedented line.
#[test]
fn a_dedent_across_levels_emits_one_block_end_per_level() {
    assert_tokens(
        "a:\n  b:\n    c:\n      d: e\nf: g\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        BlockMappingStart 1:2@5
        Key 1:2@5
        Scalar plain "b" 1:2@5..6
        Value 1:3@6
        BlockMappingStart 2:4@12
        Key 2:4@12
        Scalar plain "c" 2:4@12..13
        Value 2:5@13
        BlockMappingStart 3:6@21
        Key 3:6@21
        Scalar plain "d" 3:6@21..22
        Value 3:7@22
        Scalar plain "e" 3:9@24..25
        BlockEnd 4:0@26
        BlockEnd 4:0@26
        BlockEnd 4:0@26
        Key 4:0@26
        Scalar plain "f" 4:0@26..27
        Value 4:1@27
        Scalar plain "g" 4:3@29..30
        BlockEnd 5:0@31
        StreamEnd 5:0@31
        "##,
    );
}

/// Dedenting to an intermediate indent closes only the levels deeper than it.
#[test]
fn a_partial_dedent_closes_only_the_deeper_levels() {
    assert_tokens(
        "a:\n  b:\n    c: d\n  e: f\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        BlockMappingStart 1:2@5
        Key 1:2@5
        Scalar plain "b" 1:2@5..6
        Value 1:3@6
        BlockMappingStart 2:4@12
        Key 2:4@12
        Scalar plain "c" 2:4@12..13
        Value 2:5@13
        Scalar plain "d" 2:7@15..16
        BlockEnd 3:2@19
        Key 3:2@19
        Scalar plain "e" 3:2@19..20
        Value 3:3@20
        Scalar plain "f" 3:5@22..23
        BlockEnd 4:0@24
        BlockEnd 4:0@24
        StreamEnd 4:0@24
        "##,
    );
}

/// At the end of input every open level gets its `BlockEnd`, placed after
/// trailing blank lines.
#[test]
fn the_stream_end_closes_every_open_level() {
    assert_tokens(
        "a:\n  b: c\n\n\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        BlockMappingStart 1:2@5
        Key 1:2@5
        Scalar plain "b" 1:2@5..6
        Value 1:3@6
        Scalar plain "c" 1:5@8..9
        BlockEnd 4:0@12
        BlockEnd 4:0@12
        StreamEnd 4:0@12
        "##,
    );

    assert_tokens(
        "- a\n- b\n\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        Scalar plain "a" 0:2@2..3
        BlockEntry 1:0@4
        Scalar plain "b" 1:2@6..7
        BlockEnd 3:0@9
        StreamEnd 3:0@9
        "##,
    );
}

/// A line at a block sequence's indent that is not a `-` entry closes the
/// sequence.
#[test]
fn a_non_entry_line_at_a_sequence_indent_closes_the_sequence() {
    // The parser rejects the stray `c`; the scanner only closes the level.
    assert_tokens(
        "- a\n- b\nc\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        Scalar plain "a" 0:2@2..3
        BlockEntry 1:0@4
        Scalar plain "b" 1:2@6..7
        BlockEnd 2:0@8
        Scalar plain "c" 2:0@8..9
        StreamEnd 3:0@10
        "##,
    );
}

/// The compact `- - a` form opens the inner sequence at the second `-`.
#[test]
fn a_sequence_nested_in_an_entry_on_one_line() {
    assert_tokens(
        "- - a\n  - b\n- c\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        BlockSequenceStart 0:2@2
        BlockEntry 0:2@2
        Scalar plain "a" 0:4@4..5
        BlockEntry 1:2@8
        Scalar plain "b" 1:4@10..11
        BlockEnd 2:0@12
        BlockEntry 2:0@12
        Scalar plain "c" 2:2@14..15
        BlockEnd 3:0@16
        StreamEnd 3:0@16
        "##,
    );
}

/// The compact `- a: b` form opens the mapping at the key, inside the entry.
#[test]
fn a_mapping_nested_in_an_entry_on_one_line() {
    assert_tokens(
        "- a: b\n  c: d\n- e\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        BlockMappingStart 0:2@2
        Key 0:2@2
        Scalar plain "a" 0:2@2..3
        Value 0:3@3
        Scalar plain "b" 0:5@5..6
        Key 1:2@9
        Scalar plain "c" 1:2@9..10
        Value 1:3@10
        Scalar plain "d" 1:5@12..13
        BlockEnd 2:0@14
        BlockEntry 2:0@14
        Scalar plain "e" 2:2@16..17
        BlockEnd 3:0@18
        StreamEnd 3:0@18
        "##,
    );

    assert_tokens(
        "- \"a\"\n- b: c\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        Scalar double "a" 0:2@2..5
        BlockEntry 1:0@6
        BlockMappingStart 1:2@8
        Key 1:2@8
        Scalar plain "b" 1:2@8..9
        Value 1:3@9
        Scalar plain "c" 1:5@11..12
        BlockEnd 2:0@13
        BlockEnd 2:0@13
        StreamEnd 2:0@13
        "##,
    );
}

/// A `-` that closes a deeper level right after an empty entry opens a new
/// sequence instead of being rejected.
#[test]
fn a_sequence_may_follow_an_empty_entry_at_a_shallower_indent() {
    // The parser rejects the second node in the first entry. Pinned because the
    // scanner leaves it to the parser.
    assert_tokens(
        "- - \n - x\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        BlockSequenceStart 0:2@2
        BlockEntry 0:2@2
        BlockEnd 1:1@6
        BlockSequenceStart 1:1@6
        BlockEntry 1:1@6
        Scalar plain "x" 1:3@8..9
        BlockEnd 2:0@10
        BlockEnd 2:0@10
        StreamEnd 2:0@10
        "##,
    );
}

/// A deeper `-` after a complete entry is not rejected when reaching it closed
/// no level.
#[test]
fn a_sequence_entry_is_only_misindented_when_its_line_closed_a_level() {
    // The parser rejects the second node in the entry. Pinned because the
    // scanner leaves it to the parser.
    assert_tokens(
        "- a: b\n- \"c\"\n  - d\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        BlockMappingStart 0:2@2
        Key 0:2@2
        Scalar plain "a" 0:2@2..3
        Value 0:3@3
        Scalar plain "b" 0:5@5..6
        BlockEnd 1:0@7
        BlockEntry 1:0@7
        Scalar double "c" 1:2@9..12
        BlockSequenceStart 2:2@15
        BlockEntry 2:2@15
        Scalar plain "d" 2:4@17..18
        BlockEnd 3:0@19
        BlockEnd 3:0@19
        StreamEnd 3:0@19
        "##,
    );
}

/// A `-` with nothing after it takes its node from the next, deeper line, or
/// stays empty.
#[test]
fn an_entry_node_may_start_on_the_next_line() {
    assert_tokens(
        "-\n  a\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        Scalar plain "a" 1:2@4..5
        BlockEnd 2:0@6
        StreamEnd 2:0@6
        "##,
    );

    assert_tokens(
        "-\n- a\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        BlockEntry 1:0@2
        Scalar plain "a" 1:2@4..5
        BlockEnd 2:0@6
        StreamEnd 2:0@6
        "##,
    );
}

/// An empty entry or value emits no token for the missing node.
#[test]
fn empty_entries_and_values_emit_no_scalar() {
    assert_tokens(
        "- \n- \n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        BlockEntry 1:0@3
        BlockEnd 2:0@6
        StreamEnd 2:0@6
        "##,
    );

    assert_tokens(
        "a:\nb:\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Key 1:0@3
        Scalar plain "b" 1:0@3..4
        Value 1:1@4
        BlockEnd 2:0@6
        StreamEnd 2:0@6
        "##,
    );

    assert_tokens(
        "a: \n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        BlockEnd 1:0@4
        StreamEnd 1:0@4
        "##,
    );
}

/// A `?` opens the mapping and emits `Key` marked explicit; its `:` may sit on
/// the next line.
#[test]
fn an_explicit_key_emits_an_explicit_key_marker() {
    assert_tokens(
        "? a\n: b\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key explicit 0:0@0
        Scalar plain "a" 0:2@2..3
        Value 1:0@4
        Scalar plain "b" 1:2@6..7
        BlockEnd 2:0@8
        StreamEnd 2:0@8
        "##,
    );

    assert_tokens(
        "? a\n? b\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key explicit 0:0@0
        Scalar plain "a" 0:2@2..3
        Key explicit 1:0@4
        Scalar plain "b" 1:2@6..7
        BlockEnd 2:0@8
        StreamEnd 2:0@8
        "##,
    );
}

/// Both sides of an explicit entry may be a compact sequence or mapping, each
/// closed before the next indicator.
#[test]
fn an_explicit_key_and_its_value_may_hold_compact_collections() {
    assert_tokens(
        "? - a\n: - b\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key explicit 0:0@0
        BlockSequenceStart 0:2@2
        BlockEntry 0:2@2
        Scalar plain "a" 0:4@4..5
        BlockEnd 1:0@6
        Value 1:0@6
        BlockSequenceStart 1:2@8
        BlockEntry 1:2@8
        Scalar plain "b" 1:4@10..11
        BlockEnd 2:0@12
        BlockEnd 2:0@12
        StreamEnd 2:0@12
        "##,
    );

    assert_tokens(
        "? a: b\n: c: d\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key explicit 0:0@0
        BlockMappingStart 0:2@2
        Key 0:2@2
        Scalar plain "a" 0:2@2..3
        Value 0:3@3
        Scalar plain "b" 0:5@5..6
        BlockEnd 1:0@7
        Value 1:0@7
        BlockMappingStart 1:2@9
        Key 1:2@9
        Scalar plain "c" 1:2@9..10
        Value 1:3@10
        Scalar plain "d" 1:5@12..13
        BlockEnd 2:0@14
        BlockEnd 2:0@14
        StreamEnd 2:0@14
        "##,
    );
}

/// An explicit key nested in a sequence entry opens its mapping at the `?`.
#[test]
fn an_explicit_key_inside_a_sequence_entry() {
    assert_tokens(
        "- ? a\n  : b\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        BlockMappingStart 0:2@2
        Key explicit 0:2@2
        Scalar plain "a" 0:4@4..5
        Value 1:2@8
        Scalar plain "b" 1:4@10..11
        BlockEnd 2:0@12
        BlockEnd 2:0@12
        StreamEnd 2:0@12
        "##,
    );
}

/// A `:` with no key before it opens the mapping at the `:` and emits no `Key`.
#[test]
fn a_value_with_no_key_opens_a_mapping_at_the_colon() {
    assert_tokens(
        ": b\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Value 0:0@0
        Scalar plain "b" 0:2@2..3
        BlockEnd 1:0@4
        StreamEnd 1:0@4
        "##,
    );
}

/// In `a: b c: d` the scanner opens a mapping at the second `:` with no `Key`;
/// it does not reject the line itself.
#[test]
fn a_second_colon_on_a_value_line_is_left_to_the_parser() {
    // The parser rejects this stream. Pinned so a refactor does not start
    // rejecting it here with a different error.
    assert_tokens(
        "a: b c: d\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar plain "b c" 0:3@3..6
        BlockMappingStart 0:6@6
        Value 0:6@6
        Scalar plain "d" 0:8@8..9
        BlockEnd 1:0@10
        BlockEnd 1:0@10
        StreamEnd 1:0@10
        "##,
    );
}

/// A `\r\n` break advances one line, and offsets still count both bytes.
#[test]
fn crlf_line_breaks_count_as_one_break() {
    assert_tokens(
        "a: b\r\nc: d\r\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar plain "b" 0:3@3..4
        Key 1:0@6
        Scalar plain "c" 1:0@6..7
        Value 1:1@7
        Scalar plain "d" 1:3@9..10
        BlockEnd 2:0@12
        StreamEnd 2:0@12
        "##,
    );

    assert_tokens(
        "a:\r\n  - b\r\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        BlockSequenceStart 1:2@6
        BlockEntry 1:2@6
        Scalar plain "b" 1:4@8..9
        BlockEnd 2:0@11
        BlockEnd 2:0@11
        StreamEnd 2:0@11
        "##,
    );
}

// -- Simple keys --

/// A promoted plain key emits `Key` at the scalar's position, then the scalar,
/// then `Value` at the `:`.
#[test]
fn an_implicit_key_marker_goes_before_its_scalar() {
    assert_tokens(
        "a : b\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:2@2
        Scalar plain "b" 0:4@4..5
        BlockEnd 1:0@6
        StreamEnd 1:0@6
        "##,
    );

    assert_tokens(
        "key:    value\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "key" 0:0@0..3
        Value 0:3@3
        Scalar plain "value" 0:8@8..13
        BlockEnd 1:0@14
        StreamEnd 1:0@14
        "##,
    );
}

/// A single- or double-quoted scalar followed by `:` is a key like a plain one.
#[test]
fn quoted_scalars_are_promoted_to_keys() {
    assert_tokens(
        "\"a\": b\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar double "a" 0:0@0..3
        Value 0:3@3
        Scalar plain "b" 0:5@5..6
        BlockEnd 1:0@7
        StreamEnd 1:0@7
        "##,
    );

    assert_tokens(
        "'a' : b\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar single "a" 0:0@0..3
        Value 0:4@4
        Scalar plain "b" 0:6@6..7
        BlockEnd 1:0@8
        StreamEnd 1:0@8
        "##,
    );

    assert_tokens(
        "\"a\":\n  b\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar double "a" 0:0@0..3
        Value 0:3@3
        Scalar plain "b" 1:2@7..8
        BlockEnd 2:0@9
        StreamEnd 2:0@9
        "##,
    );
}

/// When a `:` confirms a key that starts with a property, `BlockMappingStart`
/// and `Key` are inserted in front of the property.
#[test]
fn a_property_before_a_key_goes_after_the_key_marker() {
    assert_tokens(
        "&a k: v\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Anchor "a" 0:0@0
        Scalar plain "k" 0:3@3..4
        Value 0:4@4
        Scalar plain "v" 0:6@6..7
        BlockEnd 1:0@8
        StreamEnd 1:0@8
        "##,
    );

    assert_tokens(
        "!t k: v\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Tag "!t" 0:0@0
        Scalar plain "k" 0:3@3..4
        Value 0:4@4
        Scalar plain "v" 0:6@6..7
        BlockEnd 1:0@8
        StreamEnd 1:0@8
        "##,
    );

    assert_tokens(
        "&a !t k: v\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Anchor "a" 0:0@0
        Tag "!t" 0:3@3
        Scalar plain "k" 0:6@6..7
        Value 0:7@7
        Scalar plain "v" 0:9@9..10
        BlockEnd 1:0@11
        StreamEnd 1:0@11
        "##,
    );
}

/// An alias followed by ` :` gets the retroactive `Key` in front of it.
#[test]
fn an_alias_can_be_a_key() {
    assert_tokens(
        "*a : v\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Alias "a" 0:0@0
        Value 0:3@3
        Scalar plain "v" 0:5@5..6
        BlockEnd 1:0@7
        StreamEnd 1:0@7
        "##,
    );
}

/// A one-line flow collection followed by `:` gets the retroactive `Key` in
/// front of its opening bracket or its property.
#[test]
fn a_flow_collection_can_be_a_key() {
    assert_tokens(
        "[a]: b\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a" 0:1@1..2
        FlowSequenceEnd 0:2@2
        Value 0:3@3
        Scalar plain "b" 0:5@5..6
        BlockEnd 1:0@7
        StreamEnd 1:0@7
        "##,
    );

    assert_tokens(
        "{a: b}: c\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        FlowMappingStart 0:0@0
        Key 0:1@1
        Scalar plain "a" 0:1@1..2
        Value 0:2@2
        Scalar plain "b" 0:4@4..5
        FlowMappingEnd 0:5@5
        Value 0:6@6
        Scalar plain "c" 0:8@8..9
        BlockEnd 1:0@10
        StreamEnd 1:0@10
        "##,
    );

    assert_tokens(
        "[a, b]: c\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a" 0:1@1..2
        FlowEntry 0:2@2
        Scalar plain "b" 0:4@4..5
        FlowSequenceEnd 0:5@5
        Value 0:6@6
        Scalar plain "c" 0:8@8..9
        BlockEnd 1:0@10
        StreamEnd 1:0@10
        "##,
    );

    assert_tokens(
        "&x [a]: b\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Anchor "x" 0:0@0
        FlowSequenceStart 0:3@3
        Scalar plain "a" 0:4@4..5
        FlowSequenceEnd 0:5@5
        Value 0:6@6
        Scalar plain "b" 0:8@8..9
        BlockEnd 1:0@10
        StreamEnd 1:0@10
        "##,
    );

    assert_tokens(
        "!t {a: b}: c\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Tag "!t" 0:0@0
        FlowMappingStart 0:3@3
        Key 0:4@4
        Scalar plain "a" 0:4@4..5
        Value 0:5@5
        Scalar plain "b" 0:7@7..8
        FlowMappingEnd 0:8@8
        Value 0:9@9
        Scalar plain "c" 0:11@11..12
        BlockEnd 1:0@13
        StreamEnd 1:0@13
        "##,
    );

    // A one-line collection on a later line is still a key: the line is
    // measured from where this collection opened.
    assert_tokens(
        "a:\n  [b]: c\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        BlockMappingStart 1:2@5
        Key 1:2@5
        FlowSequenceStart 1:2@5
        Scalar plain "b" 1:3@6..7
        FlowSequenceEnd 1:4@7
        Value 1:5@8
        Scalar plain "c" 1:7@10..11
        BlockEnd 2:0@12
        BlockEnd 2:0@12
        StreamEnd 2:0@12
        "##,
    );
}

/// A property or alias with no `:` on its line stands as it is, and the next
/// line starts fresh.
#[test]
fn a_pending_key_is_dropped_at_the_end_of_its_line() {
    assert_tokens(
        "&a\nb: c\n",
        r##"
        StreamStart 0:0@0
        Anchor "a" 0:0@0
        BlockMappingStart 1:0@3
        Key 1:0@3
        Scalar plain "b" 1:0@3..4
        Value 1:1@4
        Scalar plain "c" 1:3@6..7
        BlockEnd 2:0@8
        StreamEnd 2:0@8
        "##,
    );

    // The `:` on the next line cannot pair with the alias, so it opens a
    // mapping with no key.
    assert_tokens(
        "*a\n: b\n",
        r##"
        StreamStart 0:0@0
        Alias "a" 0:0@0
        BlockMappingStart 1:0@3
        Value 1:0@3
        Scalar plain "b" 1:2@5..6
        BlockEnd 2:0@7
        StreamEnd 2:0@7
        "##,
    );
}

/// A property alone on its line is dropped as a possible key at the line end,
/// so the next line's key gets its own `Key`.
#[test]
fn a_property_on_its_own_line_belongs_to_the_mapping_below() {
    assert_tokens(
        "&x\n  !t : v\n",
        r##"
        StreamStart 0:0@0
        Anchor "x" 0:0@0
        BlockMappingStart 1:2@5
        Key 1:2@5
        Tag "!t" 1:2@5
        Value 1:5@8
        Scalar plain "v" 1:7@10..11
        BlockEnd 2:0@12
        StreamEnd 2:0@12
        "##,
    );
}

/// A plain value that folds past the line of a pending key drops that key, so
/// the key on the next line is found.
#[test]
fn a_folded_plain_value_drops_a_pending_key_from_its_first_line() {
    assert_tokens(
        "k:\n  !!str bar\n&a z: v\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "k" 0:0@0..1
        Value 0:1@1
        Tag "!!str" 1:2@5
        Scalar plain "bar" 1:8@11..14
        Key 2:0@15
        Anchor "a" 2:0@15
        Scalar plain "z" 2:3@18..19
        Value 2:4@19
        Scalar plain "v" 2:6@21..22
        BlockEnd 3:0@23
        StreamEnd 3:0@23
        "##,
    );
}

/// A property at the indent of a mapping whose value is pending starts the next
/// key when a `:` follows on its line.
#[test]
fn a_property_at_its_mapping_indent_may_start_the_next_key() {
    assert_tokens(
        "a:\n&x b: c\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Key 1:0@3
        Anchor "x" 1:0@3
        Scalar plain "b" 1:3@6..7
        Value 1:4@7
        Scalar plain "c" 1:6@9..10
        BlockEnd 2:0@11
        StreamEnd 2:0@11
        "##,
    );
}

/// After a value is complete, a property at the mapping's indent with no key is
/// not the scanner's to reject.
#[test]
fn a_property_after_a_complete_value_is_left_to_the_parser() {
    // The parser rejects the property with no node. Only a property while a
    // value is still pending is the scanner's
    // (`a_property_at_its_mapping_key_indent_must_start_a_key`).
    assert_tokens(
        "a: |\n  x\n&y\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar literal "x\n" 0:3@3..9
        Anchor "y" 2:0@9
        BlockEnd 3:0@12
        StreamEnd 3:0@12
        "##,
    );
}

/// A plain value that folds onto a second line still lets the line after it
/// start a key.
#[test]
fn a_multi_line_plain_value_allows_a_key_on_the_next_line() {
    assert_tokens(
        "k: a\n  b\nc: d\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "k" 0:0@0..1
        Value 0:1@1
        Scalar plain "a b" 0:3@3..8
        Key 2:0@9
        Scalar plain "c" 2:0@9..10
        Value 2:1@10
        Scalar plain "d" 2:3@12..13
        BlockEnd 3:0@14
        StreamEnd 3:0@14
        "##,
    );
}

/// A property noted as a possible key before a block scalar does not suppress
/// the key on the next entry.
#[test]
fn a_block_scalar_clears_the_pending_key_of_its_property() {
    assert_tokens(
        "- !t |-\n  x\n- !t k: v\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        Tag "!t" 0:2@2
        Scalar literal "x" 0:5@5..12
        BlockEntry 2:0@12
        BlockMappingStart 2:2@14
        Key 2:2@14
        Tag "!t" 2:2@14
        Scalar plain "k" 2:5@17..18
        Value 2:6@18
        Scalar plain "v" 2:8@20..21
        BlockEnd 3:0@22
        BlockEnd 3:0@22
        StreamEnd 3:0@22
        "##,
    );
}

/// An implicit key must fit on one line, whether plain, quoted, or a flow
/// collection.
#[test]
fn a_multi_line_implicit_key_is_rejected() {
    assert_eq!(
        error("a\nb: c\n"),
        "0:0@0 an implicit mapping key cannot span multiple lines"
    );

    assert_eq!(
        error("\"a\nb\": c\n"),
        "0:0@0 an implicit mapping key cannot span multiple lines"
    );

    assert_eq!(
        error("[a,\n b]: c\n"),
        "1:2@6 a multiline flow collection cannot be an implicit mapping key"
    );
}

// -- Flow collections --

/// A flow sequence emits its brackets and one `FlowEntry` per comma.
#[test]
fn a_flow_sequence_separates_entries_with_flow_entry() {
    assert_tokens(
        "[a, b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a" 0:1@1..2
        FlowEntry 0:2@2
        Scalar plain "b" 0:4@4..5
        FlowSequenceEnd 0:5@5
        StreamEnd 1:0@7
        "##,
    );
}

/// A flow mapping emits `Key` before each implicit key and `Value` at each `:`.
#[test]
fn a_flow_mapping_marks_each_key() {
    assert_tokens(
        "{a: b, c: d}\n",
        r##"
        StreamStart 0:0@0
        FlowMappingStart 0:0@0
        Key 0:1@1
        Scalar plain "a" 0:1@1..2
        Value 0:2@2
        Scalar plain "b" 0:4@4..5
        FlowEntry 0:5@5
        Key 0:7@7
        Scalar plain "c" 0:7@7..8
        Value 0:8@8
        Scalar plain "d" 0:10@10..11
        FlowMappingEnd 0:11@11
        StreamEnd 1:0@13
        "##,
    );
}

/// Flow collections nest in each other, and a closed inner one is a complete
/// entry.
#[test]
fn flow_collections_nest() {
    assert_tokens(
        "[a, [b, c], {d: e}]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a" 0:1@1..2
        FlowEntry 0:2@2
        FlowSequenceStart 0:4@4
        Scalar plain "b" 0:5@5..6
        FlowEntry 0:6@6
        Scalar plain "c" 0:8@8..9
        FlowSequenceEnd 0:9@9
        FlowEntry 0:10@10
        FlowMappingStart 0:12@12
        Key 0:13@13
        Scalar plain "d" 0:13@13..14
        Value 0:14@14
        Scalar plain "e" 0:16@16..17
        FlowMappingEnd 0:17@17
        FlowSequenceEnd 0:18@18
        StreamEnd 1:0@20
        "##,
    );

    assert_tokens(
        "{a: [b], c: d}\n",
        r##"
        StreamStart 0:0@0
        FlowMappingStart 0:0@0
        Key 0:1@1
        Scalar plain "a" 0:1@1..2
        Value 0:2@2
        FlowSequenceStart 0:4@4
        Scalar plain "b" 0:5@5..6
        FlowSequenceEnd 0:6@6
        FlowEntry 0:7@7
        Key 0:9@9
        Scalar plain "c" 0:9@9..10
        Value 0:10@10
        Scalar plain "d" 0:12@12..13
        FlowMappingEnd 0:13@13
        StreamEnd 1:0@15
        "##,
    );
}

/// A pair in a flow sequence whose key follows a property on an earlier line is
/// measured from the key's own line.
#[test]
fn a_flow_key_after_a_property_on_an_earlier_line() {
    assert_tokens(
        "[&x\n a: b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Anchor "x" 0:1@1
        Scalar plain "a" 1:1@5..6
        Value 1:2@6
        Scalar plain "b" 1:4@8..9
        FlowSequenceEnd 1:5@9
        StreamEnd 2:0@11
        "##,
    );
}

/// A `key: value` entry in a flow sequence gets `Key` and `Value` like a
/// mapping entry.
#[test]
fn a_pair_inside_a_flow_sequence() {
    assert_tokens(
        "[a: b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Key 0:1@1
        Scalar plain "a" 0:1@1..2
        Value 0:2@2
        Scalar plain "b" 0:4@4..5
        FlowSequenceEnd 0:5@5
        StreamEnd 1:0@7
        "##,
    );

    assert_tokens(
        "[a: b, c]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Key 0:1@1
        Scalar plain "a" 0:1@1..2
        Value 0:2@2
        Scalar plain "b" 0:4@4..5
        FlowEntry 0:5@5
        Scalar plain "c" 0:7@7..8
        FlowSequenceEnd 0:8@8
        StreamEnd 1:0@10
        "##,
    );
}

/// A `?` in a flow collection emits an explicit `Key`, and its `:` may follow
/// on another line.
#[test]
fn an_explicit_key_inside_a_flow_collection() {
    assert_tokens(
        "[? a : b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Key explicit 0:1@1
        Scalar plain "a" 0:3@3..4
        Value 0:5@5
        Scalar plain "b" 0:7@7..8
        FlowSequenceEnd 0:8@8
        StreamEnd 1:0@10
        "##,
    );

    assert_tokens(
        "{? a}\n",
        r##"
        StreamStart 0:0@0
        FlowMappingStart 0:0@0
        Key explicit 0:1@1
        Scalar plain "a" 0:3@3..4
        FlowMappingEnd 0:4@4
        StreamEnd 1:0@6
        "##,
    );

    assert_tokens(
        "[? a\n : b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Key explicit 0:1@1
        Scalar plain "a" 0:3@3..4
        Value 1:1@6
        Scalar plain "b" 1:3@8..9
        FlowSequenceEnd 1:4@9
        StreamEnd 2:0@11
        "##,
    );

    // A nested collection does not end the explicit key around it, so its `:`
    // may still sit on the next line.
    assert_tokens(
        "[? [a]\n : b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Key explicit 0:1@1
        FlowSequenceStart 0:3@3
        Scalar plain "a" 0:4@4..5
        FlowSequenceEnd 0:5@5
        Value 1:1@8
        Scalar plain "b" 1:3@10..11
        FlowSequenceEnd 1:4@11
        StreamEnd 2:0@13
        "##,
    );
}

/// A comma ends an explicit key: the next entry's key is implicit again.
#[test]
fn an_explicit_key_ends_with_its_entry() {
    assert_tokens(
        "{? a, b: c}\n",
        r##"
        StreamStart 0:0@0
        FlowMappingStart 0:0@0
        Key explicit 0:1@1
        Scalar plain "a" 0:3@3..4
        FlowEntry 0:4@4
        Key 0:6@6
        Scalar plain "b" 0:6@6..7
        Value 0:7@7
        Scalar plain "c" 0:9@9..10
        FlowMappingEnd 0:10@10
        StreamEnd 1:0@12
        "##,
    );

    assert_eq!(
        error("[? a, b\n: c]\n"),
        "0:6@6 the implicit key of a flow sequence pair must be on one line"
    );
}

/// After a quoted key a `:` with no space is a `Value`; this adjacent form
/// emits no `Key` token.
#[test]
fn a_value_adjacent_to_a_json_like_key() {
    // Unlike `{"a": b}`, no `Key` precedes the scalar. The parser accepts it;
    // pinned as it is.
    assert_tokens(
        "{\"a\":b}\n",
        r##"
        StreamStart 0:0@0
        FlowMappingStart 0:0@0
        Scalar double "a" 0:1@1..4
        Value 0:4@4
        Scalar plain "b" 0:5@5..6
        FlowMappingEnd 0:6@6
        StreamEnd 1:0@8
        "##,
    );

    assert_tokens(
        "[\"a\":b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Scalar double "a" 0:1@1..4
        Value 0:4@4
        Scalar plain "b" 0:5@5..6
        FlowSequenceEnd 0:6@6
        StreamEnd 1:0@8
        "##,
    );
}

/// Inside a flow collection, `a:b` is one plain scalar, and so is `a b`.
#[test]
fn a_colon_without_a_space_stays_in_a_plain_scalar() {
    assert_tokens(
        "[a:b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a:b" 0:1@1..4
        FlowSequenceEnd 0:4@4
        StreamEnd 1:0@6
        "##,
    );

    assert_tokens(
        "[:b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain ":b" 0:1@1..3
        FlowSequenceEnd 0:3@3
        StreamEnd 1:0@5
        "##,
    );

    assert_tokens(
        "[a b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a b" 0:1@1..4
        FlowSequenceEnd 0:4@4
        StreamEnd 1:0@6
        "##,
    );
}

/// A comma before the closing bracket emits a `FlowEntry` with nothing after
/// it.
#[test]
fn a_trailing_comma_is_allowed() {
    assert_tokens(
        "[a, b,]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a" 0:1@1..2
        FlowEntry 0:2@2
        Scalar plain "b" 0:4@4..5
        FlowEntry 0:5@5
        FlowSequenceEnd 0:6@6
        StreamEnd 1:0@8
        "##,
    );
}

/// Flow mapping entries without `:`, without a value, or without a key are all
/// scanned.
#[test]
fn flow_mapping_entries_may_lack_a_key_or_a_value() {
    assert_tokens(
        "{a, b}\n",
        r##"
        StreamStart 0:0@0
        FlowMappingStart 0:0@0
        Scalar plain "a" 0:1@1..2
        FlowEntry 0:2@2
        Scalar plain "b" 0:4@4..5
        FlowMappingEnd 0:5@5
        StreamEnd 1:0@7
        "##,
    );

    assert_tokens(
        "{a: }\n",
        r##"
        StreamStart 0:0@0
        FlowMappingStart 0:0@0
        Key 0:1@1
        Scalar plain "a" 0:1@1..2
        Value 0:2@2
        FlowMappingEnd 0:4@4
        StreamEnd 1:0@6
        "##,
    );

    assert_tokens(
        "{: a}\n",
        r##"
        StreamStart 0:0@0
        FlowMappingStart 0:0@0
        Value 0:1@1
        Scalar plain "a" 0:3@3..4
        FlowMappingEnd 0:4@4
        StreamEnd 1:0@6
        "##,
    );
}

/// In a flow collection a property or alias before a key suppresses the `Key`
/// token; only the `Value` marks the pair.
#[test]
fn a_key_with_a_property_in_a_flow_collection_has_no_key_marker() {
    // Block context inserts `Key` before the property instead. Pinned as it is.
    assert_tokens(
        "{!t a: !!s b, &x c: *y}\n",
        r##"
        StreamStart 0:0@0
        FlowMappingStart 0:0@0
        Tag "!t" 0:1@1
        Scalar plain "a" 0:4@4..5
        Value 0:5@5
        Tag "!!s" 0:7@7
        Scalar plain "b" 0:11@11..12
        FlowEntry 0:12@12
        Anchor "x" 0:14@14
        Scalar plain "c" 0:17@17..18
        Value 0:18@18
        Alias "y" 0:20@20
        FlowMappingEnd 0:22@22
        StreamEnd 1:0@24
        "##,
    );

    assert_tokens(
        "[*a, &b c, !t d]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Alias "a" 0:1@1
        FlowEntry 0:3@3
        Anchor "b" 0:5@5
        Scalar plain "c" 0:8@8..9
        FlowEntry 0:9@9
        Tag "!t" 0:11@11
        Scalar plain "d" 0:14@14..15
        FlowSequenceEnd 0:15@15
        StreamEnd 1:0@17
        "##,
    );
}

/// Entries, keys and the `:` of a flow mapping may each sit on a later line.
#[test]
fn a_flow_collection_may_span_lines() {
    assert_tokens(
        "[a,\n b,\n c]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a" 0:1@1..2
        FlowEntry 0:2@2
        Scalar plain "b" 1:1@5..6
        FlowEntry 1:2@6
        Scalar plain "c" 2:1@9..10
        FlowSequenceEnd 2:2@10
        StreamEnd 3:0@12
        "##,
    );

    assert_tokens(
        "{a: 1,\n b: 2}\n",
        r##"
        StreamStart 0:0@0
        FlowMappingStart 0:0@0
        Key 0:1@1
        Scalar plain "a" 0:1@1..2
        Value 0:2@2
        Scalar plain "1" 0:4@4..5
        FlowEntry 0:5@5
        Key 1:1@8
        Scalar plain "b" 1:1@8..9
        Value 1:2@9
        Scalar plain "2" 1:4@11..12
        FlowMappingEnd 1:5@12
        StreamEnd 2:0@14
        "##,
    );

    assert_tokens(
        "{a\n: b}\n",
        r##"
        StreamStart 0:0@0
        FlowMappingStart 0:0@0
        Key 0:1@1
        Scalar plain "a" 0:1@1..2
        Value 1:0@3
        Scalar plain "b" 1:2@5..6
        FlowMappingEnd 1:3@6
        StreamEnd 2:0@8
        "##,
    );
}

/// Every line of a flow collection nested in a block must be indented past that
/// block (test-suite case `9C9N`).
#[test]
fn flow_lines_must_be_indented_past_the_enclosing_block() {
    assert_tokens(
        "key: [a,\n  b]\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "key" 0:0@0..3
        Value 0:3@3
        FlowSequenceStart 0:5@5
        Scalar plain "a" 0:6@6..7
        FlowEntry 0:7@7
        Scalar plain "b" 1:2@11..12
        FlowSequenceEnd 1:3@12
        BlockEnd 2:0@14
        StreamEnd 2:0@14
        "##,
    );

    assert_tokens(
        "key:\n  [a,\n  b]\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "key" 0:0@0..3
        Value 0:3@3
        FlowSequenceStart 1:2@7
        Scalar plain "a" 1:3@8..9
        FlowEntry 1:4@9
        Scalar plain "b" 2:2@13..14
        FlowSequenceEnd 2:3@14
        BlockEnd 3:0@16
        StreamEnd 3:0@16
        "##,
    );

    // Caught by the plain scalar, which crosses the break itself while folding.
    assert_eq!(
        error("key: [a\nb]\n"),
        "1:0@8 flow content must be indented more than its block context"
    );

    // Caught at the token level: the comma ended the scalar before the break.
    assert_eq!(
        error("key: [a,\nb]\n"),
        "1:0@9 flow content must be indented more than its block context"
    );

    // Caught at the token level too, at the closing bracket.
    assert_eq!(
        error("key: [\n  \"echo\",\n]\n"),
        "2:0@17 flow content must be indented more than its block context"
    );

    // Caught by the quoted scalar's continuation line check.
    assert_eq!(
        error("key: [\"a\nb\"]\n"),
        "1:0@9 a multi-line quoted scalar must be indented past its block context"
    );
}

/// With the lenient flow indentation (PyYAML compatibility) the same shallow
/// lines scan.
#[test]
fn the_lenient_flow_indent_accepts_shallow_flow_lines() {
    assert_lenient_tokens(
        "key: [a\nb]\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "key" 0:0@0..3
        Value 0:3@3
        FlowSequenceStart 0:5@5
        Scalar plain "a b" 0:6@6..9
        FlowSequenceEnd 1:1@9
        BlockEnd 2:0@11
        StreamEnd 2:0@11
        "##,
    );

    assert_lenient_tokens(
        "key: [a,\nb]\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "key" 0:0@0..3
        Value 0:3@3
        FlowSequenceStart 0:5@5
        Scalar plain "a" 0:6@6..7
        FlowEntry 0:7@7
        Scalar plain "b" 1:0@9..10
        FlowSequenceEnd 1:1@10
        BlockEnd 2:0@12
        StreamEnd 2:0@12
        "##,
    );

    assert_lenient_tokens(
        "key: [\n  \"echo\",\n]\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "key" 0:0@0..3
        Value 0:3@3
        FlowSequenceStart 0:5@5
        Scalar double "echo" 1:2@9..15
        FlowEntry 1:8@15
        FlowSequenceEnd 2:0@17
        BlockEnd 3:0@19
        StreamEnd 3:0@19
        "##,
    );

    assert_lenient_tokens(
        "key: [\"a\nb\"]\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "key" 0:0@0..3
        Value 0:3@3
        FlowSequenceStart 0:5@5
        Scalar double "a b" 0:6@6..11
        FlowSequenceEnd 1:2@11
        BlockEnd 2:0@13
        StreamEnd 2:0@13
        "##,
    );

    // Leniency is about indentation depth only: a tab still cannot indent.
    assert_eq!(
        lenient_error("key: [a\n\tb]\n"),
        "1:1@9 a tab cannot be used for indentation"
    );
}

/// At the top level a flow line may start at column 0, and a tab may pad around
/// the brackets.
#[test]
fn a_top_level_flow_collection_has_no_indent_requirement() {
    assert_tokens(
        "[a\n\tb]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a b" 0:1@1..5
        FlowSequenceEnd 1:2@5
        StreamEnd 2:0@7
        "##,
    );

    assert_tokens(
        "\t[a]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:1@1
        Scalar plain "a" 0:2@2..3
        FlowSequenceEnd 0:3@3
        StreamEnd 1:0@5
        "##,
    );

    assert_tokens(
        "[a]\t\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a" 0:1@1..2
        FlowSequenceEnd 0:2@2
        StreamEnd 1:0@5
        "##,
    );

    assert_tokens(
        "[\n\t]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        FlowSequenceEnd 1:1@3
        StreamEnd 2:0@5
        "##,
    );
}

/// A node right after a complete flow node, with no comma between, is rejected
/// where the second node starts.
#[test]
fn a_missing_comma_between_flow_entries_is_rejected() {
    assert_eq!(
        error("[\"a\" b]\n"),
        "0:5@5 missing ',' between flow collection entries"
    );

    assert_eq!(
        error("[[a] b]\n"),
        "0:5@5 missing ',' between flow collection entries"
    );

    assert_eq!(
        error("[*a b]\n"),
        "0:4@4 missing ',' between flow collection entries"
    );

    // A plain value folding onto a `key:` line is reported where the value
    // starts.
    assert_eq!(
        error("{a: 1\n b: 2}\n"),
        "0:4@4 missing ',' between flow collection entries"
    );
}

/// After a flow collection closes, the next line scans as block context again.
#[test]
fn block_tokens_follow_a_closed_flow_collection() {
    assert_tokens(
        "[a]\nb: c\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a" 0:1@1..2
        FlowSequenceEnd 0:2@2
        BlockMappingStart 1:0@4
        Key 1:0@4
        Scalar plain "b" 1:0@4..5
        Value 1:1@5
        Scalar plain "c" 1:3@7..8
        BlockEnd 2:0@9
        StreamEnd 2:0@9
        "##,
    );

    assert_tokens(
        "- [a]\n- b\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        FlowSequenceStart 0:2@2
        Scalar plain "a" 0:3@3..4
        FlowSequenceEnd 0:4@4
        BlockEntry 1:0@6
        Scalar plain "b" 1:2@8..9
        BlockEnd 2:0@10
        StreamEnd 2:0@10
        "##,
    );

    assert_tokens(
        "a: [b]\nc: {d: e}\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        FlowSequenceStart 0:3@3
        Scalar plain "b" 0:4@4..5
        FlowSequenceEnd 0:5@5
        Key 1:0@7
        Scalar plain "c" 1:0@7..8
        Value 1:1@8
        FlowMappingStart 1:3@10
        Key 1:4@11
        Scalar plain "d" 1:4@11..12
        Value 1:5@12
        Scalar plain "e" 1:7@14..15
        FlowMappingEnd 1:8@15
        BlockEnd 2:0@17
        StreamEnd 2:0@17
        "##,
    );
}

/// Right after a closed flow collection a plain scalar is not promoted to a
/// key; a later `:` makes the collection the key.
#[test]
fn a_closed_flow_collection_cannot_start_a_key_after_it() {
    // The parser rejects the stream; pinned so the scanner keeps the scalar
    // unkeyed.
    assert_tokens(
        "[a]:b: c\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a" 0:1@1..2
        FlowSequenceEnd 0:2@2
        Scalar plain ":b" 0:3@3..5
        Value 0:5@5
        Scalar plain "c" 0:7@7..8
        BlockEnd 1:0@9
        StreamEnd 1:0@9
        "##,
    );
}

/// A flow collection after an earlier one scans the same as it would alone.
#[test]
fn a_second_flow_collection_starts_fresh() {
    assert_tokens(
        "[a]\n[b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a" 0:1@1..2
        FlowSequenceEnd 0:2@2
        FlowSequenceStart 1:0@4
        Scalar plain "b" 1:1@5..6
        FlowSequenceEnd 1:2@6
        StreamEnd 2:0@8
        "##,
    );

    assert_tokens(
        "{a: [b]}\n",
        r##"
        StreamStart 0:0@0
        FlowMappingStart 0:0@0
        Key 0:1@1
        Scalar plain "a" 0:1@1..2
        Value 0:2@2
        FlowSequenceStart 0:4@4
        Scalar plain "b" 0:5@5..6
        FlowSequenceEnd 0:6@6
        FlowMappingEnd 0:7@7
        StreamEnd 1:0@9
        "##,
    );
}

/// A collection that closed earlier does not lend its adjacent-value state to
/// the next one: a leading `:b` there is the scalar `:b`, as it is alone.
#[test]
fn a_closed_flow_collection_does_not_leak_its_adjacent_value_state() {
    assert_tokens(
        "[a]\n[:b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Scalar plain "a" 0:1@1..2
        FlowSequenceEnd 0:2@2
        FlowSequenceStart 1:0@4
        Scalar plain ":b" 1:1@5..7
        FlowSequenceEnd 1:3@7
        StreamEnd 2:0@9
        "##,
    );

    assert_tokens(
        "a: [x]\nb: [:y]\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        FlowSequenceStart 0:3@3
        Scalar plain "x" 0:4@4..5
        FlowSequenceEnd 0:5@5
        Key 1:0@7
        Scalar plain "b" 1:0@7..8
        Value 1:1@8
        FlowSequenceStart 1:3@10
        Scalar plain ":y" 1:4@11..13
        FlowSequenceEnd 1:6@13
        BlockEnd 2:0@15
        StreamEnd 2:0@15
        "##,
    );

    // Inside one collection the state still carries to the next token.
    assert_tokens(
        "[[a]:b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        FlowSequenceStart 0:1@1
        Scalar plain "a" 0:2@2..3
        FlowSequenceEnd 0:3@3
        Value 0:4@4
        Scalar plain "b" 0:5@5..6
        FlowSequenceEnd 0:6@6
        StreamEnd 1:0@8
        "##,
    );
}

// -- Documents --

/// `---` and `...` emit `DocumentStart` and `DocumentEnd` at column 0.
#[test]
fn explicit_document_markers() {
    assert_tokens(
        "---\na\n...\n",
        r##"
        StreamStart 0:0@0
        DocumentStart 0:0@0
        Scalar plain "a" 1:0@4..5
        DocumentEnd 2:0@6
        StreamEnd 3:0@10
        "##,
    );
}

/// Each `%` line emits one `Directive` with the text after the `%`.
#[test]
fn directives_come_before_the_document_start() {
    assert_tokens(
        "%YAML 1.2\n%TAG !e! tag:example.com,2000:\n---\na\n",
        r##"
        StreamStart 0:0@0
        Directive "YAML 1.2" 0:0@0
        Directive "TAG !e! tag:example.com,2000:" 1:0@10
        DocumentStart 2:0@41
        Scalar plain "a" 3:0@45..46
        StreamEnd 4:0@47
        "##,
    );
}

/// A `---` starts the next document after an implicit one, and two markers in a
/// row make an empty document.
#[test]
fn several_documents_in_one_stream() {
    assert_tokens(
        "a\n---\nb\n",
        r##"
        StreamStart 0:0@0
        Scalar plain "a" 0:0@0..1
        DocumentStart 1:0@2
        Scalar plain "b" 2:0@6..7
        StreamEnd 3:0@8
        "##,
    );

    assert_tokens(
        "---\n---\n",
        r##"
        StreamStart 0:0@0
        DocumentStart 0:0@0
        DocumentStart 1:0@4
        StreamEnd 2:0@8
        "##,
    );
}

/// A `---` or `...` after block content first emits the `BlockEnd` tokens for
/// every open level.
#[test]
fn a_document_marker_closes_every_open_level() {
    assert_tokens(
        "a: b\n---\nc\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar plain "b" 0:3@3..4
        BlockEnd 1:0@5
        DocumentStart 1:0@5
        Scalar plain "c" 2:0@9..10
        StreamEnd 3:0@11
        "##,
    );

    assert_tokens(
        "- a\n...\n- b\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        Scalar plain "a" 0:2@2..3
        BlockEnd 1:0@4
        DocumentEnd 1:0@4
        BlockSequenceStart 2:0@8
        BlockEntry 2:0@8
        Scalar plain "b" 2:2@10..11
        BlockEnd 3:0@12
        StreamEnd 3:0@12
        "##,
    );
}

/// After `...` (with a comment) a directive may start the next document.
#[test]
fn a_document_end_reopens_the_directive_window() {
    assert_tokens(
        "a: b\n... # c\n%YAML 1.2\n---\nc\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar plain "b" 0:3@3..4
        BlockEnd 1:0@5
        DocumentEnd 1:0@5
        Directive "YAML 1.2" 2:0@13
        DocumentStart 3:0@23
        Scalar plain "c" 4:0@27..28
        StreamEnd 5:0@29
        "##,
    );
}

/// A scalar, a flow collection or a block scalar may sit on the `---` line.
#[test]
fn content_may_follow_the_document_start_on_its_line() {
    assert_tokens(
        "--- a\n",
        r##"
        StreamStart 0:0@0
        DocumentStart 0:0@0
        Scalar plain "a" 0:4@4..5
        StreamEnd 1:0@6
        "##,
    );

    assert_tokens(
        "--- [a]\n",
        r##"
        StreamStart 0:0@0
        DocumentStart 0:0@0
        FlowSequenceStart 0:4@4
        Scalar plain "a" 0:5@5..6
        FlowSequenceEnd 0:6@6
        StreamEnd 1:0@8
        "##,
    );

    assert_tokens(
        "--- |\n  x\n",
        r##"
        StreamStart 0:0@0
        DocumentStart 0:0@0
        Scalar literal "x\n" 0:4@4..10
        StreamEnd 2:0@10
        "##,
    );
}

/// The `---` line ban on block collections ends with its line.
#[test]
fn a_block_collection_may_start_on_the_line_after_the_document_start() {
    assert_tokens(
        "---\na: b\n",
        r##"
        StreamStart 0:0@0
        DocumentStart 0:0@0
        BlockMappingStart 1:0@4
        Key 1:0@4
        Scalar plain "a" 1:0@4..5
        Value 1:1@5
        Scalar plain "b" 1:3@7..8
        BlockEnd 2:0@9
        StreamEnd 2:0@9
        "##,
    );
}

/// `---` and `...` away from column 0 are ordinary plain scalars.
#[test]
fn an_indented_marker_is_a_plain_scalar() {
    assert_tokens(
        "key: ...\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "key" 0:0@0..3
        Value 0:3@3
        Scalar plain "..." 0:5@5..8
        BlockEnd 1:0@9
        StreamEnd 1:0@9
        "##,
    );

    assert_tokens(
        "- ---\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        Scalar plain "---" 0:2@2..5
        BlockEnd 1:0@6
        StreamEnd 1:0@6
        "##,
    );
}

/// A plain scalar folding over lines stops at a `---` line.
#[test]
fn a_document_marker_ends_a_multi_line_plain_scalar() {
    assert_tokens(
        "a\nb\n---\n",
        r##"
        StreamStart 0:0@0
        Scalar plain "a b" 0:0@0..3
        DocumentStart 2:0@4
        StreamEnd 3:0@8
        "##,
    );
}

/// A leading BOM is skipped: columns start at 0 after it, offsets keep counting
/// its three bytes.
#[test]
fn a_byte_order_mark_is_skipped_but_counted_in_offsets() {
    assert_tokens(
        "\u{feff}a: b\n",
        r##"
        StreamStart 0:0@3
        BlockMappingStart 0:0@3
        Key 0:0@3
        Scalar plain "a" 0:0@3..4
        Value 0:1@4
        Scalar plain "b" 0:3@6..7
        BlockEnd 1:0@8
        StreamEnd 1:0@8
        "##,
    );
}

// -- Node properties --

/// An anchor or alias emits its name without the `&` or `*`, and carries no end
/// offset.
#[test]
fn an_anchor_and_an_alias() {
    assert_tokens(
        "&a b\n",
        r##"
        StreamStart 0:0@0
        Anchor "a" 0:0@0
        Scalar plain "b" 0:3@3..4
        StreamEnd 1:0@5
        "##,
    );

    assert_tokens(
        "*a\n",
        r##"
        StreamStart 0:0@0
        Alias "a" 0:0@0
        StreamEnd 1:0@3
        "##,
    );
}

/// A property with no node after it (an empty node) emits just the property.
#[test]
fn a_property_may_stand_alone() {
    assert_tokens(
        "&a\n",
        r##"
        StreamStart 0:0@0
        Anchor "a" 0:0@0
        StreamEnd 1:0@3
        "##,
    );

    assert_tokens(
        "!t\n",
        r##"
        StreamStart 0:0@0
        Tag "!t" 0:0@0
        StreamEnd 1:0@3
        "##,
    );

    assert_tokens(
        "- &a\n- b\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        Anchor "a" 0:2@2
        BlockEntry 1:0@5
        Scalar plain "b" 1:2@7..8
        BlockEnd 2:0@9
        StreamEnd 2:0@9
        "##,
    );
}

/// Every tag form keeps its handle: `!x`, `!!x`, `!h!x`, the verbatim `!<...>`
/// and the bare `!`.
#[test]
fn tags_keep_their_handle() {
    assert_tokens(
        "!x a\n",
        r##"
        StreamStart 0:0@0
        Tag "!x" 0:0@0
        Scalar plain "a" 0:3@3..4
        StreamEnd 1:0@5
        "##,
    );

    assert_tokens(
        "!!str a\n",
        r##"
        StreamStart 0:0@0
        Tag "!!str" 0:0@0
        Scalar plain "a" 0:6@6..7
        StreamEnd 1:0@8
        "##,
    );

    assert_tokens(
        "!e!foo a\n",
        r##"
        StreamStart 0:0@0
        Tag "!e!foo" 0:0@0
        Scalar plain "a" 0:7@7..8
        StreamEnd 1:0@9
        "##,
    );

    assert_tokens(
        "!<tag:x> a\n",
        r##"
        StreamStart 0:0@0
        Tag "!<tag:x>" 0:0@0
        Scalar plain "a" 0:9@9..10
        StreamEnd 1:0@11
        "##,
    );

    assert_tokens(
        "! a\n",
        r##"
        StreamStart 0:0@0
        Tag "!" 0:0@0
        Scalar plain "a" 0:2@2..3
        StreamEnd 1:0@4
        "##,
    );
}

/// In a flow collection a tag ends at `,`, so a bare `!` and `!h!x` scan there
/// too.
#[test]
fn a_tag_in_a_flow_collection_stops_at_a_flow_indicator() {
    assert_tokens(
        "[!, !a!b c]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Tag "!" 0:1@1
        FlowEntry 0:2@2
        Tag "!a!b" 0:4@4
        Scalar plain "c" 0:9@9..10
        FlowSequenceEnd 0:10@10
        StreamEnd 1:0@12
        "##,
    );
}

/// A property at the end of a line belongs to the block collection on the next
/// line.
#[test]
fn a_property_before_a_nested_block_collection() {
    assert_tokens(
        "- !t\n  a: b\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        Tag "!t" 0:2@2
        BlockMappingStart 1:2@7
        Key 1:2@7
        Scalar plain "a" 1:2@7..8
        Value 1:3@8
        Scalar plain "b" 1:5@10..11
        BlockEnd 2:0@12
        BlockEnd 2:0@12
        StreamEnd 2:0@12
        "##,
    );

    assert_tokens(
        "key: &x\n  a: b\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "key" 0:0@0..3
        Value 0:3@3
        Anchor "x" 0:5@5
        BlockMappingStart 1:2@10
        Key 1:2@10
        Scalar plain "a" 1:2@10..11
        Value 1:3@11
        Scalar plain "b" 1:5@13..14
        BlockEnd 2:0@15
        BlockEnd 2:0@15
        StreamEnd 2:0@15
        "##,
    );
}

// -- Scalars --

/// A quoted scalar's span starts at the opening quote and its end offset is
/// past the closing one, across folded lines too.
#[test]
fn quoted_scalars_span_their_quotes() {
    assert_tokens(
        "'a b'\n",
        r##"
        StreamStart 0:0@0
        Scalar single "a b" 0:0@0..5
        StreamEnd 1:0@6
        "##,
    );

    assert_tokens(
        "\"a\nb\"\n",
        r##"
        StreamStart 0:0@0
        Scalar double "a b" 0:0@0..5
        StreamEnd 2:0@6
        "##,
    );

    assert_tokens(
        "'a\n\n  b'\n",
        r##"
        StreamStart 0:0@0
        Scalar single "a\nb" 0:0@0..8
        StreamEnd 3:0@9
        "##,
    );
}

/// A plain scalar's end offset excludes trailing blanks and the folded line
/// break, even across lines.
#[test]
fn a_plain_scalar_ends_at_its_last_content_character() {
    assert_tokens(
        "a   \n",
        r##"
        StreamStart 0:0@0
        Scalar plain "a" 0:0@0..1
        StreamEnd 1:0@5
        "##,
    );

    assert_tokens(
        "a\n  b\n",
        r##"
        StreamStart 0:0@0
        Scalar plain "a b" 0:0@0..5
        StreamEnd 2:0@6
        "##,
    );

    assert_tokens(
        "a: b\n  c\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar plain "b c" 0:3@3..8
        BlockEnd 2:0@9
        StreamEnd 2:0@9
        "##,
    );
}

/// `:` not followed by a blank and `#` not preceded by one stay in the plain
/// scalar.
#[test]
fn a_colon_or_hash_inside_a_plain_scalar_is_content() {
    assert_tokens(
        "a:b\n",
        r##"
        StreamStart 0:0@0
        Scalar plain "a:b" 0:0@0..3
        StreamEnd 1:0@4
        "##,
    );

    assert_tokens(
        "a#b\n",
        r##"
        StreamStart 0:0@0
        Scalar plain "a#b" 0:0@0..3
        StreamEnd 1:0@4
        "##,
    );

    assert_tokens(
        "key: url://x#y\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "key" 0:0@0..3
        Value 0:3@3
        Scalar plain "url://x#y" 0:5@5..14
        BlockEnd 1:0@15
        StreamEnd 1:0@15
        "##,
    );
}

/// A ` #` ends the plain scalar and starts a comment.
#[test]
fn a_hash_after_a_blank_ends_a_plain_scalar() {
    assert_tokens(
        "a #b\n",
        r##"
        StreamStart 0:0@0
        Scalar plain "a" 0:0@0..1
        StreamEnd 1:0@5
        "##,
    );
}

/// A block scalar's span starts at its `|` or `>`, and its end offset reaches
/// the start of the next node's line.
#[test]
fn block_scalars_end_at_the_next_node() {
    assert_tokens(
        "- |\n  lit\n- >-\n  fold\n  ed\n- c\n",
        r##"
        StreamStart 0:0@0
        BlockSequenceStart 0:0@0
        BlockEntry 0:0@0
        Scalar literal "lit\n" 0:2@2..10
        BlockEntry 2:0@10
        Scalar folded "fold ed" 2:2@12..27
        BlockEntry 5:0@27
        Scalar plain "c" 5:2@29..30
        BlockEnd 6:0@31
        StreamEnd 6:0@31
        "##,
    );

    assert_tokens(
        "a: >\n  x\nb: c\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar folded "x\n" 0:3@3..9
        Key 2:0@9
        Scalar plain "b" 2:0@9..10
        Value 2:1@10
        Scalar plain "c" 2:3@12..13
        BlockEnd 3:0@14
        StreamEnd 3:0@14
        "##,
    );
}

/// An indentation indicator counts from the parent's indent, keep chomping
/// holds trailing breaks, a header comment is skipped.
#[test]
fn block_scalar_headers() {
    assert_tokens(
        "a: |2\n   x\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar literal " x\n" 0:3@3..11
        BlockEnd 2:0@11
        StreamEnd 2:0@11
        "##,
    );

    assert_tokens(
        "a: |+\n  x\n\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar literal "x\n\n" 0:3@3..11
        BlockEnd 3:0@11
        StreamEnd 3:0@11
        "##,
    );

    assert_tokens(
        "a: | # c\n  x\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar literal "x\n" 0:3@3..13
        BlockEnd 2:0@13
        StreamEnd 2:0@13
        "##,
    );
}

// -- Comments --

/// With comment recording on, every comment is kept with the position of its
/// `#`, and none becomes a token.
#[test]
fn comments_are_recorded_in_block_context() {
    assert_tokens(
        "# top\na: b # trailing\n# own line\n  # indented\nc: d\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 1:0@6
        Key 1:0@6
        Scalar plain "a" 1:0@6..7
        Value 1:1@7
        Scalar plain "b" 1:3@9..10
        Key 4:0@46
        Scalar plain "c" 4:0@46..47
        Value 4:1@47
        Scalar plain "d" 4:3@49..50
        BlockEnd 5:0@51
        StreamEnd 5:0@51
        "##,
    );

    assert_comments(
        "# top\na: b # trailing\n# own line\n  # indented\nc: d\n",
        r##"
        0:0@0 "top"
        1:5@11 "trailing"
        2:0@22 "own line"
        3:2@35 "indented"
        "##,
    );
}

/// Comments inside and after a flow collection are recorded too.
#[test]
fn comments_are_recorded_in_flow_context() {
    assert_comments(
        "[a, # one\n b] # two\n",
        r##"
        0:4@4 "one"
        1:4@14 "two"
        "##,
    );
}

/// A comment's text loses the `#`, one space after it and its trailing blanks;
/// other leading spaces stay.
#[test]
fn comment_text_drops_one_leading_space_and_trailing_blanks() {
    assert_comments(
        "#\n#  spaced  \n",
        r##"
        0:0@0 ""
        1:0@2 " spaced"
        "##,
    );
}

/// A `#` line inside a block scalar is content, and only the comment after it
/// is recorded.
#[test]
fn a_hash_inside_a_block_scalar_is_content() {
    assert_tokens(
        "a: |\n  # not a comment\n# after\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar literal "# not a comment\n" 0:3@3..23
        BlockEnd 3:0@31
        StreamEnd 3:0@31
        "##,
    );

    assert_comments(
        "a: |\n  # not a comment\n# after\n",
        r##"
        2:0@23 "after"
        "##,
    );
}

/// The comment on a block scalar's header line is skipped by the block scalar
/// scan and not recorded.
#[test]
fn a_comment_in_a_block_scalar_header_is_not_recorded() {
    // The round-trip path keeps it through the block scalar's source slice
    // instead, whose end offset covers the header line.
    assert_comments(
        "a: | # c\n  x\n",
        r##"
        "##,
    );
}

/// A tab is whitespace before a comment.
#[test]
fn a_comment_may_follow_a_tab() {
    assert_comments(
        "- a\t# c\n",
        r##"
        0:4@4 "c"
        "##,
    );
}

// -- Tabs --

/// A tab is valid separation before a scalar value, inline or at the start of a
/// continuation line.
#[test]
fn a_tab_may_separate_a_value() {
    assert_tokens(
        "a:\tb\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar plain "b" 0:3@3..4
        BlockEnd 1:0@5
        StreamEnd 1:0@5
        "##,
    );

    assert_tokens(
        "foo:\n \tbar\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "foo" 0:0@0..3
        Value 0:3@3
        Scalar plain "bar" 1:2@7..10
        BlockEnd 2:0@11
        StreamEnd 2:0@11
        "##,
    );

    // The plain value reads past its own line break, so the tab before it must
    // not count against the `?` on the next line.
    assert_tokens(
        "a:\tb\n? c\n: d\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar plain "b" 0:3@3..4
        Key explicit 1:0@5
        Scalar plain "c" 1:2@7..8
        Value 2:0@9
        Scalar plain "d" 2:2@11..12
        BlockEnd 3:0@13
        StreamEnd 3:0@13
        "##,
    );
}

/// A tab on an otherwise blank line does not count against the node on the next
/// line.
#[test]
fn a_tab_on_a_blank_line_does_not_indent_the_next_line() {
    assert_tokens(
        "a: 1\n\t\nb: 2\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar plain "1" 0:3@3..4
        Key 2:0@7
        Scalar plain "b" 2:0@7..8
        Value 2:1@8
        Scalar plain "2" 2:3@10..11
        BlockEnd 3:0@12
        StreamEnd 3:0@12
        "##,
    );

    assert_tokens(
        "\t\n? a\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 1:0@2
        Key explicit 1:0@2
        Scalar plain "a" 1:2@4..5
        BlockEnd 2:0@6
        StreamEnd 2:0@6
        "##,
    );
}

/// A tab before a key, a `-` entry or a `?` cannot indent the collection that
/// node opens.
#[test]
fn a_tab_cannot_indent_a_block_node() {
    assert_eq!(
        error("foo:\n \tbar: 1\n"),
        "1:2@7 a tab cannot be used for indentation"
    );

    assert_eq!(
        error("a:\n\t\"b\": c\n"),
        "1:1@4 a tab cannot be used for indentation"
    );

    assert_eq!(
        error("-\t- a\n"),
        "0:2@2 a tab cannot be used for indentation"
    );

    assert_eq!(
        error("\t? a\n"),
        "0:1@1 a tab cannot be used for indentation"
    );

    assert_eq!(
        error("?\ta\n"),
        "0:1@1 a tab cannot be used for indentation"
    );

    // A key that starts with a property is reported at its `:`, not at the key
    // like the others.
    assert_eq!(
        error("\t&a k: v\n"),
        "0:5@5 a tab cannot be used for indentation"
    );
}

/// Inside a flow collection a tab cannot open a content line, whether at the
/// token level or inside a folding plain scalar.
#[test]
fn a_tab_cannot_indent_a_flow_line() {
    assert_eq!(
        error("[\n\tfoo]\n"),
        "1:0@2 a tab cannot be used for indentation"
    );

    assert_eq!(
        error("key: [a\n\tb]\n"),
        "1:1@9 a tab cannot be used for indentation"
    );

    // A tab before a closing bracket only pads, so the indent rule fires
    // instead.
    assert_eq!(
        error("key: [\n\t]\n"),
        "1:1@8 flow content must be indented more than its block context"
    );
}

/// An empty line of a block scalar with no content may not hold a tab where the
/// indentation goes.
#[test]
fn a_tab_cannot_indent_an_empty_block_scalar_line() {
    assert_eq!(
        error("foo: |\n\t\nbar: 1\n"),
        "1:0@7 a tab cannot be used for indentation"
    );
}

// -- Rejections --

/// A flow collection still open at the end of input is rejected there.
#[test]
fn an_unclosed_flow_collection_is_rejected_at_the_end() {
    assert_eq!(
        error("[a"),
        "0:2@2 unclosed flow collection at end of input"
    );
}

/// A `---` at column 0 inside a flow collection is rejected.
#[test]
fn a_document_marker_inside_a_flow_collection_is_rejected() {
    assert_eq!(
        error("[\n---\n]\n"),
        "1:0@2 a document marker is not allowed inside a flow collection"
    );
}

/// In a flow sequence an implicit key and its `:` share a line; a quoted key is
/// reported at the `:`, a plain one at the key.
#[test]
fn a_flow_sequence_pair_key_must_be_on_one_line() {
    assert_eq!(
        error("[\"a\"\n:b]\n"),
        "1:0@5 the implicit key of a flow sequence pair must be on one line"
    );

    assert_eq!(
        error("[a\n: b]\n"),
        "0:1@1 the implicit key of a flow sequence pair must be on one line"
    );
}

/// In a flow mapping a plain key may run over lines, also behind its anchor or
/// tag: the `:` pairs it like any node in front of it.
#[test]
fn a_flow_mapping_key_behind_properties_may_span_lines() {
    assert_tokens(
        "{&x !t m\n  n: v}\n",
        r##"
        StreamStart 0:0@0
        FlowMappingStart 0:0@0
        Anchor "x" 0:1@1
        Tag "!t" 0:4@4
        Scalar plain "m n" 0:7@7..12
        Value 1:3@12
        Scalar plain "v" 1:5@14..15
        FlowMappingEnd 1:6@15
        StreamEnd 2:0@17
        "##,
    );
}

/// Behind properties the rules for what is no key stay as they are: a flow
/// sequence pair needs its key on one line, and a value that runs into the
/// next key misses its comma.
#[test]
fn properties_do_not_make_a_key_of_other_multi_line_text() {
    assert_eq!(
        error("[&x m\n  n: v]\n"),
        "1:3@9 the implicit key of a flow sequence pair must be on one line"
    );

    assert_eq!(
        error("{a: &x b\n  c: d}\n"),
        "0:7@7 missing ',' between flow collection entries"
    );

    assert_eq!(
        error("{\"a\": &x b\n  c: d}\n"),
        "0:9@9 missing ',' between flow collection entries"
    );
}

/// The one-line rule for a pair key counts from where the key ends: a nested
/// collection that closes on a later line may still be a key there.
#[test]
fn a_flow_sequence_pair_key_is_measured_at_the_line_it_ends_on() {
    assert_tokens(
        "[\n[a]: b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        FlowSequenceStart 1:0@2
        Scalar plain "a" 1:1@3..4
        FlowSequenceEnd 1:2@4
        Value 1:3@5
        Scalar plain "b" 1:5@7..8
        FlowSequenceEnd 1:6@8
        StreamEnd 2:0@10
        "##,
    );

    assert_tokens(
        "[\n*x : b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Alias "x" 1:0@2
        Value 1:3@5
        Scalar plain "b" 1:5@7..8
        FlowSequenceEnd 1:6@8
        StreamEnd 2:0@10
        "##,
    );

    assert_tokens(
        "[\n\"a\" : b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Key 1:0@2
        Scalar double "a" 1:0@2..5
        Value 1:4@6
        Scalar plain "b" 1:6@8..9
        FlowSequenceEnd 1:7@9
        StreamEnd 2:0@11
        "##,
    );

    assert_tokens(
        "[\na : b]\n",
        r##"
        StreamStart 0:0@0
        FlowSequenceStart 0:0@0
        Key 1:0@2
        Scalar plain "a" 1:0@2..3
        Value 1:2@4
        Scalar plain "b" 1:4@6..7
        FlowSequenceEnd 1:5@7
        StreamEnd 2:0@9
        "##,
    );
}

/// A lone `-` cannot start a plain scalar inside a flow collection.
#[test]
fn a_bare_dash_in_a_flow_collection_is_rejected() {
    assert_eq!(
        error("[-]\n"),
        "0:1@1 a plain scalar cannot be a bare '-' here"
    );
}

/// A `#` straight after a token is neither content nor a comment, in flow and
/// block context.
#[test]
fn a_hash_must_follow_a_blank() {
    assert_eq!(
        error("[a,#b]\n"),
        "0:3@3 a comment must be preceded by whitespace"
    );

    assert_eq!(
        error("\"a\"#b\n"),
        "0:3@3 a comment must be preceded by whitespace"
    );
}

/// `@` and the backtick are reserved, in block and flow context.
#[test]
fn reserved_indicators_cannot_start_a_plain_scalar() {
    assert_eq!(
        error("@a\n"),
        "0:0@0 '@' is a reserved indicator and cannot start a plain scalar"
    );

    assert_eq!(
        error("[@a]\n"),
        "0:1@1 '@' is a reserved indicator and cannot start a plain scalar"
    );

    assert_eq!(
        error("[`a]\n"),
        "0:1@1 '`' is a reserved indicator and cannot start a plain scalar"
    );
}

/// `|` and `>` open a block scalar, which a flow collection cannot hold, and
/// no indicator starts a plain scalar.
#[test]
fn block_scalar_indicators_cannot_start_a_plain_scalar_in_flow() {
    assert_eq!(
        error("[|a]\n"),
        "0:1@1 '|' cannot start a plain scalar in a flow collection; quote the text"
    );

    assert_eq!(
        error("{a: >\n  b}\n"),
        "0:4@4 '>' cannot start a plain scalar in a flow collection; quote the text"
    );
}

/// In block context a `,` cannot start a plain scalar.
#[test]
fn a_plain_scalar_cannot_start_with_a_comma() {
    assert_eq!(error(",a\n"), "0:0@0 a plain scalar cannot start with ','");
}

/// After a quoted scalar or a closed flow collection only a comment, a `:` or
/// the line end may follow.
#[test]
fn content_after_a_complete_block_node_is_rejected() {
    assert_eq!(
        error("\"x\" junk\n"),
        "0:3@3 unexpected content after quoted scalar"
    );

    assert_eq!(
        error("{a: b}junk\n"),
        "0:6@6 unexpected content after flow collection"
    );
}

/// A block mapping or sequence cannot begin on the `---` line.
#[test]
fn a_block_collection_cannot_start_on_the_document_start_line() {
    assert_eq!(
        error("--- a: b\n"),
        "0:5@5 a block collection cannot start on the same line as ---"
    );

    assert_eq!(
        error("--- - a\n"),
        "0:4@4 a block collection cannot start on the same line as ---"
    );
}

/// A node after `...` on its line is rejected at the marker.
#[test]
fn only_a_comment_may_follow_a_document_end() {
    assert_eq!(
        error("... x\n"),
        "0:0@0 unexpected content after document-end marker (...)"
    );
}

/// A directive inside an open document (no `...` before it) is rejected.
#[test]
fn a_directive_after_content_is_rejected() {
    assert_eq!(
        error("a: b\n%YAML 1.2\n---\n"),
        "1:0@5 a directive must start the stream or follow a document-end marker (...)"
    );
}

/// A closing bracket with nothing open, or of the other kind, is rejected at
/// the bracket.
#[test]
fn a_closing_bracket_must_match_an_open_collection() {
    assert_eq!(
        error("]\n"),
        "0:0@0 unexpected ']' with no open flow collection"
    );

    assert_eq!(
        error("}\n"),
        "0:0@0 unexpected '}' with no open flow collection"
    );

    assert_eq!(
        error("[a}\n"),
        "0:2@2 mismatched flow collection: '}' cannot close a '['"
    );

    assert_eq!(
        error("{a]\n"),
        "0:2@2 mismatched flow collection: ']' cannot close a '{'"
    );
}

/// A leading or repeated comma is rejected at the stray comma.
#[test]
fn an_empty_flow_entry_is_rejected() {
    assert_eq!(error("[, a]\n"), "0:1@1 empty flow entry (stray ',')");

    assert_eq!(error("[a, , b]\n"), "0:4@4 empty flow entry (stray ',')");

    // A new collection starts with no value, even when its enclosing entry
    // already has a key.
    assert_eq!(error("{a: [, b]}\n"), "0:5@5 empty flow entry (stray ',')");
}

/// A bare `?` or `:` is an entry with an empty key, so a comma can follow it.
#[test]
fn a_comma_follows_an_entry_of_only_an_indicator() {
    for input in ["{? , b: 1}\n", "{: , b: 1}\n", "[? , a]\n", "[: , a]\n"] {
        render_stream(&mut Scanner::new(input)).expect("scans cleanly");
    }

    // The comma behind that one still has no entry in front of it.
    assert_eq!(error("[? , , a]\n"), "0:5@5 empty flow entry (stray ',')");

    assert_eq!(error("{: , , a}\n"), "0:5@5 empty flow entry (stray ',')");
}

/// A `-` entry cannot follow a key's `:` or a property on the same line.
#[test]
fn a_block_sequence_cannot_start_inline() {
    assert_eq!(
        error("key: - a\n"),
        "0:5@5 a block sequence cannot start on the same line as its mapping key"
    );

    assert_eq!(
        error("&a - x\n"),
        "0:3@3 a block sequence entry cannot follow an anchor or tag on the same line"
    );
}

/// A `-` deeper than its sequence after a closed mapping is a mis-indented
/// item.
#[test]
fn a_sequence_entry_indented_past_its_sequence_is_rejected() {
    assert_eq!(
        error("- key: value\n - item\n"),
        "1:1@14 a sequence entry is indented past its sequence"
    );
}

/// A property at or before a pending value's key indent is rejected when no key
/// follows it on its line.
#[test]
fn a_property_at_its_mapping_key_indent_must_start_a_key() {
    assert_eq!(
        error("a:\n&x\n"),
        "1:0@3 a node property must be indented past its mapping key"
    );

    assert_eq!(
        error("key: &x\n!!map\n  a: b\n"),
        "1:0@8 a node property must be indented past its mapping key"
    );

    assert_eq!(
        error("seq:\n&anchor\n- a\n"),
        "1:0@5 a node property must be indented past its mapping key"
    );

    // A quoted key leaves its value pending just like a plain one.
    assert_eq!(
        error("\"a\":\n&x\n"),
        "1:0@5 a node property must be indented past its mapping key"
    );

    // So does the `:` of a key that was already complete, here a flow
    // collection.
    assert_eq!(
        error("[a]:\n&x\n"),
        "1:0@5 a node property must be indented past its mapping key"
    );
}

/// A scalar, alias or flow collection at or before a pending value's key indent
/// is rejected when it is not the next key.
#[test]
fn a_value_at_its_mapping_key_indent_must_be_a_key() {
    for (input, position) in [
        ("a:\nb\n", "1:0@3"),
        ("a:\n\"b\"\n", "1:0@3"),
        ("a:\n'b'\n", "1:0@3"),
        ("a:\n*b\n", "1:0@3"),
        ("a:\n[b]\n", "1:0@3"),
        ("a:\n{b: c}", "1:0@3"),
        // Rejected where it starts, not where its line ends.
        ("a:\n[b,\n c]\n", "1:0@3"),
        // A property on the key's line leaves the value pending.
        ("a: &x\nb\n", "1:0@6"),
        // A `?` and a `-` wait for their node the same way.
        ("?\n\"a\"\n", "1:0@2"),
        ("a:\n-\nb\n", "2:0@5"),
        // Past the outer key, but not past its own.
        ("a:\n  b:\n  c\n", "2:2@10"),
    ] {
        assert_eq!(
            error(input),
            format!(
                "{position} a value must be indented past its mapping key \
                 (a key needs a ':' on the same line)"
            ),
            "{input:?}"
        );
    }
}

/// A flow collection at the key's indent that grows past the key length limit
/// gives its tokens away instead of holding them all until its line ends, and
/// is still rejected there, as a value or as an overlong key.
#[test]
fn a_long_value_at_its_mapping_key_indent_is_not_buffered() {
    let long = "x, ".repeat(5_000);

    let input = format!("k:\n[{long}x]\n");
    let mut scanner = Scanner::new(&input);
    let mut most_queued = 0;
    let rejected = loop {
        match scanner.next_token() {
            Ok(_) => most_queued = most_queued.max(scanner.tokens.len()),
            Err(error) => break error,
        }
    };
    assert!(most_queued < 2_000, "{most_queued} tokens queued");
    assert!(rejected.message.starts_with("a value must be indented"));
    assert_eq!((rejected.span.line, rejected.span.column), (1, 0));

    assert!(error(&format!("k:\n[{long}x]: 1\n")).starts_with("1:0@3 an implicit"));
}

/// The same property rule holds for the node of a `?` and of a `-`.
#[test]
fn a_property_at_an_explicit_key_or_entry_must_start_a_key() {
    for (input, position) in [("?\n&x a\n", "1:0@2"), ("a:\n-\n&x b\n", "2:0@5")] {
        assert_eq!(
            error(input),
            format!("{position} a node property must be indented past its mapping key"),
            "{input:?}"
        );
    }
}

/// A `&` or `*` with no name character after it is rejected.
#[test]
fn an_anchor_or_alias_needs_a_name() {
    assert_eq!(error("&\n"), "0:0@0 expected anchor name");

    assert_eq!(error("& a\n"), "0:0@0 expected anchor name");

    assert_eq!(error("*\n"), "0:0@0 expected alias name");
}

/// A verbatim tag needs its `>` before any blank, and something between the
/// brackets.
#[test]
fn a_verbatim_tag_must_be_closed_and_not_empty() {
    assert_eq!(
        error("!<foo\n"),
        "0:0@0 unterminated verbatim tag: expected '>'"
    );

    assert_eq!(
        error("!<foo bar>\n"),
        "0:0@0 unterminated verbatim tag: expected '>'"
    );

    assert_eq!(error("!<>\n"), "0:0@0 a verbatim tag must not be empty");
}

/// A raw control character fails the scan up front, pointing at the character.
#[test]
fn a_control_character_is_rejected_before_any_token() {
    assert_eq!(
        error("a\u{1}\n"),
        "0:1@1 disallowed control character U+0001"
    );

    // The whole input is checked before the first token, so not even
    // `StreamStart` is queued.
    let mut scanner = Scanner::new("a\u{1}\n");
    assert!(scanner.next_token().is_err());
    assert!(scanner.tokens.is_empty());
}

/// A quoted scalar or escape that runs into the end of input is rejected at the
/// opening quote.
#[test]
fn an_unterminated_quoted_scalar_is_rejected() {
    assert_eq!(error("'a\n"), "0:0@0 unterminated single-quoted scalar");

    assert_eq!(error("\"a\n"), "0:0@0 unterminated double-quoted scalar");

    assert_eq!(error("\"a\\"), "0:0@0 unterminated escape sequence");
}

/// A `---` line inside a quoted scalar is rejected, after a fold or an escaped
/// break.
#[test]
fn a_document_marker_inside_a_quoted_scalar_is_rejected() {
    assert_eq!(
        error("'a\n---\n'\n"),
        "0:0@0 a document marker cannot appear inside a quoted scalar"
    );

    assert_eq!(
        error("\"a\n---\n\"\n"),
        "0:0@0 a document marker cannot appear inside a quoted scalar"
    );

    assert_eq!(
        error("\"a\\\n--- b\"\n"),
        "0:0@0 a document marker cannot appear inside a quoted scalar"
    );
}

/// A quoted scalar's continuation line must be indented past its block
/// (test-suite case `QB6E`), after an escaped break too.
#[test]
fn a_quoted_continuation_line_must_be_indented() {
    assert_eq!(
        error("a: 'b\nc'\n"),
        "1:0@6 a multi-line quoted scalar must be indented past its block context"
    );

    assert_eq!(
        error("a: \"b\nc\"\n"),
        "1:0@6 a multi-line quoted scalar must be indented past its block context"
    );

    assert_eq!(
        error("a: \"b\\\nc\"\n"),
        "1:0@7 a multi-line quoted scalar must be indented past its block context"
    );
}

/// An escaped break in a double-quoted scalar joins the lines; each empty line
/// after it is a line feed.
#[test]
fn an_escaped_line_break_joins_the_next_line() {
    assert_tokens(
        "\"a\\\nb\"\n",
        r##"
        StreamStart 0:0@0
        Scalar double "ab" 0:0@0..6
        StreamEnd 2:0@7
        "##,
    );

    assert_tokens(
        "a: \"b\\\n\n  c\"\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar double "b\nc" 0:3@3..12
        BlockEnd 3:0@13
        StreamEnd 3:0@13
        "##,
    );
}

/// A tab-only line after an escaped break becomes a space, unlike an empty or
/// space-only line.
#[test]
fn a_tab_padded_line_after_an_escaped_break_folds_to_a_space() {
    // This pins a bug: the spec reads the tab-only line as an empty line (a
    // line feed), and PyYAML loads it as `"b\nc"`. The space-only line in
    // `an_escaped_line_break_joins_the_next_line` does give the line feed.
    assert_tokens(
        "a: \"b\\\n\t\n  c\"\n",
        r##"
        StreamStart 0:0@0
        BlockMappingStart 0:0@0
        Key 0:0@0
        Scalar plain "a" 0:0@0..1
        Value 0:1@1
        Scalar double "b c" 0:3@3..13
        BlockEnd 3:0@14
        StreamEnd 3:0@14
        "##,
    );
}

/// Unknown escapes and bad hex digits point at the offending character; a short
/// escape or a bad code point at the opening quote.
#[test]
fn a_bad_escape_is_rejected() {
    assert_eq!(error("\"\\q\"\n"), "0:2@2 unknown escape character: '\\q'");

    assert_eq!(
        error("\"\\xZZ\"\n"),
        "0:3@3 invalid hex digit in unicode escape: 'Z'"
    );

    assert_eq!(error("\"\\x4"), "0:0@0 incomplete unicode escape");

    assert_eq!(
        error("\"\\uD800\"\n"),
        "0:0@0 invalid unicode code point: U+D800"
    );
}

/// Text after the indicators, or a `#` with no blank before it, is rejected on
/// the header line.
#[test]
fn a_block_scalar_header_takes_only_indicators_and_a_comment() {
    assert_eq!(
        error("key: |x\n"),
        "0:6@6 unexpected content after block scalar indicator"
    );

    assert_eq!(
        error("key: |#\n"),
        "0:6@6 a comment must be preceded by whitespace"
    );
}

/// A block scalar's leading empty line indented past its first content line is
/// rejected at the header.
#[test]
fn a_leading_empty_line_cannot_be_deeper_than_the_content() {
    assert_eq!(
        error("key: |\n    \n  a\n"),
        "0:5@5 a leading empty line in a block scalar is indented more than the content"
    );
}

// -- Implicit key limit --

/// Render `input`'s tokens with each run of `length` or more `k` characters
/// shortened to `k*<length>`, so a test can show a long key on one line.
fn tokens_with_long_keys(input: &str, length: usize) -> String {
    let stream = render_stream(&mut Scanner::new(input)).expect("scans cleanly");
    stream.replace(&"k".repeat(length), &format!("k*{length}"))
}

/// A plain key of exactly the limit is still promoted: `Key` goes before it.
#[test]
fn an_implicit_key_at_the_limit_gets_a_key_marker() {
    let input = format!("{}: v\n", "k".repeat(MAX_IMPLICIT_KEY_CHARS));

    assert_lines(
        &input,
        &tokens_with_long_keys(&input, MAX_IMPLICIT_KEY_CHARS),
        &expected_lines(
            r##"
            StreamStart 0:0@0
            BlockMappingStart 0:0@0
            Key 0:0@0
            Scalar plain "k*1024" 0:0@0..1024
            Value 0:1024@1024
            Scalar plain "v" 0:1026@1026..1027
            BlockEnd 1:0@1028
            StreamEnd 1:0@1028
            "##,
        ),
    );
}

/// Each way a key reaches its `:` rejects one character past the limit, at
/// the key's start.
#[test]
fn an_overlong_implicit_key_is_rejected_where_it_starts() {
    let key = "k".repeat(MAX_IMPLICIT_KEY_CHARS + 1);
    let short = "k".repeat(MAX_IMPLICIT_KEY_CHARS - 1);

    let message = "an implicit mapping key cannot be longer than 1024 characters \
                   (write a longer key as an explicit '? ' key)";

    // A plain key, measured when the scalar meets its `:`.
    assert_eq!(error(&format!("{key}: v\n")), format!("0:0@0 {message}"));

    // A flow collection key: it is dropped as a possible key once it grows
    // past the limit, and the `:` on its line is then reported.
    assert_eq!(
        error(&format!("[{short}]: v\n")),
        format!("0:0@0 {message}")
    );

    // A collection used as a key inside a flow mapping, measured at the `:`.
    assert_eq!(
        error(&format!("{{[{short}]: v}}\n")),
        format!("0:1@1 {message}")
    );

    // A key held for a property at its mapping's indent is measured when the
    // `:` confirms it.
    assert_eq!(
        error(&format!("a:\n&x {key}: v\n")),
        format!("1:0@3 {message}")
    );
}

/// Inside a flow collection a key is measured from the start of its own
/// entry: not from an earlier entry, and not from the bracket that opened the
/// collection.
#[test]
fn a_flow_key_is_measured_from_the_start_of_its_entry() {
    let limit = "k".repeat(MAX_IMPLICIT_KEY_CHARS);

    // The long first entry ends at the `,`, so `b` is a short key.
    let after_a_long_entry = format!("[{limit}, b: c]\n");
    assert!(render_stream(&mut Scanner::new(&after_a_long_entry)).is_ok());

    // A key of exactly the limit fits, although its collection's opening
    // bracket sits one character before it.
    let at_the_limit = format!("[[{limit}: v]]\n");
    assert!(render_stream(&mut Scanner::new(&at_the_limit)).is_ok());
}

/// A possible key dropped for its length only affects its own line: a `:`
/// on the next line is an ordinary value indicator.
#[test]
fn an_overlong_possible_key_is_forgotten_at_the_end_of_its_line() {
    let input = format!("[{}]\n: v\n", "k".repeat(1100));

    assert_lines(
        &input,
        &tokens_with_long_keys(&input, 1100),
        &expected_lines(
            r##"
            StreamStart 0:0@0
            FlowSequenceStart 0:0@0
            Scalar plain "k*1100" 0:1@1..1101
            FlowSequenceEnd 0:1101@1101
            BlockMappingStart 1:0@1103
            Value 1:0@1103
            Scalar plain "v" 1:2@1105..1106
            BlockEnd 2:0@1107
            StreamEnd 2:0@1107
            "##,
        ),
    );
}

// -- Flow nesting limit --

/// Flow collections nest up to the depth limit, and one more is rejected at
/// its opening bracket.
#[test]
fn flow_nesting_is_capped() {
    let at_limit = format!("{}{}", "[".repeat(1000), "]".repeat(1000));
    assert!(render_stream(&mut Scanner::new(&at_limit)).is_ok());

    let past_limit = "[".repeat(1001);
    assert_eq!(
        error(&past_limit),
        "0:1000@1000 maximum nesting depth (1000) exceeded"
    );
}

// -- Configuration --

/// A scanner made for an included file stamps that file's id on every token,
/// comment and error span.
#[test]
fn spans_carry_the_file_id() {
    let mut scanner = Scanner::new_with_file_id("# c\na: [b]\n", 7);
    scanner.set_record_comments(true);
    loop {
        let token = scanner.next_token().expect("scans cleanly");
        assert_eq!(token.span.file_id, 7, "{token:?}");
        if matches!(token.kind, TokenKind::StreamEnd) {
            break;
        }
    }
    assert_eq!(scanner.take_comments()[0].span.file_id, 7);

    // Both the error built from a token position and the one the up-front
    // control character check builds by hand.
    let mut scanner = Scanner::new_with_file_id("a: ]\n", 7);
    let error = render_stream(&mut scanner).expect_err("a stray bracket");
    assert_eq!(error.span.file_id, 7);

    let mut scanner = Scanner::new_with_file_id("a\u{1}\n", 7);
    let error = render_stream(&mut scanner).expect_err("a control character");
    assert_eq!(error.span.file_id, 7);
}

/// The scanner reports whether the input began with a byte order mark.
#[test]
fn a_byte_order_mark_is_reported() {
    assert!(Scanner::new("\u{feff}a\n").had_bom());
    assert!(!Scanner::new("a\n").had_bom());
}

/// Without comment recording (the fast path) nothing is kept.
#[test]
fn comments_are_not_recorded_by_default() {
    let mut scanner = Scanner::new("# a\nb # c\n");
    render_stream(&mut scanner).expect("scans cleanly");

    assert!(scanner.take_comments().is_empty());
}

/// `take_comments` hands out what was scanned so far and empties the list,
/// so taking after every token shows how far the scanner reads ahead: a
/// pending key holds its tokens back while the scan runs on.
#[test]
fn comments_are_taken_as_the_scanner_reads_past_them() {
    let input = "# a\n&x k: v # b\n# c\nz: y\n";
    let mut scanner = Scanner::new(input);
    scanner.set_record_comments(true);

    let mut lines = Vec::new();
    loop {
        let token = scanner.next_token().expect("scans cleanly");
        lines.push(render_token(&token));
        for comment in scanner.take_comments() {
            lines.push(format!("# {}", render_comments(&[comment])));
        }
        if matches!(token.kind, TokenKind::StreamEnd) {
            break;
        }
    }

    // The pending `&x` key keeps every token back until its `:`, so the
    // first comment surfaces with the inserted mapping start; the next two
    // surface only when the scan moves past them to the `z` key.
    assert_lines(
        input,
        &lines.join("\n"),
        &expected_lines(
            r##"
            StreamStart 0:0@0
            BlockMappingStart 1:0@4
            # 0:0@0 "a"
            Key 1:0@4
            Anchor "x" 1:0@4
            Scalar plain "k" 1:3@7..8
            Value 1:4@8
            Scalar plain "v" 1:6@10..11
            Key 3:0@20
            # 1:8@12 "b"
            # 2:0@16 "c"
            Scalar plain "z" 3:0@20..21
            Value 3:1@21
            Scalar plain "y" 3:3@23..24
            BlockEnd 4:0@25
            StreamEnd 4:0@25
            "##,
        ),
    );
}

// -- Reading tokens --

/// Inputs that exercise the token queue: pending keys that insert tokens in
/// front of queued ones, several closing levels at once, and documents.
const QUEUE_INPUTS: &[&str] = &[
    "a: b\n",
    "&a !t k: v\n",
    "[a, b]: c\n",
    "*a : v\n",
    "- - a\n  - b\n- c: d\n",
    "a:\n  b:\n    c: d\ne: f\n",
    "%YAML 1.2\n---\n# c\n{a: [b]}\n...\n",
    "- !t |-\n  x\n- !t k: v\n",
];

/// `next_token` alone and the parser's `peek_token` plus `take_token` see
/// the same stream.
#[test]
fn next_token_and_peek_token_see_the_same_stream() {
    for input in QUEUE_INPUTS {
        let by_peek = render_stream(&mut Scanner::new(input)).expect("scans cleanly");
        let by_next = render_stream_by_next_token(&mut Scanner::new(input)).expect("scans cleanly");
        assert_lines(input, &by_next, &by_peek);
    }
}

/// Peeking does not move the scanner: the token stays at the front until it
/// is taken, by `take_token` or by `next_token`.
#[test]
fn peeking_leaves_the_token_in_place() {
    let mut scanner = Scanner::new("&a k: v\n");

    let first = scanner.peek_token().expect("scans").clone();
    assert_eq!(scanner.peek_token().expect("scans"), &first);
    assert_eq!(scanner.take_token(), first);

    // The key's property is held back until its `:` arrives, so the token
    // after `StreamStart` is the inserted mapping start, not the anchor.
    let second = scanner.peek_token().expect("scans").clone();
    assert_eq!(render_token(&second), "BlockMappingStart 0:0@0");
    assert_eq!(scanner.next_token().expect("scans"), second);

    // `next_token` took the peeked token, so the next peek scans on.
    assert_eq!(
        render_token(scanner.peek_token().expect("scans")),
        "Key 0:0@0"
    );
    assert_eq!(render_token(&scanner.take_token()), "Key 0:0@0");
}

/// After the stream ends, every further read gives `StreamEnd` again at the
/// same position, whichever way it is read.
#[test]
fn the_stream_end_repeats() {
    let mut scanner = Scanner::new("a\n");
    render_stream(&mut scanner).expect("scans cleanly");

    for _ in 0..2 {
        assert_eq!(
            render_token(scanner.peek_token().expect("scans")),
            "StreamEnd 1:0@2"
        );
        assert_eq!(render_token(&scanner.take_token()), "StreamEnd 1:0@2");
        assert_eq!(
            render_token(&scanner.next_token().expect("scans")),
            "StreamEnd 1:0@2"
        );
    }
}
