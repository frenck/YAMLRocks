use super::token::Span;

/// A comment extracted during scanning, retained only on the round-trip path.
///
/// Comments are reattached to AST nodes by the composer using their `span`
/// (line/column proximity), so no position classification is stored here.
#[derive(Debug, Clone)]
pub struct Comment {
    /// The comment text, with the leading `#` and one optional space removed and
    /// any trailing whitespace trimmed.
    pub text: String,
    /// Whether the text stands right behind the `#` (`#note`), without that
    /// optional space. Never set for a comment without text.
    pub unspaced: bool,
    /// The trimmed white space the line ends in. For a comment without text it
    /// is all there is behind the `#`, the optional space included.
    pub line_end_blanks: String,
    /// Source location of the `#`.
    pub span: Span,
}

/// How one comment is written, from behind its `#` to the end of its line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommentText<'a> {
    /// See [`Comment::text`].
    pub text: &'a str,
    /// See [`Comment::unspaced`].
    pub unspaced: bool,
    /// See [`Comment::line_end_blanks`].
    pub line_end_blanks: &'a str,
}

impl<'a> CommentText<'a> {
    /// Take apart `behind_sign`, what a line holds behind the `#` of its
    /// comment.
    pub fn split(behind_sign: &'a str) -> Self {
        let behind_space = behind_sign.strip_prefix(' ');
        let untrimmed = behind_space.unwrap_or(behind_sign);
        let text = untrimmed.trim_end();

        if text.is_empty() {
            return Self {
                text,
                unspaced: false,
                line_end_blanks: behind_sign,
            };
        }
        Self {
            text,
            unspaced: behind_space.is_none(),
            line_end_blanks: &untrimmed[text.len()..],
        }
    }

    /// The `#` the text is written behind, with the space that goes between
    /// the two. A comment without text has none: it is a lone `#`.
    pub fn sign(self) -> &'static str {
        if self.text.is_empty() || self.unspaced {
            "#"
        } else {
            "# "
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CommentText;

    /// What stands behind the `#` comes apart into the text, whether a space
    /// is in front of it, and the blanks at the end, and is put together again
    /// as it was.
    #[test]
    fn a_comment_comes_apart_and_goes_together_again() {
        for (behind_sign, text, unspaced, line_end_blanks) in [
            (" note", "note", false, ""),
            ("note", "note", true, ""),
            ("  note \t", " note", false, " \t"),
            ("note  ", "note", true, "  "),
            ("\tnote", "\tnote", true, ""),
            ("##", "##", true, ""),
            ("!shebang", "!shebang", true, ""),
            ("", "", false, ""),
            (" ", "", false, " "),
            ("\t", "", false, "\t"),
        ] {
            let comment = CommentText::split(behind_sign);

            assert_eq!(
                comment,
                CommentText {
                    text,
                    unspaced,
                    line_end_blanks
                },
                "{behind_sign:?}"
            );
            assert_eq!(
                format!("{}{text}{line_end_blanks}", comment.sign()),
                format!("#{behind_sign}")
            );
        }
    }
}
