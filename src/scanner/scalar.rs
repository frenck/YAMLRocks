use std::borrow::Cow;

use super::char_traits::{is_blank_byte, is_flow_indicator, is_whitespace_or_break};
use super::reader::Reader;
use super::ScanError;
use crate::display::shown;
use crate::fallible::{self, OutOfMemory};

/// Whether the reader sits at the start of a line that is a `---` or `...`
/// document marker (column 0, the three characters, then whitespace/break/EOF).
/// Such a line cannot appear inside a quoted scalar; the quote is unterminated.
fn at_document_marker(reader: &Reader) -> bool {
    reader.column() == 0
        && (reader.check_ahead("---") || reader.check_ahead("..."))
        && reader.peek_at(3).is_none_or(is_whitespace_or_break)
}

/// Scan a single-quoted scalar: 'value'
///
/// `parent_indent` is the indentation of the surrounding block context. Inside
/// a flow collection that is the block the collection opened in, or `i32::MIN`
/// when the lenient flow indentation (PyYAML compatibility) is on, which
/// disables the check. Every continuation line of a multi-line quoted scalar
/// must be indented strictly past `parent_indent`; a line that is not is
/// malformed.
pub fn scan_single_quoted<'input>(
    reader: &mut Reader<'input>,
    parent_indent: i32,
) -> Result<Cow<'input, str>, ScanError> {
    let start_span = reader.span();
    reader.advance(); // skip opening '

    // Scan by tracking offsets, not by pushing each char: a single-quoted scalar
    // with no `''` escape and no line fold is exactly the input slice between the
    // quotes, so it borrows with zero allocation (the common case). An owned
    // buffer is materialized lazily the first time an escape or fold forces a
    // transformation, and thereafter each clean run is bulk-copied with
    // `push_str` rather than character by character. This mirrors `scan_plain`.
    let content_start = reader.offset();
    // `Some` once a `''` escape or a fold has forced an owned buffer; the start of
    // the current clean run (into which nothing has been copied yet) is `run_start`.
    let mut owned: Option<String> = None;
    let mut run_start = content_start;

    loop {
        // Skip the run of ordinary ASCII content in one pass; the loop below only
        // has to handle the byte that stopped it.
        reader.take_single_quoted_run();
        if reader.is_eof() {
            return Err(ScanError::new(
                "unterminated single-quoted scalar",
                start_span,
            ));
        }
        match reader.peek() {
            '\'' => {
                let quote_off = reader.offset();
                reader.advance();
                if reader.peek() == '\'' {
                    // Escaped `''`: flush the clean run, emit one quote, continue.
                    let buf = owned.get_or_insert_with(String::new);
                    fallible::push_text(buf, reader.slice(run_start, quote_off))?;
                    fallible::push_char(buf, '\'')?;
                    reader.advance();
                    run_start = reader.offset();
                } else {
                    // Closing quote at `quote_off`.
                    return Ok(match owned {
                        Some(mut buf) => {
                            fallible::push_text(&mut buf, reader.slice(run_start, quote_off))?;
                            Cow::Owned(buf)
                        }
                        None => Cow::Borrowed(reader.slice(content_start, quote_off)),
                    });
                }
            }
            '\n' | '\r' => {
                // A fold forces an owned buffer. Copy the clean run, drop its
                // trailing blanks (single-quoted scalars have no escapes, so every
                // trailing blank is foldable whitespace), then fold the break.
                let here = reader.offset();
                let buf = owned.get_or_insert_with(String::new);
                fallible::push_text(buf, reader.slice(run_start, here))?;
                trim_trailing_blanks(buf);
                fold_quoted_break(reader, buf, parent_indent)?;
                // A document marker (`---`/`...`) can only begin at column 0, so it
                // is checked once here, after the fold lands on a continuation line,
                // rather than on every character.
                if at_document_marker(reader) {
                    return Err(ScanError::new(
                        "a document marker cannot appear inside a quoted scalar",
                        start_span,
                    ));
                }
                run_start = reader.offset();
            }
            _ => {
                reader.advance();
            }
        }
    }
}

/// After advancing to the content of a quoted-scalar continuation line (leading
/// spaces already skipped), reject it when it sits at or before the surrounding
/// block indentation. The YAML spec requires a flow scalar's continuation lines
/// to be indented *past* the block (so the test-suite case `QB6E`, a top-level
/// `key: "a\nb\nc"` with continuations at column 0, is an error). PyYAML is
/// lenient and accepts these; we stay spec-strict, and real configs that rely on
/// the lenient reading are recorded as known PyYAML-leniency cases in the
/// real-world suite. Blank lines and the EOF case are tolerated.
fn check_quoted_continuation_indent(reader: &Reader, parent_indent: i32) -> Result<(), ScanError> {
    if reader.is_eof() {
        return Ok(());
    }
    let ch = reader.peek();
    if ch == '\n' || ch == '\r' {
        return Ok(());
    }
    if (reader.column() as i32) <= parent_indent {
        return Err(ScanError::new(
            "a multi-line quoted scalar must be indented past its block context",
            reader.span(),
        ));
    }
    Ok(())
}

/// Fold a line break inside a quoted scalar: collapse a lone break to a space,
/// or each blank line beyond the first to a newline. Rejects a continuation line
/// not indented past the block context. Shared by the single- and double-quoted
/// scanners.
///
/// The caller is responsible for dropping the line's trailing blanks first.
/// Single-quoted scalars trim with [`trim_trailing_blanks`]; double-quoted
/// scalars truncate to the last non-blank boundary so an *escaped* trailing tab
/// or space (which is content, not foldable whitespace) survives the fold.
fn fold_quoted_break(
    reader: &mut Reader<'_>,
    value: &mut String,
    parent_indent: i32,
) -> Result<(), ScanError> {
    reader.advance_line();
    let mut blank_lines = 0;
    loop {
        if reader.is_eof() {
            break;
        }
        // Indentation is leading spaces only; a tab is never indentation, so skip
        // just the spaces here and let the indent check see the true column. A
        // tab that follows is content separation, consumed after the check.
        while reader.peek() == ' ' {
            reader.advance();
        }
        // A line is blank when only whitespace precedes its break; a tab may pad
        // such a line but cannot indent a content line.
        let blank = match reader.peek() {
            '\n' | '\r' => true,
            '\t' => matches!(reader.peek_after_blanks(), Some('\n' | '\r')),
            _ => false,
        };
        if !blank {
            break;
        }
        blank_lines += 1;
        skip_blanks(reader);
        if reader.is_eof() {
            break;
        }
        reader.advance_line();
    }
    check_quoted_continuation_indent(reader, parent_indent)?;
    skip_blanks(reader);
    if blank_lines > 0 {
        fallible::push_line_feeds(value, blank_lines)?;
    } else {
        fallible::push_char(value, ' ')?;
    }
    Ok(())
}

/// Append a run of ordinary (unescaped, single-line) double-quoted content to
/// `buf`, advancing `nonblank_len` to just past the run's last non-blank byte. A
/// literal space or tab is foldable whitespace and does not move the boundary,
/// so the boundary lands exactly where a per-character scan would put it.
fn push_dquoted_run(
    buf: &mut String,
    nonblank_len: &mut usize,
    run: &str,
) -> Result<(), OutOfMemory> {
    let base = buf.len();
    fallible::push_text(buf, run)?;
    if let Some(i) = run.rfind(|c: char| c != ' ' && c != '\t') {
        let ch_len = run[i..].chars().next().unwrap().len_utf8();
        *nonblank_len = base + i + ch_len;
    }
    Ok(())
}

/// Scan a double-quoted scalar: "value"
///
/// `parent_indent` carries the same meaning as in [`scan_single_quoted`]:
/// continuation lines must be indented past it.
pub fn scan_double_quoted<'input>(
    reader: &mut Reader<'input>,
    parent_indent: i32,
) -> Result<Cow<'input, str>, ScanError> {
    let start_span = reader.span();
    reader.advance(); // skip opening "

    // Like `scan_single_quoted`, scan by offset and borrow the input slice when
    // the scalar is clean: no `\` escape and no line fold means the content is
    // exactly the bytes between the quotes. An owned buffer is materialized only
    // once an escape or fold forces a transformation, and clean runs are then
    // bulk-copied rather than pushed char by char.
    let content_start = reader.offset();
    let mut owned: Option<String> = None;
    let mut run_start = content_start;
    // Length of the owned buffer up to the last non-blank (or escaped-blank)
    // character. Folding a line break strips the line's *literal* trailing spaces
    // and tabs, but an escaped `\t`/`\<TAB>`/escaped space is content and must
    // survive; tracking the boundary lets the fold truncate to it. Meaningful
    // only once `owned` is set (a fold or escape cannot happen before that).
    let mut nonblank_len = 0usize;
    loop {
        // Skip the run of ordinary ASCII content in one pass; the loop below only
        // has to handle the byte that stopped it.
        reader.take_double_quoted_run();
        if reader.is_eof() {
            return Err(ScanError::new(
                "unterminated double-quoted scalar",
                start_span,
            ));
        }
        match reader.peek() {
            '"' => {
                let quote_off = reader.offset();
                reader.advance();
                return Ok(match owned {
                    Some(mut buf) => {
                        push_dquoted_run(
                            &mut buf,
                            &mut nonblank_len,
                            reader.slice(run_start, quote_off),
                        )?;
                        Cow::Owned(buf)
                    }
                    None => Cow::Borrowed(reader.slice(content_start, quote_off)),
                });
            }
            '\\' => {
                // An escape forces an owned buffer; flush the clean run first.
                let esc_off = reader.offset();
                let buf = owned.get_or_insert_with(String::new);
                push_dquoted_run(buf, &mut nonblank_len, reader.slice(run_start, esc_off))?;
                reader.advance();
                if reader.is_eof() {
                    return Err(ScanError::new("unterminated escape sequence", start_span));
                }
                match reader.peek() {
                    '0' => {
                        fallible::push_char(buf, '\0')?;
                        reader.advance();
                    }
                    'a' => {
                        fallible::push_char(buf, '\x07')?;
                        reader.advance();
                    }
                    'b' => {
                        fallible::push_char(buf, '\x08')?;
                        reader.advance();
                    }
                    't' | '\t' => {
                        // `\t` and a backslash before a literal tab are both the
                        // escaped horizontal tab (`ns-esc-horizontal-tab`, x09).
                        fallible::push_char(buf, '\t')?;
                        reader.advance();
                    }
                    'n' => {
                        fallible::push_char(buf, '\n')?;
                        reader.advance();
                    }
                    'v' => {
                        fallible::push_char(buf, '\x0B')?;
                        reader.advance();
                    }
                    'f' => {
                        fallible::push_char(buf, '\x0C')?;
                        reader.advance();
                    }
                    'r' => {
                        fallible::push_char(buf, '\r')?;
                        reader.advance();
                    }
                    'e' => {
                        fallible::push_char(buf, '\x1B')?;
                        reader.advance();
                    }
                    ' ' => {
                        fallible::push_char(buf, ' ')?;
                        reader.advance();
                    }
                    '"' => {
                        fallible::push_char(buf, '"')?;
                        reader.advance();
                    }
                    '/' => {
                        fallible::push_char(buf, '/')?;
                        reader.advance();
                    }
                    '\\' => {
                        fallible::push_char(buf, '\\')?;
                        reader.advance();
                    }
                    'N' => {
                        fallible::push_char(buf, '\u{0085}')?;
                        reader.advance();
                    }
                    '_' => {
                        fallible::push_char(buf, '\u{00A0}')?;
                        reader.advance();
                    }
                    'L' => {
                        fallible::push_char(buf, '\u{2028}')?;
                        reader.advance();
                    }
                    'P' => {
                        fallible::push_char(buf, '\u{2029}')?;
                        reader.advance();
                    }
                    'x' => {
                        reader.advance();
                        let ch = scan_unicode_escape(reader, 2, start_span)?;
                        fallible::push_char(buf, ch)?;
                    }
                    'u' => {
                        reader.advance();
                        let ch = scan_unicode_escape(reader, 4, start_span)?;
                        fallible::push_char(buf, ch)?;
                    }
                    'U' => {
                        reader.advance();
                        let ch = scan_unicode_escape(reader, 8, start_span)?;
                        fallible::push_char(buf, ch)?;
                    }
                    '\n' | '\r' => {
                        // Line continuation
                        reader.advance_line();
                        skip_spaces(reader);
                        // Skip blank lines
                        while !reader.is_eof() && (reader.peek() == '\n' || reader.peek() == '\r') {
                            fallible::push_char(buf, '\n')?;
                            reader.advance_line();
                            skip_spaces(reader);
                        }
                        // Like the fold branch, a `---`/`...` document marker can
                        // land at column 0 on the continuation line and must be
                        // rejected rather than consumed as content.
                        if at_document_marker(reader) {
                            return Err(ScanError::new(
                                "a document marker cannot appear inside a quoted scalar",
                                start_span,
                            ));
                        }
                        // An escaped break continues the scalar on the next line
                        // just like a folded one, so that line must be indented
                        // past the block context too. Only spaces were skipped,
                        // so the column is the line's true indentation; a line
                        // padded with nothing but a tab is still blank.
                        let tab_padded_blank = reader.peek() == '\t'
                            && matches!(reader.peek_after_blanks(), None | Some('\n' | '\r'));
                        if !tab_padded_blank {
                            check_quoted_continuation_indent(reader, parent_indent)?;
                        }
                    }
                    other => {
                        return Err(ScanError::new(
                            format!(
                                "unknown escape character: '\\{}'",
                                shown(&other.to_string())
                            ),
                            reader.span(),
                        ));
                    }
                }
                // Escaped output is content, never foldable whitespace, even
                // when it is a tab or space: protect it from the next fold.
                nonblank_len = buf.len();
                run_start = reader.offset();
            }
            '\n' | '\r' => {
                // A fold forces an owned buffer. Copy the clean run, strip the
                // line's literal trailing blanks (everything past the last
                // non-blank boundary, keeping any escaped blanks), then fold.
                let here = reader.offset();
                let buf = owned.get_or_insert_with(String::new);
                push_dquoted_run(buf, &mut nonblank_len, reader.slice(run_start, here))?;
                buf.truncate(nonblank_len);
                fold_quoted_break(reader, buf, parent_indent)?;
                // A document marker (`---`/`...`) can only begin at column 0, so
                // it is checked once here, after the fold lands on a continuation
                // line, rather than on every character.
                if at_document_marker(reader) {
                    return Err(ScanError::new(
                        "a document marker cannot appear inside a quoted scalar",
                        start_span,
                    ));
                }
                run_start = reader.offset();
            }
            _ => {
                reader.advance();
            }
        }
    }
}

fn scan_unicode_escape(
    reader: &mut Reader<'_>,
    length: usize,
    start_span: super::token::Span,
) -> Result<char, ScanError> {
    let mut code: u32 = 0;
    for _ in 0..length {
        if reader.is_eof() {
            return Err(ScanError::new("incomplete unicode escape", start_span));
        }
        let ch = reader.peek();
        let digit = match ch {
            '0'..='9' => ch as u32 - '0' as u32,
            'a'..='f' => ch as u32 - 'a' as u32 + 10,
            'A'..='F' => ch as u32 - 'A' as u32 + 10,
            _ => {
                return Err(ScanError::new(
                    format!(
                        "invalid hex digit in unicode escape: '{}'",
                        shown(&ch.to_string())
                    ),
                    reader.span(),
                ))
            }
        };
        code = code * 16 + digit;
        reader.advance();
    }
    char::from_u32(code).ok_or_else(|| {
        ScanError::new(
            format!("invalid unicode code point: U+{code:04X}"),
            start_span,
        )
    })
}

/// Scan a block scalar (literal `|` or folded `>`).
pub fn scan_block<'input>(
    reader: &mut Reader<'input>,
    literal: bool,
    parent_indent: i32,
) -> Result<Cow<'input, str>, ScanError> {
    let start_span = reader.span();
    reader.advance(); // skip '|' or '>'

    // Parse the optional chomping (`+`/`-`) and indentation (`1`-`9`) indicators.
    // They follow the `|`/`>` immediately, in either order, each at most once,
    // with no whitespace before or between them (YAML 8.1.1). Anything else ends
    // this phase; a repeated or stray indicator is then caught as unexpected
    // header content below.
    let mut chomping = Chomping::Clip; // default
    let mut seen_chomping = false;
    let mut explicit_indent: Option<u32> = None;

    while !reader.is_eof() {
        match reader.peek() {
            '-' if !seen_chomping => {
                chomping = Chomping::Strip;
                seen_chomping = true;
                reader.advance();
            }
            '+' if !seen_chomping => {
                chomping = Chomping::Keep;
                seen_chomping = true;
                reader.advance();
            }
            '1'..='9' if explicit_indent.is_none() => {
                explicit_indent = Some(reader.peek() as u32 - '0' as u32);
                reader.advance();
            }
            _ => break,
        }
    }

    // After the indicators, only whitespace, an optional comment, and the line
    // break may remain on the header line. A repeated indicator, a second
    // indentation digit (`|12`), a space-separated indicator (`| 2`), or any
    // other text lands here and is rejected.
    loop {
        if reader.is_eof() {
            break;
        }
        match reader.peek() {
            ' ' | '\t' => {
                reader.advance();
            }
            '#' if reader.prev_is_whitespace_or_start() => {
                // Comment after block scalar header.
                while !reader.is_eof() && reader.peek() != '\n' && reader.peek() != '\r' {
                    reader.advance();
                }
                break;
            }
            '\n' | '\r' => break,
            other => {
                let what = if other == '#' {
                    "a comment must be preceded by whitespace"
                } else {
                    "unexpected content after block scalar indicator"
                };
                return Err(ScanError::new(what, reader.span()));
            }
        }
    }

    // Skip the header line break
    if !reader.is_eof() && (reader.peek() == '\n' || reader.peek() == '\r') {
        reader.advance_line();
    }

    // Determine the indentation of the block content
    let indent = if let Some(explicit) = explicit_indent {
        // The indentation indicator counts spaces relative to the parent node,
        // so a nested `aaa: |2` resolves against the mapping's own indent.
        parent_indent.max(0) as u32 + explicit
    } else {
        // Auto-detect from first non-empty line, tracking the deepest leading
        // empty line so we can enforce that none is indented more than the
        // content (YAML 8.1.1.1).
        let saved = reader.save();
        let mut detected = 0u32;
        let mut max_leading_blank = 0u32;

        loop {
            if reader.is_eof() {
                break;
            }
            let mut spaces = 0u32;
            while !reader.is_eof() && reader.peek() == ' ' {
                spaces += 1;
                reader.advance();
            }
            if reader.is_eof() || reader.peek() == '\n' || reader.peek() == '\r' {
                if !reader.is_eof() {
                    reader.advance_line();
                }
                max_leading_blank = max_leading_blank.max(spaces);
                continue;
            }
            detected = spaces;
            break;
        }

        reader.restore(saved);

        // Content must be indented more than the block scalar's parent node; at
        // or below that, the scalar is empty. A document-level scalar (`--- |`)
        // has parent indent -1, so column-0 content is valid.
        if (detected as i32) <= parent_indent {
            // No content line is indented past the parent: the scalar is empty.
            // Its lines are all empty lines (no content even when over-indented),
            // so the value is empty and only `keep` retains a feed per line.
            return Ok(Cow::Owned(scan_empty_block(reader, &chomping)?));
        }
        if max_leading_blank > detected {
            return Err(ScanError::new(
                "a leading empty line in a block scalar is indented more than the content",
                start_span,
            ));
        }
        detected
    };

    // Read the block content line by line. `breaks` carries the empty-line
    // feeds owed before the next content line (seeded with any leading empties);
    // `trailing` records the trailing feeds available to `keep` chomping once
    // the block ends. A line break folds to a space only in folded mode between
    // two plain (non-blank, non-more-indented) lines with no empty line between.
    let mut value = String::new();
    let mut breaks = scan_block_breaks(reader, indent);
    let mut trailing = breaks;

    while reader.column() == indent && !reader.is_eof() && !at_document_marker(reader) {
        fallible::push_line_feeds(&mut value, breaks)?;
        let leading_non_space = !matches!(reader.peek(), ' ' | '\t');
        // Copy the whole content line in one pass instead of char by char.
        fallible::push_text(&mut value, reader.take_until_line_break())?;
        let had_break = !reader.is_eof();
        if had_break {
            reader.advance_line();
        }
        breaks = scan_block_breaks(reader, indent);
        let in_block = reader.column() == indent && !reader.is_eof() && !at_document_marker(reader);
        if in_block {
            if !literal && had_break && leading_non_space && !matches!(reader.peek(), ' ' | '\t') {
                // A foldable break collapses to a space, unless empty lines
                // follow, then it is absorbed and the empties become feeds.
                if breaks == 0 {
                    fallible::push_char(&mut value, ' ')?;
                }
            } else {
                fallible::push_char(&mut value, '\n')?;
            }
        } else {
            trailing = u32::from(had_break) + breaks;
            break;
        }
    }

    match chomping {
        Chomping::Strip => {}
        Chomping::Clip => {
            if !value.is_empty() {
                fallible::push_char(&mut value, '\n')?;
            }
        }
        Chomping::Keep => {
            fallible::push_line_feeds(&mut value, trailing)?;
        }
    }

    Ok(Cow::Owned(value))
}

/// Block scalar chomping mode.
enum Chomping {
    Strip, // -
    Clip,  // default
    Keep,  // +
}

/// What a plain scalar inside a flow collection needs to check on each line it
/// crosses onto.
#[derive(Clone, Copy)]
pub struct FlowLines {
    /// The indentation of the block the collection opened in; every line must
    /// be indented past it (test-suite case `9C9N`). `-1` at the top level,
    /// where no indentation is required.
    pub block_indent: i32,
    /// Whether to enforce that rule. Off for the lenient PyYAML-compatible
    /// reading.
    pub strict_indent: bool,
}

/// Scan a plain (unquoted) scalar.
///
/// Returns the scalar value and the byte offset just past its last content
/// character (the source end). The reader may advance past that point while
/// folding trailing line breaks, so the returned `content_end` (not the reader's
/// final position) is the scalar's true source extent.
///
/// `flow` describes the enclosing flow collection, or is `None` in block
/// context; see [`FlowLines`].
// The break-out conditions below are intentionally separate `else if` arms for
// readability even though several share a `break` body.
#[allow(clippy::if_same_then_else)]
pub fn scan_plain<'input>(
    reader: &mut Reader<'input>,
    in_flow: bool,
    current_indent: i32,
    flow: Option<FlowLines>,
) -> Result<(Cow<'input, str>, usize), ScanError> {
    // A single-line plain scalar is exactly the input slice `[start..content_end]`;
    // its internal spaces are contiguous in the input, and the only thing that
    // transforms the text is line folding across a newline. So scan the first
    // line by tracking offsets only (no allocation), and materialize an owned
    // buffer lazily the moment we commit to folding onto another line.
    let start = reader.offset();
    let mut content_end = start;
    // Whether the run of whitespace immediately before the cursor is non-empty
    // (used for the `#`-must-be-preceded-by-space rule on the first line).
    let mut prev_was_space = false;
    // `Some` once folding has begun; thereafter content is appended here.
    let mut owned: Option<String> = None;
    // Fold whitespace pending insertion, used only after `owned` is set.
    let mut spaces = String::new();

    let has_content = |owned: &Option<String>, content_end: usize| match owned {
        Some(s) => !s.is_empty(),
        None => content_end > start,
    };

    loop {
        if reader.is_eof() {
            break;
        }

        let ch = reader.peek();

        // End conditions
        if ch == ':' {
            let next = reader.peek_next();
            if next.is_none_or(|c| is_whitespace_or_break(c) || (in_flow && is_flow_indicator(c))) {
                break;
            }
        }

        if ch == '#' && has_content(&owned, content_end) {
            // A `#` only starts a comment when preceded by whitespace.
            let preceded_by_space = match &owned {
                Some(_) => spaces.ends_with(' ') || spaces.ends_with('\t'),
                None => prev_was_space,
            };
            if preceded_by_space {
                break;
            }
        }

        if in_flow && is_flow_indicator(ch) {
            break;
        }

        if ch == '\n' || ch == '\r' {
            reader.advance_line();
            let mut blank_lines = 0;
            // The landing line's indentation, counted in leading spaces only: a
            // tab is never indentation, so it must not satisfy the flow indent
            // check below. Also whether a tab opens that line.
            let mut line_indent;
            let mut tab_opens_line;

            // Skip leading blanks (spaces and tabs) and count blank lines; a
            // tab-only line folds like any other empty line.
            loop {
                reader.skip_spaces();
                line_indent = reader.column();
                tab_opens_line = line_indent == 0 && reader.peek() == '\t';
                skip_blanks(reader);
                if reader.is_eof() {
                    break;
                }
                if reader.peek() == '\n' || reader.peek() == '\r' {
                    blank_lines += 1;
                    reader.advance_line();
                } else {
                    break;
                }
            }

            // Check indentation: if less than or equal to current indent, stop
            if !in_flow && (reader.column() as i32) <= current_indent {
                break;
            }

            if reader.is_eof() {
                break;
            }

            // A document marker line (`---` or `...`) ends the plain scalar; it
            // is a structural boundary, not foldable content. That holds inside a
            // flow collection too: stopping here lets the flow scanner reject the
            // marker, instead of folding it into the scalar as `x ---`.
            if at_document_marker(reader) {
                break;
            }

            // This scalar has already consumed the line break, bypassing the
            // scanner's own checks on the line it lands on, so repeat them here.
            // A comment line may sit at any indentation, tabs included.
            if let Some(flow) = flow {
                let next = reader.peek();
                let comment = next == '#';

                // Where the line has to be indented (anywhere but the top
                // level), a tab opening it is invalid indentation, unless it
                // only pads flow punctuation (`\t]`).
                let only_pads = next == '\n' || next == '\r' || is_flow_indicator(next);
                if tab_opens_line && flow.block_indent >= 0 && !only_pads && !comment {
                    return Err(super::tab_indent_error(reader.span()));
                }

                // The line must be indented past the block the collection opened
                // in (test-suite case `9C9N`), whether it continues the scalar or
                // holds the next token (a closing `]`).
                if flow.strict_indent && (line_indent as i32) <= flow.block_indent && !comment {
                    return Err(ScanError::new(super::FLOW_INDENT_MESSAGE, reader.span()));
                }
            }

            // Check if next content starts a new structure
            let next_ch = reader.peek();
            if matches!(
                next_ch,
                '?' | ':'
                    | '#'
                    | '&'
                    | '*'
                    | '!'
                    | '|'
                    | '>'
                    | '\''
                    | '"'
                    | '%'
                    | '@'
                    | '`'
                    | '{'
                    | '['
            ) {
                // Could be a new node; check more carefully.
                //
                // A continuation line starting with `-` is NOT handled here: we
                // only reach this point indented past the block (`column >
                // current_indent`), and a `---`/`...` document marker is one only
                // at column 0 (handled above). An *indented* `-` or `---` is
                // ordinary plain content that folds, e.g. a CRD description whose
                // line wraps as `... CamelCase.\n  --- Many .type values ...`.
                if next_ch == '#' {
                    break;
                } else if matches!(next_ch, '?' | ':')
                    && reader.peek_next().is_none_or(is_whitespace_or_break)
                {
                    break;
                } else if in_flow && matches!(next_ch, '{' | '[') {
                    // In FLOW context only a `{`/`[` continuation line ends the
                    // scalar: these are the flow indicators that open a nested
                    // collection. `'`/`"`/`|`/`>` are *not* flow indicators, so
                    // (like in block context) they are ordinary plain characters
                    // on a continuation line and fold into the scalar, matching
                    // PyYAML and the spec (`[a\n  "b]` is the one scalar `a "b`).
                    //
                    // The first-character restriction (`|`/`>`/`{`/`[`/`'`/`"`
                    // cannot *start* a plain scalar) applies only to the scalar's
                    // start, never its continuation lines.
                    break;
                }
            }

            // Committed to folding onto another line: materialize the owned
            // buffer from the slice scanned so far, then record the fold
            // whitespace for the next content character to flush.
            if owned.is_none() {
                owned = Some(fallible::copy_text(reader.slice(start, content_end))?);
            }
            spaces.clear();
            if blank_lines > 0 {
                fallible::push_line_feeds(&mut spaces, blank_lines)?;
            } else {
                fallible::push_char(&mut spaces, ' ')?;
            }
            continue;
        }

        if ch == ' ' || ch == '\t' {
            if owned.is_some() {
                fallible::push_char(&mut spaces, ch)?;
            }
            prev_was_space = true;
            reader.advance();
            continue;
        }

        // Regular content. Bulk-consume a run of ordinary ASCII content in one
        // step, stopping before any byte the branches above handle (a possible
        // terminator `:`/`#`, a line break, a flow indicator) or any non-ASCII
        // byte. A `:`/`#` that reached here is content (it failed the end
        // conditions), so consume it singly below; a non-ASCII char makes the run
        // empty and also falls through.
        if !matches!(ch, ':' | '#') {
            if let Some(buf) = owned.as_mut() {
                // Folding has begun: thread content through the owned buffer,
                // flushing any pending fold whitespace first.
                let run = reader.take_plain_run(in_flow);
                if !run.is_empty() {
                    if !spaces.is_empty() {
                        fallible::push_text(buf, &spaces)?;
                        spaces.clear();
                    }
                    fallible::push_text(buf, run)?;
                    prev_was_space = false;
                    content_end = reader.offset();
                    continue;
                }
            } else {
                // Single-line fast path: take the whole run *including internal
                // blanks* in one pass (`a b c`), where a blank-stopping run would
                // restart per word. The reader advances past trailing blanks to
                // the stopping byte, but `content_end` excludes them.
                let (run, run_content_end) = reader.take_plain_line_run(in_flow);
                if !run.is_empty() {
                    content_end = run_content_end;
                    // The `#`-must-follow-a-blank rule reads this on the next byte.
                    prev_was_space = run_content_end < reader.offset();
                    continue;
                }
            }
        }

        // A single content character (a content `:`/`#`, or the multi-byte char
        // the bulk run stopped at).
        if let Some(buf) = owned.as_mut() {
            if !spaces.is_empty() {
                fallible::push_text(buf, &spaces)?;
                spaces.clear();
            }
            fallible::push_char(buf, ch)?;
        }
        prev_was_space = false;
        reader.advance();
        content_end = reader.offset();
    }

    let value = match owned {
        Some(s) => Cow::Owned(s),
        None => Cow::Borrowed(reader.slice(start, content_end)),
    };
    Ok((value, content_end))
}

fn skip_spaces(reader: &mut Reader<'_>) {
    while !reader.is_eof() && reader.peek() == ' ' {
        reader.advance();
    }
}

/// Skip a run of inline blanks (spaces and tabs). Line folding strips the
/// whitespace on both sides of a break, and a tab-only line counts as blank.
fn skip_blanks(reader: &mut Reader<'_>) {
    while !reader.is_eof() && matches!(reader.peek(), ' ' | '\t') {
        reader.advance();
    }
}

/// Drop trailing inline blanks (spaces and tabs) from a folded scalar buffer.
/// Whitespace at the end of a line is stripped before the break is folded.
fn trim_trailing_blanks(value: &mut String) {
    while value.as_bytes().last().is_some_and(|&b| is_blank_byte(b)) {
        value.pop();
    }
}

/// Scan a block scalar with no content line: every line is empty. Such lines are
/// not content even when indented past the block, so the value is empty; only
/// `keep` chomping retains one feed per empty line. A block scalar is indented
/// with spaces, so a tab where that indentation belongs is rejected (the empty
/// line `\t` in `foo: |\n\t\nbar: 1`). Leaves the reader at the first non-blank
/// line (a sibling or dedent), which the caller's scanner reads next.
fn scan_empty_block(reader: &mut Reader<'_>, chomping: &Chomping) -> Result<String, ScanError> {
    let mut feeds = 0u32;
    while !reader.is_eof() {
        // A line is empty when only whitespace precedes its break (or EOF). A
        // non-blank line is the next sibling: leave it untouched and stop.
        let next = reader.peek_after_blanks();
        if !(next.is_none() || matches!(next, Some('\n' | '\r'))) {
            break;
        }
        while reader.peek() == ' ' {
            reader.advance();
        }
        if reader.peek() == '\t' {
            return Err(ScanError::new(
                "a tab cannot be used for indentation",
                reader.span(),
            ));
        }
        feeds += 1;
        if reader.is_eof() {
            break;
        }
        reader.advance_line();
    }
    let mut value = String::new();
    if matches!(chomping, Chomping::Keep) {
        fallible::push_line_feeds(&mut value, feeds)?;
    }
    Ok(value)
}

/// Consume empty lines of a block scalar, returning how many were skipped.
///
/// Skips up to `indent` leading spaces, then each following all-blank line (a
/// line break with no more than `indent` spaces). Leaves the reader at the next
/// content line, a dedent, or EOF. A line with more than `indent` spaces is
/// content (trailing whitespace), so it is left in place.
fn scan_block_breaks(reader: &mut Reader<'_>, indent: u32) -> u32 {
    let mut breaks = 0;
    while reader.column() < indent && reader.peek() == ' ' {
        reader.advance();
    }
    while !reader.is_eof() && matches!(reader.peek(), '\n' | '\r') {
        reader.advance_line();
        breaks += 1;
        while reader.column() < indent && reader.peek() == ' ' {
            reader.advance();
        }
    }
    breaks
}

#[cfg(test)]
mod tests {
    use crate::scanner::{ScalarStyle, Scanner, TokenKind};

    /// Collect every scalar token's (value, style) from a source string.
    fn scalars(src: &str) -> Vec<(String, ScalarStyle)> {
        let mut scanner = Scanner::new(src);
        let mut out = Vec::new();
        loop {
            match scanner.next_token().expect("scans cleanly") {
                token if matches!(token.kind, TokenKind::StreamEnd) => break,
                token => {
                    if let TokenKind::Scalar(value, style) = token.kind {
                        out.push((value.into_owned(), style));
                    }
                }
            }
        }
        out
    }

    fn first(src: &str) -> (String, ScalarStyle) {
        scalars(src).into_iter().next().expect("a scalar")
    }

    fn errors(src: &str) -> bool {
        let mut scanner = Scanner::new(src);
        loop {
            match scanner.next_token() {
                Ok(t) if matches!(t.kind, TokenKind::StreamEnd) => return false,
                Ok(_) => {}
                Err(_) => return true,
            }
        }
    }

    #[test]
    fn plain_scalar() {
        assert_eq!(first("hello\n"), ("hello".to_owned(), ScalarStyle::Plain));
    }

    #[test]
    fn single_quoted_doubles_the_quote_to_escape() {
        let (value, style) = first("'it''s here'\n");
        assert_eq!(value, "it's here");
        assert_eq!(style, ScalarStyle::SingleQuoted);
    }

    #[test]
    fn double_quoted_backslash_escapes() {
        assert_eq!(first("\"a\\nb\\tc\"\n").0, "a\nb\tc");
    }

    #[test]
    fn double_quoted_unicode_escapes() {
        assert_eq!(first("\"\\u0041\\u00e9\"\n").0, "Aé");
    }

    #[test]
    fn literal_block_keeps_newlines() {
        let (value, style) = first("|\n  line1\n  line2\n");
        assert_eq!(value, "line1\nline2\n");
        assert_eq!(style, ScalarStyle::Literal);
    }

    #[test]
    fn folded_block_joins_with_spaces() {
        let (value, style) = first(">\n  a\n  b\n");
        assert_eq!(value, "a b\n");
        assert_eq!(style, ScalarStyle::Folded);
    }

    #[test]
    fn block_strip_chomping_drops_trailing_newline() {
        assert_eq!(first("|-\n  text\n").0, "text");
    }

    #[test]
    fn block_keep_chomping_retains_trailing_newlines() {
        assert_eq!(first("|+\n  text\n\n").0, "text\n\n");
    }

    #[test]
    fn unterminated_quote_is_an_error() {
        assert!(errors("'oops"));
        assert!(errors("\"oops"));
    }

    #[test]
    fn invalid_escape_is_an_error() {
        assert!(errors("\"bad \\q escape\"\n"));
    }

    #[test]
    fn document_marker_after_escaped_continuation_is_rejected() {
        // A `---`/`...` at column 0 is a structural boundary and cannot sit inside
        // a quoted scalar, even after a double-quoted escaped line continuation
        // (`\<newline>`), which lands the next line at column 0 without folding.
        assert!(errors("\"foo\\\n--- bar\"\n"));
        assert!(errors("\"foo\\\n... bar\"\n"));
        // A genuine continuation, and indented dashes (column > 0, so not a
        // marker) as ordinary content, still scan.
        assert_eq!(first("\"foo\\\n  bar\"\n").0, "foobar");
        assert_eq!(first("\"foo\\\n  --- bar\"\n").0, "foo--- bar");
    }

    #[test]
    fn malformed_block_scalar_header_is_an_error() {
        // At most one chomping and one indentation indicator, no whitespace
        // before or between them. The lenient scan accepted all of these.
        assert!(errors("|+-\n  a\n")); // two chomping indicators
        assert!(errors("|12\n  a\n")); // two indentation digits
        assert!(errors("| 2\n  a\n")); // whitespace before the indicator
    }

    #[test]
    fn valid_block_scalar_headers_scan() {
        // Either indicator order, with or without a trailing comment, is fine.
        assert_eq!(first("|2-\n   a\n").0, " a");
        assert_eq!(first("|-2\n   a\n").0, " a");
        assert_eq!(first("| # c\n  a\n").0, "a\n");
    }
}
