//! The composer on the pull parser against the old composer ([`super::oracle`]).
//!
//! Both build their trees through the same [`ComposeState`](super::ComposeState),
//! so what this compares is how each reads its parser's events. For one input
//! it holds every way the entry points compose against the old composer: the
//! round-trip stream (the whole tree with spans and comments, and the bytes
//! the emitter writes for it), every document with its source slice, a
//! composition under another file id, and both readings under the data rules.
//! The only differences allowed are the ones the pull parser is known for:
//! the constructs it rejects and the old grammar read past (see
//! [`is_stricter`]), and where a complex key is reported (see
//! [`same_error`]). It goes, with the oracle, in B6.

use crate::decode::{DecodeError, DecodeErrorKind};
use crate::encode::NullStyle;
use crate::parser::pull::is_stricter;
use crate::parser::ParseOptions;

use super::super::ast::{YamlNode, YamlNodeKind};
use super::super::data_rules::{DataReading, DataRules};
use super::super::emit::emit_stream_with;
use super::{oracle, Composer, Composition};

/// How the two composers compare on one input.
#[derive(Debug)]
pub(crate) enum Comparison {
    /// Both accept it and compose the same trees, or both reject it with the
    /// same error.
    Same,
    /// The composer rejects a construct the old grammar read past (see
    /// [`is_stricter`]).
    Stricter,
    /// A difference, described.
    Differ(String),
}

/// The file id the file-id composition runs under. Not 0, so a span that
/// lost it shows.
const FILE_ID: u32 = 7;

/// One way the entry points compose: what [`Composer::new`] and
/// [`Composer::compose`] take besides the input.
#[derive(Clone, Copy, Debug)]
struct Reading {
    file_id: u32,
    data: Option<DataRules>,
    keep_empty: bool,
}

/// Compose `input` with both composers under `options`, every way the entry
/// points do, and say how they compare.
pub(crate) fn compare_composers(input: &str, options: ParseOptions) -> Comparison {
    let mut readings = vec![
        // `compose_stream_with`, and so `compose` and `compose_with`.
        Reading {
            file_id: 0,
            data: None,
            keep_empty: false,
        },
        // `compose_all` and `compose_all_with_source`.
        Reading {
            file_id: 0,
            data: None,
            keep_empty: true,
        },
        // `compose_with_file_id`, for an included file.
        Reading {
            file_id: FILE_ID,
            data: None,
            keep_empty: false,
        },
    ];
    // `compose_data` and `compose_all_data`, for an annotated load.
    for reject_complex_keys in [false, true] {
        for keep_empty in [false, true] {
            readings.push(Reading {
                file_id: 0,
                data: Some(DataRules {
                    reject_complex_keys,
                }),
                keep_empty,
            });
        }
    }

    let mut stricter = false;
    for reading in readings {
        let compose = |old: bool| {
            let data = reading.data.map(DataReading::new);
            if old {
                oracle::compose(input, reading.file_id, options, data, reading.keep_empty)
            } else {
                Composer::new(input, reading.file_id, options, data).compose(reading.keep_empty)
            }
        };

        let difference = match (compose(true), compose(false)) {
            (Ok(old), Ok(new)) => compositions_differ(old, new, reading.keep_empty),
            (Ok(_), Err(new)) if is_stricter(&new.message, new.span, None) => {
                stricter = true;
                None
            }
            (Err(old), Err(new)) if is_stricter(&new.message, new.span, Some(&old)) => {
                stricter = true;
                None
            }
            // The old composer checks a key once its value is composed, so it
            // can reject a complex key before it reaches a construct in the
            // value that the composer rejects first. Without that check the
            // old composer reads on, the way the comparison above needs.
            (Err(old), Err(new))
                if old.kind == DecodeErrorKind::ComplexKey
                    && is_stricter_past_complex_keys(input, options, reading, &new) =>
            {
                stricter = true;
                None
            }
            (Err(old), Err(new)) if same_error(input, &old, &new) => None,
            (old, new) => Some(format!(
                "they disagree on the input\n    old composer: {}\n    composer:     {}",
                outcome(&old),
                outcome(&new)
            )),
        };

        if let Some(difference) = difference {
            return Comparison::Differ(format!(
                "the composers differ\n  input:   {input:?}\n  options: {options:?}\n  reading: {reading:?}\n  {difference}"
            ));
        }
    }

    if stricter {
        Comparison::Stricter
    } else {
        Comparison::Same
    }
}

/// Whether `new`, the composer's error under `reading`, is one the pull
/// parser is stricter about than the old composer is once it composes with
/// complex keys allowed.
fn is_stricter_past_complex_keys(
    input: &str,
    options: ParseOptions,
    reading: Reading,
    new: &DecodeError,
) -> bool {
    let data = Some(DataReading::new(DataRules::default()));
    let old = oracle::compose(input, reading.file_id, options, data, reading.keep_empty);
    is_stricter(&new.message, new.span, old.as_ref().err())
}

/// Whether the two composers reject alike: the same kind and message at the
/// same position.
///
/// The one known exception is a complex key under the data rules, such as
/// `{a: 1}: b`. The old composer reports it at the `Key` marker the scanner
/// inserts after the fact, which has the key's line and column but the offset
/// of its `:`. The composer reports it where the key starts, as the decoder
/// behind `loads` does, so only the offset differs. The composer's offset must
/// still be the one its line and column name, or a wrong offset would pass.
fn same_error(input: &str, old: &DecodeError, new: &DecodeError) -> bool {
    if old.kind != new.kind || old.message != new.message {
        return false;
    }

    let position = |error: &DecodeError| (error.span.line, error.span.column, error.span.file_id);
    match old.kind {
        DecodeErrorKind::ComplexKey => {
            position(old) == position(new)
                && line_and_column_at(input, new.span.offset)
                    == Some((new.span.line, new.span.column))
        }
        _ => old.span == new.span,
    }
}

/// The 0-based line and column of byte `offset` in `input`, counted the way
/// the scanner counts them: per character, a CRLF as one line break, and a
/// leading byte order mark not at all.
///
/// No position is ever reported inside the byte order mark, or at the `\n`
/// of a CRLF, so those offsets have no line and column: each shares its
/// line and column with a neighbouring offset, and a wrong one would pass.
fn line_and_column_at(input: &str, offset: usize) -> Option<(u32, u32)> {
    let start = if input.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    if offset < start {
        return None;
    }

    // `get` also refuses an offset past the end or inside a character.
    let before = input.get(start..offset)?;
    if before.ends_with('\r') && input[offset..].starts_with('\n') {
        return None;
    }

    let (mut line, mut column) = (0, 0);
    let mut after_cr = false;
    for character in before.chars() {
        match character {
            // The `\n` of a CRLF ends the line its `\r` already ended.
            '\n' if after_cr => {}
            '\n' | '\r' => {
                line += 1;
                column = 0;
            }
            _ => column += 1,
        }
        after_cr = character == '\r';
    }

    Some((line, column))
}

/// An outcome, for a message.
fn outcome(result: &Result<Composition<'_>, DecodeError>) -> String {
    match result {
        Ok(composition) => format!("{} document(s)", composition.nodes.len()),
        Err(error) => format!("{:?} {error}", error.kind),
    }
}

/// Describe how two compositions of one input differ, if they do.
fn compositions_differ(
    old: Composition<'_>,
    new: Composition<'_>,
    keep_empty: bool,
) -> Option<String> {
    if old.nodes.len() != new.nodes.len() {
        return Some(format!(
            "document count: old {}, new {}",
            old.nodes.len(),
            new.nodes.len()
        ));
    }

    for (index, (old_root, new_root)) in old.nodes.iter().zip(&new.nodes).enumerate() {
        if let Some(difference) = node_difference(old_root, new_root) {
            return Some(format!("document {index}: {difference}"));
        }
    }

    let old_state = &old.state;
    let new_state = &new.state;
    if old.had_bom != new.had_bom {
        return Some(format!(
            "byte order mark: old {}, new {}",
            old.had_bom, new.had_bom
        ));
    }
    if old_state.document_starts != new_state.document_starts {
        return Some(format!(
            "document starts: old {:?}, new {:?}",
            old_state.document_starts, new_state.document_starts
        ));
    }
    if format!("{:?}", old_state.rootless_empty_documents)
        != format!("{:?}", new_state.rootless_empty_documents)
    {
        return Some(format!(
            "empty documents without a root: old {:?}, new {:?}",
            old_state.rootless_empty_documents, new_state.rootless_empty_documents
        ));
    }

    // What the emitter writes for the stream, as `to_yaml` on an unchanged
    // document does, and every document's source slice.
    if !keep_empty {
        let old_bytes = emit_stream_with(&old.into_stream(), NullStyle::default());
        let new_bytes = emit_stream_with(&new.into_stream(), NullStyle::default());
        if old_bytes != new_bytes {
            return Some(format!(
                "emitted stream:\n    old: {:?}\n    new: {:?}",
                String::from_utf8_lossy(&old_bytes),
                String::from_utf8_lossy(&new_bytes)
            ));
        }
    }

    None
}

/// Describe how two composed nodes differ, if they do: any field, down
/// through every child. Recurses once per level of nesting, so it grows the
/// stack as it goes, like every walk over a tree.
fn node_difference(old: &YamlNode, new: &YamlNode) -> Option<String> {
    crate::stack::guard(|| {
        // Every field but the children, written out so a new field cannot be
        // left out of the comparison.
        let YamlNode {
            kind: old_kind,
            span,
            end_offset,
            end_line,
            end_column,
            anchor,
            tag,
            comments,
            style,
            source,
            explicit_start,
            directives,
            leading_bom,
            empty_documents,
            synthetic,
            explicit_key,
        } = old;
        let old_fields = format!(
            "{span:?} end {end_offset} {end_line}:{end_column} anchor {anchor:?} tag {tag:?} {comments:?} {style:?} {source:?} start {explicit_start} {directives:?} bom {leading_bom} {empty_documents:?} synthetic {synthetic} explicit key {explicit_key}"
        );
        let YamlNode {
            kind: new_kind,
            span,
            end_offset,
            end_line,
            end_column,
            anchor,
            tag,
            comments,
            style,
            source,
            explicit_start,
            directives,
            leading_bom,
            empty_documents,
            synthetic,
            explicit_key,
        } = new;
        let new_fields = format!(
            "{span:?} end {end_offset} {end_line}:{end_column} anchor {anchor:?} tag {tag:?} {comments:?} {style:?} {source:?} start {explicit_start} {directives:?} bom {leading_bom} {empty_documents:?} synthetic {synthetic} explicit key {explicit_key}"
        );
        if old_fields != new_fields {
            return Some(format!(
                "node:\n    old: {old_fields}\n    new: {new_fields}"
            ));
        }

        match (old_kind, new_kind) {
            (YamlNodeKind::Mapping(old_pairs), YamlNodeKind::Mapping(new_pairs))
                if old_pairs.len() == new_pairs.len() =>
            {
                old_pairs.iter().zip(new_pairs).find_map(
                    |((old_key, old_value), (new_key, new_value))| {
                        node_difference(old_key, new_key)
                            .or_else(|| node_difference(old_value, new_value))
                    },
                )
            }
            (YamlNodeKind::Sequence(old_items), YamlNodeKind::Sequence(new_items))
                if old_items.len() == new_items.len() =>
            {
                old_items
                    .iter()
                    .zip(new_items)
                    .find_map(|(old_item, new_item)| node_difference(old_item, new_item))
            }
            (
                YamlNodeKind::Scalar(old_text, old_style),
                YamlNodeKind::Scalar(new_text, new_style),
            ) if old_text == new_text && old_style == new_style => None,
            (YamlNodeKind::Alias(old_name), YamlNodeKind::Alias(new_name))
                if old_name == new_name =>
            {
                None
            }
            (YamlNodeKind::Null, YamlNodeKind::Null) => None,
            _ => Some(format!(
                "kind at {span:?}: old {}, new {}",
                kind_summary(old_kind),
                kind_summary(new_kind)
            )),
        }
    })
}

/// A node kind without its children, for a message.
fn kind_summary(kind: &YamlNodeKind) -> String {
    match kind {
        YamlNodeKind::Scalar(text, style) => format!("scalar {text:?} {style:?}"),
        YamlNodeKind::Sequence(items) => format!("sequence of {}", items.len()),
        YamlNodeKind::Mapping(pairs) => format!("mapping of {}", pairs.len()),
        YamlNodeKind::Alias(name) => format!("alias {name:?}"),
        YamlNodeKind::Null => "null".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{compare_composers, line_and_column_at, same_error, Comparison};
    use crate::parser::pull::tests::{read_corpus_file, suite_cases, test_data, yaml_files};
    use crate::parser::ParseOptions;
    use crate::resolver::Schema;

    /// Compare the composers over `files`, under both readings, and print the
    /// tally. Every file must compose alike, or be one the composer rejects
    /// and the old one read past.
    fn compare_over(root: &Path, files: &[PathBuf]) {
        let mut tally = std::collections::BTreeMap::<&str, usize>::new();
        let mut failures = Vec::new();
        for path in files {
            let Some(input) = read_corpus_file(path) else {
                *tally.entry("not UTF-8, skipped").or_default() += 1;
                continue;
            };

            let name = path.strip_prefix(root).unwrap_or(path).display();
            for schema in [Schema::Yaml12, Schema::Yaml11PyYaml] {
                let outcome = match compare_composers(&input, ParseOptions::for_schema(schema)) {
                    Comparison::Same => "same",
                    Comparison::Stricter => {
                        println!("only the composer rejects {name} ({schema:?})");
                        "only the composer rejects"
                    }
                    Comparison::Differ(difference) => {
                        failures.push(format!("{name} ({schema:?}): {difference}"));
                        "differ"
                    }
                };
                *tally.entry(outcome).or_default() += 1;
            }
        }

        println!("{} files under {}", files.len(), root.display());
        for (outcome, count) in &tally {
            println!("  {outcome}: {count}");
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Run `check` on a thread with room for the deepest documents, as the
    /// corpora hold some.
    fn on_a_big_stack(check: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn(check)
            .expect("the thread starts")
            .join()
            .expect("the check passes");
    }

    #[test]
    fn the_composers_agree_on_the_suite_and_the_curated_corpus() {
        // Every case of the YAML test suite (when its submodule is checked
        // out), every file of the curated corpus, and the snapshot inputs.
        on_a_big_stack(|| {
            let root = test_data();
            let mut files: Vec<PathBuf> = suite_cases()
                .into_iter()
                .map(|case| case.join("in.yaml"))
                .collect();
            yaml_files(&root.join("corpus"), &mut files);
            yaml_files(&root.join("snapshots"), &mut files);
            compare_over(&root, &files);
        });
    }

    #[test]
    fn the_composers_agree_on_what_the_composer_keeps() {
        // The shapes the composer places by hand, and the details it reads
        // off the parser besides the nodes.
        for input in [
            // Missing values and empty keys.
            "a:\nb: 1\n",
            "? a\n",
            "?\n: v\n",
            ": v\n",
            "{a, b: , : c}\n",
            "[a: , : b, ? c]\n",
            "[[a]: b, {c: d}: , [e]]\n",
            "[&c c: d, !t e: f]\n",
            // A key that is its properties alone, found by the fuzzer: the
            // pair sits at the key, not at its properties.
            "[!t : x, &a\r: y, ? !t : z]\n",
            "[!:\r:]\n",
            // Empty entries, and dashes on a later line.
            "-\n- - a\n-   b\n-\n  # note\n  c\n",
            "k:\n-\n- x\nq:\n",
            // Properties with no node.
            "a: &x\nb: !t\nc: *x\n",
            // Empty documents, directives and markers.
            "--- # one\n...\n%YAML 1.2\n---\na: 1\n---\n...\n# end\n",
            "\u{feff}--- \n---\n",
            "%TAG !e! tag:example.com,2000:\n--- !e!x\nv\n",
            // Block scalars and folded plain scalars.
            "a: |\n  x\n\n  y\nb: >-\n  z\n  w\nc: one\n  two\n",
            // Complex keys, which the data rules may reject: only the offset
            // of the old composer's error may differ, and the composer's must
            // match its line and column, past a CRLF, a BOM or wide text.
            "{a: 1}: b\n",
            "? [1]\n: v\n",
            "\u{feff}x:\r\n  \u{e9}: 1\r\n  [a]: b\r\n",
        ] {
            for options in [
                ParseOptions::default(),
                ParseOptions::for_schema(Schema::Yaml11PyYaml),
            ] {
                assert!(
                    matches!(compare_composers(input, options), Comparison::Same),
                    "{:?}",
                    compare_composers(input, options)
                );
            }
        }
    }

    #[test]
    fn line_and_column_are_counted_like_the_scanner() {
        assert_eq!(line_and_column_at("{a: 1}: b\n", 0), Some((0, 0)));
        assert_eq!(line_and_column_at("a\r\nb", 3), Some((1, 0)));
        assert_eq!(line_and_column_at("a\rb\nc", 4), Some((2, 0)));
        assert_eq!(line_and_column_at("\u{feff}x: \u{e9}y", 8), Some((0, 4)));
        assert_eq!(line_and_column_at("\u{feff}x", 3), Some((0, 0)));
    }

    #[test]
    fn an_offset_no_error_can_sit_at_has_no_line_and_column() {
        // Inside the byte order mark, at the `\n` of a CRLF, and inside a
        // character: each would share its line and column with a real one.
        assert_eq!(line_and_column_at("\u{feff}x", 0), None);
        assert_eq!(line_and_column_at("\u{feff}x", 1), None);
        assert_eq!(line_and_column_at("a\r\nb", 2), None);
        assert_eq!(line_and_column_at("\u{e9}", 1), None);
    }

    #[test]
    fn a_complex_key_error_at_the_wrong_offset_is_a_difference() {
        use crate::decode::{DecodeError, DecodeErrorKind};
        use crate::scanner::Span;

        let input = "\u{feff}a:\r\n  [b]: c\r\n";
        let error = |offset| DecodeError {
            kind: DecodeErrorKind::ComplexKey,
            message: "complex key".into(),
            span: Span::new(0, 1, 2, offset),
        };

        // The key starts at byte 9; the old composer may put it elsewhere.
        assert!(same_error(input, &error(14), &error(9)));
        // The `\n` of the CRLF before it, or any other byte, is wrong.
        assert!(!same_error(input, &error(14), &error(6)));
        assert!(!same_error(input, &error(14), &error(10)));
    }

    #[test]
    fn the_composer_rejects_what_the_old_one_read_past() {
        // A node without its `-`, a flow entry without its `,`, and a key
        // the scanner left without a mapping. `loads` rejects them too.
        for input in [
            "- \"a\"\n  \"b\"\n",
            "[&a ? b : c]\n",
            "{a: [] ? b: c}\n",
            "&a ? b: c: d\n",
            // A complex key the old composer rejects once it read past the
            // missing `,` in its value.
            "[a]: {b: c d: e}\n",
        ] {
            assert!(
                matches!(
                    compare_composers(input, ParseOptions::default()),
                    Comparison::Stricter
                ),
                "{input:?}: {:?}",
                compare_composers(input, ParseOptions::default())
            );
        }
    }

    /// Compare the composers over every YAML file of the YAML test suite, the
    /// curated corpus, the snapshots and the real-world corpus
    /// (`tests/data/realworld`, a set of submodules), or over every YAML file
    /// under the directory in `YAMLROCKS_COMPOSER_CORPUS`. Too slow for every
    /// run, so ignored unless asked for (`cargo test --release --lib --
    /// --ignored composer_corpus`).
    #[test]
    #[ignore = "reads the whole real-world corpus"]
    fn composer_corpus() {
        on_a_big_stack(|| {
            let (root, sets) = match std::env::var_os("YAMLROCKS_COMPOSER_CORPUS") {
                Some(root) => (PathBuf::from(root), vec![String::new()]),
                None => (
                    test_data(),
                    ["yaml_test_suite", "corpus", "snapshots", "realworld"]
                        .map(str::to_owned)
                        .to_vec(),
                ),
            };

            let mut files = Vec::new();
            for set in sets {
                yaml_files(&root.join(set), &mut files);
            }
            files.sort();
            compare_over(&root, &files);
        });
    }
}
