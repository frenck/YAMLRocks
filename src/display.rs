//! Text from the input, made safe to show in a message.
//!
//! An error or a log record often names something the document holds: a key, an
//! anchor, a file to include. A double-quoted scalar can hold any character
//! through an escape, so shown as it is, such a name can move the cursor of a
//! terminal, reorder the text around it, or start a line that looks like a
//! record of its own. It can also be megabytes long.
//!
//! So every message shows it through [`shown`], or [`shown_path`] for a path.
//! The result is for reading, not for parsing back: a backslash in the text
//! stays a single one.

use std::borrow::Cow;
use std::path::Path;

use crate::emit_util::needs_escape;

/// How many characters of a name a message shows before it cuts it off.
pub(crate) const MAX_CHARS: usize = 100;

/// The same for a path, of a file or of a value in the document. Its end says
/// the most, so a path of any realistic length is shown whole.
const MAX_PATH_CHARS: usize = 1000;

/// `text` with every unsafe character escaped, cut off with `...` past
/// [`MAX_CHARS`] characters.
pub(crate) fn shown(text: &str) -> Cow<'_, str> {
    shown_up_to(text, MAX_CHARS)
}

/// [`shown`] for a path, which gets more room.
pub(crate) fn shown_path(path: impl AsRef<Path>) -> String {
    shown_up_to(&path.as_ref().to_string_lossy(), MAX_PATH_CHARS).into_owned()
}

fn shown_up_to(text: &str, max_chars: usize) -> Cow<'_, str> {
    // The length goes first, so a huge text is not read to its end.
    let fits = text.chars().nth(max_chars).is_none();
    if fits && !text.chars().any(is_unsafe) {
        return Cow::Borrowed(text);
    }

    let mut out = String::new();
    if push_shown(&mut out, text, max_chars).is_none() {
        out.push_str("...");
    }
    Cow::Owned(out)
}

/// Append `text` to `out`, escaped, as far as it fits in `room` characters. An
/// escape is never cut in half. Returns the room left, or `None` when not all
/// of it fit.
pub(crate) fn push_shown(out: &mut String, text: &str, mut room: usize) -> Option<usize> {
    for ch in text.chars() {
        if is_unsafe(ch) {
            let escape = escape_of(ch);
            room = room.checked_sub(escape.len())?;
            out.push_str(&escape);
        } else {
            room = room.checked_sub(1)?;
            out.push(ch);
        }
    }
    Some(room)
}

/// Whether showing `ch` as it is can do something else than print it. On top of
/// what the emitter escapes, that is the whitespace a YAML document may hold
/// raw, and the characters that change the direction of the text around them.
fn is_unsafe(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n'
            | '\r'
            | '\u{61c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    ) || needs_escape(ch)
}

/// The escape for `ch`, as a double-quoted scalar writes it. YAML's `\N`, `\L`
/// and `\P` are left out: few readers know those, and the number can be looked
/// up.
fn escape_of(ch: char) -> Cow<'static, str> {
    match ch {
        '\0' => "\\0".into(),
        '\t' => "\\t".into(),
        '\n' => "\\n".into(),
        '\r' => "\\r".into(),
        '\u{1b}' => "\\e".into(),
        '\0'..='\u{ff}' => format!("\\x{:02x}", ch as u32).into(),
        _ => format!("\\u{:04x}", ch as u32).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{shown, shown_path, Cow, MAX_CHARS, MAX_PATH_CHARS};

    #[test]
    fn clean_short_text_is_borrowed() {
        for text in ["", "plain", "a b", r"C:\new", "'\"", "é 日本 🎉"] {
            assert!(matches!(shown(text), Cow::Borrowed(same) if same == text));
        }
    }

    #[test]
    fn unsafe_characters_are_escaped() {
        for (text, expected) in [
            ("\0\t\n\r\u{1b}", r"\0\t\n\r\e"),
            ("\u{1}\u{7f}\u{80}\u{85}\u{9f}", r"\x01\x7f\x80\x85\x9f"),
            ("\u{2028}\u{2029}\u{ffff}", r"\u2028\u2029\uffff"),
            ("\u{61c}\u{200e}\u{200f}", r"\u061c\u200e\u200f"),
            (
                "\u{202a}\u{202e}\u{2066}\u{2069}",
                r"\u202a\u202e\u2066\u2069",
            ),
            ("a\\b\nc", r"a\b\nc"),
        ] {
            assert_eq!(shown(text), expected);
        }
    }

    #[test]
    fn long_text_is_cut_between_characters() {
        let exact = "é".repeat(MAX_CHARS);
        assert_eq!(shown(&exact), exact);
        assert_eq!(shown(&format!("{exact}é")), format!("{exact}..."));

        // The escape does not fit in the one character left.
        let almost = "x".repeat(MAX_CHARS - 1);
        assert_eq!(shown(&format!("{almost}\n")), format!("{almost}..."));
    }

    #[test]
    fn a_path_gets_more_room() {
        let long = "d/".repeat(MAX_CHARS);
        assert_eq!(shown_path(&long), long);
        assert_eq!(shown_path("a\nb"), r"a\nb");

        let huge = "d".repeat(MAX_PATH_CHARS + 1);
        assert_eq!(
            shown_path(&huge),
            format!("{}...", "d".repeat(MAX_PATH_CHARS))
        );
    }
}
