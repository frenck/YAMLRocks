//! The text a document or an included file was loaded from, and the character
//! each byte of it is in.

use std::ops::Deref;
use std::sync::{Arc, OnceLock};

use crate::fallible::{self, OutOfMemory};

/// The text of each file a document was read from, by `file_id`. `None` for a
/// file without a text.
pub type FileSources = [Option<Arc<SourceText>>];

/// The text of the file `file_id`, when it has one.
pub fn text_of(sources: &FileSources, file_id: u32) -> Option<&str> {
    sources
        .get(file_id as usize)?
        .as_deref()
        .map(|text| &**text)
}

/// How many bytes one entry of the character index covers. A lookup counts
/// through at most this many, and the index takes 8 bytes for each of them.
const BLOCK: usize = 256;

/// A loaded text. The document, the documents loaded from the same stream and
/// the tree snapshots share it, and with it the index of its characters.
#[derive(Debug)]
pub struct SourceText {
    text: String,
    /// The number of characters in front of each [`BLOCK`] of bytes, or nothing
    /// for a text in ASCII, where a character is a byte. Built when a character
    /// offset is first asked for: most documents are never asked.
    characters_before: OnceLock<Vec<usize>>,
}

impl SourceText {
    /// Share `text`, without counting its characters yet.
    pub fn new(text: String) -> Arc<Self> {
        Arc::new(Self {
            text,
            characters_before: OnceLock::new(),
        })
    }

    /// The number of characters in front of the byte at `offset`, which is
    /// where a Python `str` of this text has it.
    pub fn char_offset(&self, offset: usize) -> Result<usize, OutOfMemory> {
        let blocks = match self.characters_before.get() {
            Some(blocks) => blocks,
            None => {
                let blocks = self.count_characters()?;
                self.characters_before.get_or_init(|| blocks)
            }
        };
        if blocks.is_empty() {
            return Ok(offset);
        }

        let bytes = self.text.as_bytes();
        let offset = offset.min(bytes.len());
        // An offset at the end of a text of whole blocks is in no block.
        let block = (offset / BLOCK).min(blocks.len() - 1);
        Ok(blocks[block] + characters_in(&bytes[block * BLOCK..offset]))
    }

    fn count_characters(&self) -> Result<Vec<usize>, OutOfMemory> {
        if self.text.is_ascii() {
            return Ok(Vec::new());
        }

        let mut total = 0;
        fallible::gather(self.text.as_bytes().chunks(BLOCK).map(|block| {
            let before = total;
            total += characters_in(block);
            before
        }))
    }
}

/// The number of characters that start in `bytes`: every byte of UTF-8 starts
/// one, except a continuation byte (`10xxxxxx`).
fn characters_in(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&byte| byte & 0xC0 != 0x80).count()
}

impl Deref for SourceText {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_counts_as_chars(text: &str) {
        let source = SourceText::new(text.to_owned());
        let starts = text.char_indices().map(|(offset, _)| offset);
        for (index, offset) in starts.chain([text.len()]).enumerate() {
            assert_eq!(source.char_offset(offset), Ok(index), "byte {offset}");
        }
    }

    #[test]
    fn a_character_of_any_width_counts_as_one() {
        assert_counts_as_chars("");
        assert_counts_as_chars("key: value\n");
        assert_counts_as_chars("\u{FEFF}é: 日本 🎉\n");
    }

    #[test]
    fn characters_are_counted_across_blocks() {
        // Lengths around a whole number of blocks, with a character on the
        // edge of two of them.
        for length in [BLOCK - 1, BLOCK, BLOCK + 1, 3 * BLOCK] {
            assert_counts_as_chars(&"a".repeat(length));
            assert_counts_as_chars(&format!("é{}", "a".repeat(length - 2)));
            assert_counts_as_chars(&format!("{}🎉é", "a".repeat(length - 2)));
            assert_counts_as_chars(&"日".repeat(length));
        }
    }
}
