//! Shared YAML emission primitives used by both the fast encoder
//! (`crate::encode`) and the round-trip emitter (`crate::roundtrip::emit`), so
//! scalar quoting and float spelling have a single definition and cannot drift
//! between the two paths.

use std::fmt::Write as _;

use crate::fallible::Output;

/// Render a float the way YAML expects: `.inf`/`-.inf`/`.nan` for the special
/// values, and a trailing `.0` for whole numbers so the result reparses as a
/// float rather than an integer.
pub(crate) fn canonical_float(f: f64) -> String {
    let mut out = Output::default();
    push_canonical_float(&mut out, f);
    into_text(out)
}

/// The text of a short `out`, of a size the input does not decide.
fn into_text(out: Output) -> String {
    let bytes = out.into_bytes().expect("a short text fits in memory");
    String::from_utf8(bytes).expect("only text was written")
}

/// Append the [`canonical_float`] spelling of `f` to `out`. The text is built
/// in place, so formatting a float does not allocate.
pub(crate) fn push_canonical_float(out: &mut Output, f: f64) {
    if f.is_infinite() {
        out.push_str(if f.is_sign_positive() {
            ".inf"
        } else {
            "-.inf"
        });
        return;
    }
    if f.is_nan() {
        out.push_str(".nan");
        return;
    }

    // Match Python's `repr`/PyYAML: scientific notation for very large or very
    // small magnitudes (decimal exponent < -4 or >= 16), plain decimal
    // otherwise. Rust's `{}` never uses exponents (so `1e308` would expand to
    // 309 digits) and `{:e}` always does; pick per magnitude. `{:e}` yields the
    // shortest mantissa (`6.022e23`, `1e308`) and the exponent that decides.
    let start = out.len();
    let _ = write!(out, "{f:e}");
    let sci = std::str::from_utf8(&out[start..]).unwrap_or_default();
    let (mantissa_len, exp) = match sci.split_once('e') {
        Some((mantissa, exp)) => (mantissa.len(), exp.parse::<i32>().unwrap_or(0)),
        None => (sci.len(), 0),
    };

    if (-4..16).contains(&exp) {
        out.truncate(start);
        let _ = write!(out, "{f}");
        if !out[start..].contains(&b'.') {
            out.push_str(".0");
        }
        return;
    }

    // Give the mantissa a decimal point and a signed, zero-padded exponent so
    // it reads back as a float in every parser (PyYAML 1.1 needs the dot).
    out.truncate(start + mantissa_len);
    if !out[start..].contains(&b'.') {
        out.push_str(".0");
    }
    let sign = if exp < 0 { '-' } else { '+' };
    let _ = write!(out, "e{sign}{:02}", exp.abs());
}

/// Append the body of a single-quoted scalar (no surrounding quotes) to `out`,
/// doubling any `'`. Separate from the quotes so it can be folded across lines.
fn push_single_quoted_body(out: &mut Output, value: &str) {
    for (index, part) in value.split('\'').enumerate() {
        if index > 0 {
            out.push_str("''");
        }
        out.push_str(part);
    }
}

/// Whether a value that needs quoting can be single-quoted, or must be
/// double-quoted. A value containing a single quote takes double quotes here
/// (doubling every `'` reads noisier than one pair of double quotes), and
/// `double_quotes` (the document preference) forces double directly. Shared by
/// the fast encoder and the round-trip quoting rules so both choose the same
/// quote character.
pub(crate) fn single_quotable(value: &str, double_quotes: bool) -> bool {
    !double_quotes && !value.contains('\'') && single_capable(value)
}

/// Whether single quotes can hold `value` at all: they cannot span a line break
/// nor escape anything, so a `\n`/`\r`, a C0/DEL control, a C1 control, a
/// non-character, or a YAML 1.1 line break ([`is_yaml_11_line_break`]) rules
/// them out. An apostrophe does *not*: single quotes
/// represent it by doubling (`'it''s'`), which [`push_single_quoted`] applies.
/// Callers that mirror PyYAML's tagged-scalar style use this directly, since
/// PyYAML keeps single quotes for apostrophe-carrying values.
pub(crate) fn single_capable(value: &str) -> bool {
    !value.contains('\n')
        && !value.contains('\r')
        && !value.bytes().any(|b| b < 0x20 || b == 0x7f)
        && !value.chars().any(needs_escape)
}

/// Whether `c` falls outside YAML 1.2's `c-printable` set and so cannot appear
/// raw in a scalar: it forces a plain scalar to be quoted and must be escaped
/// inside a double-quoted one. This is the emitter's mirror of the scanner's
/// `check_printable` rejection set (see `scanner::reader`), so `dumps` never
/// emits a control character that `loads` would refuse: the C0 controls except
/// tab, line feed, and carriage return; DEL; the C1 controls except NEL
/// (`U+0085`, which is printable); and the non-characters `U+FFFE`/`U+FFFF`.
/// A test compares the two over every character, so they cannot drift apart.
/// The emitter escapes NEL all the same, see [`needs_escape`].
pub(crate) fn is_non_printable(c: char) -> bool {
    match c as u32 {
        0x09 | 0x0a | 0x0d => false, // tab, LF, CR are allowed
        0x00..=0x1f | 0x7f => true,  // other C0 controls and DEL
        0x85 => false,               // NEL is printable in YAML 1.2
        0x80..=0x9f => true,         // the other C1 controls
        0xfffe | 0xffff => true,     // the two non-characters
        _ => false,
    }
}

/// Whether `c` is one of the line breaks only YAML 1.1 knows: NEL (`U+0085`),
/// LS (`U+2028`) or PS (`U+2029`). YAML 1.2, and so this library, reads them as
/// ordinary characters, but PyYAML and libyaml break lines on them. Written
/// raw, one would let a string turn into new structure for those readers
/// (`"bob\u{2028}admin: true"` reads there as an `admin` key), so the emitter
/// writes every new scalar holding one double-quoted, with the character
/// escaped as `\N`, `\L` or `\P`.
pub(crate) fn is_yaml_11_line_break(c: char) -> bool {
    matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}')
}

/// Whether `c` cannot be written raw in a new scalar and needs a double-quoted
/// escape: a non-printable character ([`is_non_printable`]) or a YAML 1.1 line
/// break ([`is_yaml_11_line_break`]). This decides every style choice for a
/// new scalar: such a character rules out plain, single-quoted and block
/// scalars alike.
pub(crate) fn needs_escape(c: char) -> bool {
    is_yaml_11_line_break(c) || is_non_printable(c)
}

/// Whether `value` holds a YAML 1.1 line break ([`is_yaml_11_line_break`]).
/// All three are multi-byte in UTF-8, so a string without a byte at or above
/// `0x80` is settled by a byte scan, without decoding.
pub(crate) fn contains_yaml_11_line_break(value: &str) -> bool {
    !value.is_ascii() && value.chars().any(is_yaml_11_line_break)
}

/// Whether a multi-line string can be emitted as a literal block scalar (`|`)
/// that reads back identically. A literal block is the dominant real-world style
/// for multi-line content, so it is the default; strings it cannot represent
/// faithfully fall back to a double-quoted scalar.
///
/// It is not used for: a single-line string; a value no block scalar can hold
/// (see [`block_scalar_capable`]); or a first content line that begins with
/// whitespace. That last one would need an explicit indentation indicator
/// (`|2`), and a double-quoted scalar reads more plainly there.
///
/// Shared by the fast encoder and the round-trip `represent` path so both choose
/// a literal block under exactly the same conditions.
pub(crate) fn use_literal_block(value: &str) -> bool {
    if !value.contains('\n') || !block_scalar_capable(value) {
        return false;
    }
    let first_content = value.split('\n').find(|line| !line.is_empty());
    !matches!(first_content, Some(line) if line.starts_with([' ', '\t']))
}

/// Whether a block scalar (`|` or `>`) can hold `value` so it reads back
/// identically, in this library and in a YAML 1.1 reader. Block content is raw
/// text without escapes: a carriage return in it is a line break, which reading
/// normalizes to `\n`, a non-printable character is rejected outright, and a
/// YAML 1.1 line break would be a line break to PyYAML. Every other string fits
/// both block styles, given the indentation indicator and folding rules of
/// [`push_block_scalar`].
pub(crate) fn block_scalar_capable(value: &str) -> bool {
    !value.chars().any(|c| c == '\r' || needs_escape(c))
}

/// Whether a block scalar can hold `value` as loaded from a source that
/// already wrote it that way: like [`block_scalar_capable`], but a YAML 1.1
/// line break the author wrote raw stays raw. The round-trip emitter uses this
/// for a loaded scalar it rebuilds, so an unedited document keeps its bytes.
pub(crate) fn loaded_block_scalar_capable(value: &str) -> bool {
    !value.chars().any(|c| c == '\r' || is_non_printable(c))
}

/// The body of a double-quoted scalar (no surrounding quotes), with the escapes
/// YAML requires inside double quotes applied, and the YAML 1.1 line breaks
/// escaped too (see [`is_yaml_11_line_break`]). For the short text of a
/// message.
pub(crate) fn double_quoted_body(value: &str) -> String {
    let mut out = Output::default();
    push_double_quoted_body(&mut out, value, true);
    into_text(out)
}

/// Append the body of a double-quoted scalar as [`double_quoted_body`] writes
/// it, except that a YAML 1.1 line break stays raw when `escape_yaml_11_breaks` is
/// off. Only the round-trip emitter turns it off, for a loaded scalar whose
/// source held the character raw, so an unedited document keeps its bytes.
fn push_double_quoted_body(out: &mut Output, value: &str, escape_yaml_11_breaks: bool) {
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            // YAML's own escapes for the three line breaks, which PyYAML also
            // writes and reads.
            '\u{85}' if escape_yaml_11_breaks => out.push_str("\\N"),
            '\u{2028}' if escape_yaml_11_breaks => out.push_str("\\L"),
            '\u{2029}' if escape_yaml_11_breaks => out.push_str("\\P"),
            // Any other non-printable character must be escaped: emitting it raw
            // makes YAML a spec-compliant reader rejects. `\xNN` is the escape for
            // a code point below U+0100 (the C0/C1 controls and DEL); `\uNNNN`
            // covers the wider non-characters `U+FFFE`/`U+FFFF`.
            c if is_non_printable(c) => {
                let n = c as u32;
                if n <= 0xff {
                    let _ = write!(out, "\\x{n:02x}");
                } else {
                    let _ = write!(out, "\\u{n:04x}");
                }
            }
            _ => out.push_char(ch),
        }
    }
}

/// Append `value` to `buf` as a block scalar (`|` or `>` per `marker`) that
/// reads back as exactly `value`. The body lines sit at the absolute column
/// `body_indent`; `parent_indent` is the indentation of the node holding the
/// scalar (0 at the document root), which an indentation indicator counts
/// from. The caller checks [`block_scalar_capable`] first.
///
/// The header carries what a reader cannot infer from the body:
///
/// - An indentation indicator when the first line with content starts with a
///   space. A reader takes the leading spaces of that line as the block's
///   indentation, so without the indicator they would be lost.
/// - The chomping indicator, from the value's trailing line breaks: none is
///   strip (`-`); one is clip (no indicator), except for a value that is only
///   that line break, which clip would drop, so it takes keep (`+`); two or
///   more is keep (`+`), with the extra ones written as empty lines.
///
/// A folded body also needs its line breaks spelled the way folding reads
/// them, see [`push_block_scalar_body`].
///
/// Shared by the fast encoder and the round-trip emitter so both write block
/// scalars, and their edge cases, identically.
pub(crate) fn push_block_scalar(
    buf: &mut Output,
    value: &str,
    marker: u8,
    parent_indent: usize,
    body_indent: usize,
) {
    push_block_scalar_header(buf, value, marker, body_indent - parent_indent);
    push_block_scalar_body(buf, value, marker, body_indent);
}

/// The header of a block scalar: the `|`/`>` marker, its indentation indicator
/// when it needs one, and its chomping indicator, without the line break that
/// ends the header line. `indentation` is how far the body sits past the
/// parent node's indentation, the number an indentation indicator holds. Split
/// from [`push_block_scalar_body`] so a comment can close the header line
/// (`key: | # note`), the one place a block scalar's trailing comment can go.
pub(crate) fn push_block_scalar_header(
    buf: &mut Output,
    value: &str,
    marker: u8,
    indentation: usize,
) {
    let trailing = value.bytes().rev().take_while(|&b| b == b'\n').count();
    let body = value.trim_end_matches('\n');

    buf.push(marker);

    if needs_indentation_indicator(body) {
        // An indentation indicator is a single digit; the emitters indent by
        // two or four columns.
        debug_assert!((1..=9).contains(&indentation));
        buf.push(b'0' + indentation as u8);
    }

    match trailing {
        0 => buf.push(b'-'),
        1 if body.is_empty() => buf.push(b'+'),
        1 => {}
        _ => buf.push(b'+'),
    }
}

/// Whether a block scalar body needs an explicit indentation indicator: its
/// first line with content starts with a space. Leading empty lines are
/// written without any spaces, so they never take part in the detection.
pub(crate) fn needs_indentation_indicator(body: &str) -> bool {
    body.trim_start_matches('\n').starts_with(' ')
}

/// The rest of a block scalar after its header: the line break that ends the
/// header line, then the body lines at the absolute column `body_indent`.
///
/// A literal body is the value's lines as they are. A folded body (`marker`
/// is `>`) differs in one place: a line break between two text lines (lines
/// that do not start with a space or a tab) folds. A single one reads back as
/// a space, and of several, the first is dropped. So between two text lines
/// the folded body writes one empty line more than the value holds. Line
/// breaks next to a more-indented line, leading empty lines and trailing ones
/// are read as written and need nothing extra.
pub(crate) fn push_block_scalar_body(
    buf: &mut Output,
    value: &str,
    marker: u8,
    body_indent: usize,
) {
    let trailing = value.bytes().rev().take_while(|&b| b == b'\n').count();
    let body = value.trim_end_matches('\n');
    let folded = marker == b'>';

    buf.push(b'\n');

    let mut after_text_line = false;
    for line in body.split('\n') {
        if line.is_empty() {
            buf.push(b'\n');
            continue;
        }

        if folded {
            let text_line = !line.starts_with([' ', '\t']);
            if text_line && after_text_line {
                buf.push(b'\n');
            }
            after_text_line = text_line;
        }

        buf.push_spaces(body_indent);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
    }

    // For "keep", emit the blank lines beyond the single implicit newline.
    for _ in 1..trailing {
        buf.push(b'\n');
    }
}

/// Append `value` to `buf` as a single-quoted YAML scalar, doubling any `'`.
pub(crate) fn push_single_quoted(buf: &mut Output, value: &str) {
    buf.push(b'\'');
    push_single_quoted_body(buf, value);
    buf.push(b'\'');
}

/// Append `value` to `buf` as a double-quoted YAML scalar, escaping the
/// characters YAML requires inside double quotes (see [`double_quoted_body`]).
pub(crate) fn push_double_quoted(buf: &mut Output, value: &str) {
    push_escaped_double_quoted(buf, value, true);
}

/// Append `value` to `buf` as a double-quoted YAML scalar, with the YAML 1.1
/// line breaks escaped or kept raw per `escape_yaml_11_breaks` (see
/// [`push_double_quoted_body`]).
pub(crate) fn push_escaped_double_quoted(
    buf: &mut Output,
    value: &str,
    escape_yaml_11_breaks: bool,
) {
    buf.push(b'"');
    push_double_quoted_body(buf, value, escape_yaml_11_breaks);
    buf.push(b'"');
}

/// Whether `written`, a mapping key as emitted up to the `:` that will follow
/// it, is too long to read back as an implicit key (more than
/// [`crate::limits::MAX_IMPLICIT_KEY_CHARS`] characters). Such a key has to be
/// written in the explicit `? key` form instead. The limit counts characters;
/// a byte length within it already settles the common case, and counting stops
/// at the first character past it.
pub(crate) fn exceeds_implicit_key_limit(written: &[u8]) -> bool {
    let limit = crate::limits::MAX_IMPLICIT_KEY_CHARS;
    // Every character has exactly one byte that is not a UTF-8 continuation
    // byte (`0b10xx_xxxx`).
    written.len() > limit
        && written
            .iter()
            .filter(|&&byte| byte & 0xC0 != 0x80)
            .nth(limit)
            .is_some()
}

/// Byte column at the current output position.
pub(crate) fn current_column(buf: &[u8]) -> usize {
    buf.iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(buf.len(), |newline| buf.len() - newline - 1)
}

/// Append `value` to `buf` as a quoted scalar, in single quotes when `single`
/// and else as [`push_escaped_double_quoted`] writes it, folded to stay within
/// `width`. Its further lines start at the column `cont_indent`.
pub(crate) fn push_folded_quoted(
    buf: &mut Output,
    value: &str,
    single: bool,
    escape_yaml_11_breaks: bool,
    cont_indent: usize,
    width: usize,
) {
    let mut body = Output::default();
    let quote = if single {
        push_single_quoted_body(&mut body, value);
        b'\''
    } else {
        push_double_quoted_body(&mut body, value, escape_yaml_11_breaks);
        b'"'
    };
    let Ok(body) = body.into_bytes() else {
        buf.fail();
        return;
    };

    buf.push(quote);
    push_folded(buf, &body, cont_indent, width);
    buf.push(quote);
}

/// Fold an escaped quoted-scalar body at isolated spaces, preserving its value.
fn push_folded(buf: &mut Output, bytes: &[u8], cont_indent: usize, width: usize) {
    let breakable = |i: usize| -> bool {
        bytes[i] == b' '
            && i > 0
            && bytes[i - 1] != b' '
            && bytes.get(i + 1).is_some_and(|&b| b != b' ')
    };
    let next_break = |from: usize| (from..bytes.len()).find(|&i| breakable(i));

    let mut col = current_column(buf);
    let mut pos = 0;
    while let Some(brk) = next_break(pos) {
        buf.extend_from_slice(&bytes[pos..brk]);
        col += brk - pos;
        // Look ahead to the next unbreakable piece to decide fold vs. space.
        let after = brk + 1;
        let piece_end = next_break(after).unwrap_or(bytes.len());
        if col + 1 + (piece_end - after) > width {
            buf.push(b'\n');
            buf.push_spaces(cont_indent);
            col = cont_indent;
        } else {
            buf.push(b' ');
            col += 1;
        }
        pos = after;
    }
    buf.extend_from_slice(&bytes[pos..]);
}

#[cfg(test)]
mod tests {
    use super::{
        block_scalar_capable, canonical_float, contains_yaml_11_line_break, is_non_printable,
        loaded_block_scalar_capable, needs_escape, push_block_scalar, push_canonical_float,
        push_double_quoted, push_escaped_double_quoted, push_single_quoted, single_capable,
        use_literal_block,
    };
    use crate::fallible::Output;
    use crate::scanner::first_non_printable;

    /// Write `value` as a mapping value's block scalar (parent at column 0,
    /// body at column 2), returning the header and body text.
    fn block(value: &str, marker: u8) -> String {
        let mut buf = Output::default();
        push_block_scalar(&mut buf, value, marker, 0, 2);
        String::from_utf8(buf.into_bytes().unwrap()).unwrap()
    }

    #[test]
    fn literal_block_headers_and_bodies() {
        // `(value, expected header line + body)` for a `|` scalar under a key.
        let cases: &[(&str, &str)] = &[
            ("a\nb\n", "|\n  a\n  b\n"),
            ("a\nb", "|-\n  a\n  b\n"),
            ("a\n\n\n", "|+\n  a\n\n\n"),
            ("", "|-\n\n"),
            ("\n", "|+\n\n"),
            ("\n\n", "|+\n\n\n"),
            ("\n\nx\n", "|\n\n\n  x\n"),
            ("a \nb\t\n", "|\n  a \n  b\t\n"),
            ("\tx\n", "|\n  \tx\n"),
            // Leading spaces on the first line with content need the indicator,
            // which counts from the parent's indentation.
            (" x\ny\n", "|2\n   x\n  y\n"),
            ("\n  x", "|2-\n\n    x\n"),
            ("  \nx\n", "|2\n    \n  x\n"),
            (" \n\n", "|2+\n   \n\n"),
        ];
        for (value, expected) in cases {
            assert_eq!(block(value, b'|'), *expected, "value {value:?}");
        }
    }

    #[test]
    fn folded_block_spells_line_breaks_the_way_folding_reads_them() {
        // `(value, expected header line + body)` for a `>` scalar under a key.
        // Between two text lines a folded body needs one empty line more than
        // the value has; next to a more-indented line it needs none.
        let cases: &[(&str, &str)] = &[
            ("ab cd\n", ">\n  ab cd\n"),
            ("ab\ncd\n", ">\n  ab\n\n  cd\n"),
            ("ab\n\ncd", ">-\n  ab\n\n\n  cd\n"),
            ("a\n  b\nc\n", ">\n  a\n    b\n  c\n"),
            ("a\n\tb\nc\n", ">\n  a\n  \tb\n  c\n"),
            ("a\n\n  b\n\nc\n", ">\n  a\n\n    b\n\n  c\n"),
            ("\nfirst\nsecond\n", ">\n\n  first\n\n  second\n"),
            ("a \nb\n\n", ">+\n  a \n\n  b\n\n"),
            ("  lead\nrest\n", ">2\n    lead\n  rest\n"),
            ("", ">-\n\n"),
            ("\n", ">+\n\n"),
        ];
        for (value, expected) in cases {
            assert_eq!(block(value, b'>'), *expected, "value {value:?}");
        }
    }

    #[test]
    fn block_scalars_read_back_as_their_value() {
        // Every writer output reads back through the scanner as the value it
        // was written from, in both styles, at several parent indentations
        // (including the document root, -1) and indentation steps.
        let values = [
            "a\nb\n",
            "ab\n\ncd\n",
            "a\n  b\n\n c\nd",
            " x\ny\n",
            "\n\n  x\n\n",
            "  \n\t\nx \n",
            "#a\n---\n...\n",
            "",
            "\n",
            "\n\n\n",
            "x",
            "   ",
            "a\n\n\n b\n\nc\n\n\n",
        ];
        for value in values {
            for marker in *b"|>" {
                for (parent, step) in [(-1, 2), (0, 2), (0, 4), (2, 2), (4, 4), (6, 2)] {
                    let parent_column = parent.max(0) as usize;
                    let mut buf = Output::default();
                    push_block_scalar(&mut buf, value, marker, parent_column, parent_column + step);
                    let text = String::from_utf8(buf.into_bytes().unwrap()).unwrap();
                    let reread = crate::scanner::reread_block_scalar(&text, parent).unwrap();
                    assert_eq!(
                        reread.as_deref(),
                        Some(value),
                        "value {value:?}, marker {}, parent {parent}, step {step}: {text:?}",
                        marker as char
                    );
                }
            }
        }
    }

    #[test]
    fn block_scalars_cannot_hold_carriage_returns_or_controls() {
        assert!(block_scalar_capable("a\n\tb \u{a0}\u{feff}"));
        assert!(!block_scalar_capable("a\rb"));
        assert!(!block_scalar_capable("a\u{1}b"));
        assert!(!block_scalar_capable("a\u{fffe}b"));
    }

    #[test]
    fn canonical_float_special_values() {
        assert_eq!(canonical_float(f64::INFINITY), ".inf");
        assert_eq!(canonical_float(f64::NEG_INFINITY), "-.inf");
        assert_eq!(canonical_float(f64::NAN), ".nan");
    }

    #[test]
    fn canonical_float_appends_dot_zero_for_whole_numbers() {
        // A whole number must come back spelled as a float so it reparses as one.
        assert_eq!(canonical_float(1.0), "1.0");
        assert_eq!(canonical_float(-42.0), "-42.0");
        assert_eq!(canonical_float(0.0), "0.0");
    }

    #[test]
    fn canonical_float_keeps_existing_dot() {
        // A value already spelled with a dot must be left untouched. Turning the
        // `||` in the suffix check into `&&` would wrongly re-suffix `1.5` as
        // `1.5.0`, so this pins that branch.
        assert_eq!(canonical_float(1.5), "1.5");
        assert_eq!(canonical_float(0.0001), "0.0001");
    }

    #[test]
    fn canonical_float_uses_scientific_notation_for_extreme_magnitudes() {
        // Large or small magnitudes use scientific notation (matching PyYAML and
        // Python's repr), with a dotted mantissa and a signed exponent.
        assert_eq!(canonical_float(1e308), "1.0e+308");
        assert_eq!(canonical_float(6.022e23), "6.022e+23");
        assert_eq!(canonical_float(1e-10), "1.0e-10");
        assert_eq!(canonical_float(1e-5), "1.0e-05");
        assert_eq!(canonical_float(-1e300), "-1.0e+300");
        // The thresholds: 1e15 stays decimal, 1e16 switches to scientific.
        assert_eq!(canonical_float(1e15), "1000000000000000.0");
        assert_eq!(canonical_float(1e16), "1.0e+16");
    }

    #[test]
    fn push_canonical_float_reads_only_its_own_text() {
        // The spelling is built after whatever the buffer already holds. A dot
        // or an `e` in that earlier text must not count as the float's own, or
        // `3.0` would lose its `.0` and `1e20` would take the wrong exponent.
        let mut out = Output::default();
        out.push_str("a.b e9: ");
        push_canonical_float(&mut out, 3.0);
        assert_eq!(*out, *b"a.b e9: 3.0");
        out.push_str(", ");
        push_canonical_float(&mut out, 1e20);
        assert_eq!(*out, *b"a.b e9: 3.0, 1.0e+20");
        out.push_str(", ");
        push_canonical_float(&mut out, -2.5e-7);
        assert_eq!(*out, *b"a.b e9: 3.0, 1.0e+20, -2.5e-07");
    }

    #[test]
    fn single_quoted_doubles_apostrophes() {
        let mut buf = Output::default();
        push_single_quoted(&mut buf, "it's a 'test'");
        assert_eq!(*buf, *b"'it''s a ''test'''");
    }

    #[test]
    fn single_quoted_passes_other_text_through() {
        let mut buf = Output::default();
        push_single_quoted(&mut buf, "plain");
        assert_eq!(*buf, *b"'plain'");
    }

    #[test]
    fn double_quoted_escapes_each_special_character() {
        // One case per escaped arm, so deleting any arm changes the output.
        let cases: &[(&str, &[u8])] = &[
            ("a\"b", b"\"a\\\"b\""),
            ("a\\b", b"\"a\\\\b\""),
            ("a\nb", b"\"a\\nb\""),
            ("a\rb", b"\"a\\rb\""),
            ("a\tb", b"\"a\\tb\""),
            ("a\0b", b"\"a\\0b\""),
            // DEL and a C0 control escape as `\xNN`.
            ("a\x7fb", b"\"a\\x7fb\""),
            ("a\x01b", b"\"a\\x01b\""),
            // The C1 controls escape as `\xNN` too (a raw one is not printable and
            // would make YAML `loads` rejects), except NEL (`U+0085`).
            ("a\u{80}b", b"\"a\\x80b\""),
            ("a\u{9f}b", b"\"a\\x9fb\""),
            // The non-characters need the wider `\uNNNN` form.
            ("a\u{fffe}b", b"\"a\\ufffeb\""),
            ("a\u{ffff}b", b"\"a\\uffffb\""),
        ];
        for (input, expected) in cases {
            let mut buf = Output::default();
            push_double_quoted(&mut buf, input);
            assert_eq!(*buf, **expected, "input {input:?}");
        }
    }

    #[test]
    fn nbsp_passes_through_double_quoted() {
        // NBSP (`U+00A0`) is printable, so it stays raw rather than being swept
        // up with the neighboring C1 controls.
        let mut buf = Output::default();
        push_double_quoted(&mut buf, "a\u{a0}b");
        assert_eq!(*buf, *"\"a\u{a0}b\"".as_bytes());
    }

    #[test]
    fn yaml_11_line_breaks_escape_in_double_quotes() {
        // PyYAML breaks lines on NEL, LS and PS, so a new scalar spells them
        // with YAML's own escapes rather than writing them raw.
        let mut buf = Output::default();
        push_double_quoted(&mut buf, "\u{85}a\u{2028}b\u{2029}");
        assert_eq!(*buf, *b"\"\\Na\\Lb\\P\"");
    }

    #[test]
    fn loaded_double_quoted_body_can_keep_yaml_11_line_breaks() {
        // A loaded scalar whose source held them raw keeps them raw, so an
        // unedited document re-emits byte for byte; the other escapes still
        // apply.
        let mut buf = Output::default();
        push_escaped_double_quoted(&mut buf, "a\u{85}\u{2028}\u{2029}\nb", false);
        assert_eq!(*buf, *"\"a\u{85}\u{2028}\u{2029}\\nb\"".as_bytes());
    }

    #[test]
    fn yaml_11_line_breaks_rule_out_every_unescaped_style() {
        for value in [
            "a\u{85}b",
            "a\u{2028}b",
            "a\u{2029}b",
            "\u{2028}",
            "a\n\u{2029}\n",
        ] {
            assert!(!single_capable(value), "single {value:?}");
            assert!(!block_scalar_capable(value), "block {value:?}");
            assert!(!use_literal_block(value), "literal {value:?}");
            assert!(contains_yaml_11_line_break(value), "contains {value:?}");
            assert!(loaded_block_scalar_capable(value), "loaded block {value:?}");
        }
        assert!(!contains_yaml_11_line_break("plain ascii"));
        assert!(!contains_yaml_11_line_break(
            "h\u{e9}llo \u{a0} \u{2027}\u{202a}"
        ));
    }

    #[test]
    fn is_non_printable_is_what_the_scanner_refuses() {
        let mut buffer = [0; 4];
        for c in '\0'..=char::MAX {
            let text: &str = c.encode_utf8(&mut buffer);
            assert_eq!(
                first_non_printable(text),
                is_non_printable(c).then_some(c),
                "{c:?}"
            );
        }
    }

    #[test]
    fn needs_escape_covers_non_printables_and_yaml_11_line_breaks() {
        for c in [
            '\u{85}', '\u{2028}', '\u{2029}', '\u{1}', '\u{7f}', '\u{80}', '\u{fffe}',
        ] {
            assert!(needs_escape(c), "{c:?}");
        }
        for c in [
            'a', '\t', '\n', '\u{a0}', '\u{2027}', '\u{202a}', '\u{feff}',
        ] {
            assert!(!needs_escape(c), "{c:?}");
        }
    }

    #[test]
    fn double_quoted_passes_ordinary_text_through() {
        let mut buf = Output::default();
        push_double_quoted(&mut buf, "héllo");
        assert_eq!(*buf, *"\"héllo\"".as_bytes());
    }
}
