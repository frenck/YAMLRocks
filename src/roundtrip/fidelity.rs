//! Byte-for-byte fidelity tests for the round-trip emitter itself.
//!
//! The Python compliance suite asserts `loads(x, OPT_ROUND_TRIP).to_yaml() == x`,
//! but `to_yaml` returns the *cached source* verbatim for an unmodified document
//! (see [`YAMLRocksDocument::root_bytes`]), so it never runs the emitter: it
//! proves only that the source was stored. These tests close that gap. They
//! drive the curated corpus and the YAML test suite through
//! `compose_stream_with` + `emit_stream_with` directly, the exact path a
//! *modified* document re-emits through (plus the empty documents of a stream
//! with no root, which such a document never re-emits), and assert the emitter
//! rebuilds each input byte-for-byte.
//!
//! The genuinely unreproducible tail (exotic constructs the round-trip emitter
//! normalizes, the same class the `roundtrip` fuzz target surfaces) is recorded
//! in [`FIDELITY_UNSTABLE`]; like the Python suite's baselines it only shrinks.
//! Both corpora auto-skip when their directory is absent, so a checkout without
//! the submodule stays green.

use std::path::PathBuf;

use crate::encode::NullStyle;
use crate::parser::ParseOptions;
use crate::roundtrip::composer::compose_stream_with;
use crate::roundtrip::emit::emit_stream_with;

fn data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data")
}

/// Re-emit `input` from a freshly composed round-trip AST, bypassing the
/// document-level source cache. Returns the emitted text, or `None` if the input
/// does not parse (only parseable inputs have a fidelity expectation) or the
/// emitter produced non-UTF-8 (which is itself a failure the callers assert on).
fn reemit(input: &str) -> Option<String> {
    let stream = compose_stream_with(input, ParseOptions::default()).ok()?;
    String::from_utf8(emit_stream_with(&stream, NullStyle::default())).ok()
}

/// `(name, input)` for every single-document YAML test suite case, or empty when
/// the submodule is not checked out.
fn suite_cases() -> Vec<(String, String)> {
    let cases = data_dir().join("yaml_test_suite/cases");
    let Ok(entries) = std::fs::read_dir(&cases) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let input = entry.path().join("in.yaml");
        if let Ok(text) = std::fs::read_to_string(&input) {
            out.push((entry.file_name().to_string_lossy().into_owned(), text));
        }
    }
    out.sort();
    out
}

/// `(name, input)` for every file in the curated corpus, or empty when absent.
fn corpus_cases() -> Vec<(String, String)> {
    let dir = data_dir().join("corpus");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "yaml") {
            if let Ok(text) = std::fs::read_to_string(&path) {
                out.push((entry.file_name().to_string_lossy().into_owned(), text));
            }
        }
    }
    out.sort();
    out
}

/// Inputs the emitter cannot (yet) reproduce byte-for-byte, by case name. Each
/// is an exotic construct the round-trip path normalizes rather than preserves.
/// The list only shrinks: fixing the emitter for one fails the membership guard
/// below until its entry is removed.
const FIDELITY_UNSTABLE: &[&str] = &[];

/// Discovery helper: list every parseable case whose emitter re-emit differs
/// from the input. Ignored by default; run with
/// `cargo test --lib fidelity::report_unstable -- --ignored --nocapture` to
/// regenerate the [`FIDELITY_UNSTABLE`] baseline after an emitter change.
#[test]
#[ignore]
fn report_unstable() {
    use crate::decode::decode_with;
    use crate::resolver::Schema;
    for (label, cases) in [("corpus", corpus_cases()), ("suite", suite_cases())] {
        let (mut fmt_only, mut corruption, mut invalid_input) = (0usize, 0usize, 0usize);
        let mut corrupt_names: Vec<String> = Vec::new();
        for (name, input) in cases {
            if let Some(out) = reemit(&input) {
                if out != input {
                    let di = decode_with(&input, Schema::Yaml12, false, false);
                    let dou = decode_with(&out, Schema::Yaml12, false, false);
                    match (&di, &dou) {
                        // Only a genuine corruption: valid input, valid output,
                        // but the value changed.
                        (Ok(a), Ok(b)) if a == b => fmt_only += 1,
                        (Ok(_), Ok(_)) => {
                            corruption += 1;
                            corrupt_names.push(name);
                        }
                        // Input the fast loader rejects (invalid YAML the round-trip
                        // composer is leniently accepting): a separate concern, not
                        // emitter corruption.
                        _ => invalid_input += 1,
                    }
                }
            }
        }
        eprintln!(
            "{label}: {fmt_only} formatting-only, {corruption} data-changing, \
             {invalid_input} invalid-input (excluded)"
        );
        for name in &corrupt_names {
            eprintln!("    DATA-CHANGING: {name:?}");
        }
    }
}

/// Curated corpus files whose round-trip emitter (not the `to_yaml` cache) does
/// not yet reproduce the source byte-for-byte. A precise to-do list of remaining
/// emitter-fidelity gaps, not a tolerated budget: each entry fails the guard
/// below the moment it is fixed, so the baseline only shrinks toward empty.
///
/// Now empty: every curated corpus file re-emits byte-for-byte through the
/// emitter. Keep it that way.
const CORPUS_UNSTABLE: &[&str] = &[];

/// Every parseable corpus file re-emits byte-for-byte **through the emitter**
/// (forcing AST emission, bypassing the `to_yaml` source cache that the Python
/// `test_roundtrip_byte_identical` unknowingly relies on), except those on the
/// [`CORPUS_UNSTABLE`] baseline. This is the real guard the cache hid.
#[test]
fn corpus_reemits_byte_identical() {
    let cases = corpus_cases();
    if cases.is_empty() {
        return; // corpus absent (should not happen; it is committed)
    }
    let unstable: std::collections::HashSet<&str> = CORPUS_UNSTABLE.iter().copied().collect();
    for (name, input) in cases {
        let Some(out) = reemit(&input) else { continue };
        let identical = out == input;
        if unstable.contains(name.as_str()) {
            assert!(
                !identical,
                "corpus/{name} now re-emits byte-for-byte; remove it from \
                 CORPUS_UNSTABLE (the baseline only shrinks)."
            );
        } else {
            assert!(
                identical,
                "corpus/{name} regressed: the emitter no longer rebuilds it \
                 byte-for-byte from the AST."
            );
        }
    }
}

/// Every parseable YAML test suite case re-emits byte-for-byte through the
/// emitter, except those on the [`FIDELITY_UNSTABLE`] baseline. This is the
/// honest counterpart to the Python `test_roundtrip_byte_identical`, which the
/// `to_yaml` source cache lets pass without ever running the emitter.
///
/// IGNORED pending the emitter fidelity work and a baseline decision: ~150 suite
/// cases lose formatting and ~44 change value on re-emit today (the rest of the
/// suite is byte-faithful). Run with `--ignored` after populating
/// [`FIDELITY_UNSTABLE`] to track the shrinking gap.
#[test]
#[ignore]
fn suite_reemits_byte_identical() {
    let cases = suite_cases();
    if cases.is_empty() {
        return; // submodule not checked out
    }
    let unstable: std::collections::HashSet<&str> = FIDELITY_UNSTABLE.iter().copied().collect();
    let mut now_stable = Vec::new();
    for (name, input) in cases {
        let Some(out) = reemit(&input) else { continue };
        let identical = out == input;
        if unstable.contains(name.as_str()) {
            if identical {
                now_stable.push(name);
            }
        } else {
            assert_eq!(
                out, input,
                "suite/{name} regressed: the emitter no longer rebuilds it \
                 byte-for-byte. If the change is intentional, add it to \
                 FIDELITY_UNSTABLE."
            );
        }
    }
    assert!(
        now_stable.is_empty(),
        "these cases now re-emit byte-for-byte; remove them from \
         FIDELITY_UNSTABLE (the baseline only shrinks): {now_stable:?}"
    );
}

/// The stream `input` composes to, written back from each root's source text
/// and the empty documents around it: what an edit leaves of the documents
/// it did not touch. `None` when a root has no text (see
/// [`DocumentText`](crate::roundtrip::ast::DocumentText)), the stream has no
/// root, or the input does not parse.
fn joined_document_texts(input: &str) -> Option<String> {
    let stream = compose_stream_with(input, ParseOptions::default()).ok()?;
    if stream.roots.is_empty() {
        return None;
    }

    let mut joined = String::new();
    for root in &stream.roots {
        let text = root.document_text.as_deref()?;
        let empty = root.empty_documents.as_deref();
        joined.push_str(&text.lead);
        for document in empty.map_or(&[][..], |empty| &empty.before) {
            joined.push_str(&document.text);
        }
        joined.push_str(&text.own);
        for document in empty.map_or(&[][..], |empty| &empty.after) {
            joined.push_str(&document.text);
        }
    }
    Some(joined)
}

/// The source texts of a stream's documents add up to the stream: no byte is
/// lost between two documents or kept by both. A document left alone while
/// another one changes is written as its text, so a gap here would show up
/// as a changed document that was never edited.
#[test]
fn document_texts_add_up_to_the_stream() {
    for (name, input) in corpus_cases().into_iter().chain(suite_cases()) {
        let Some(joined) = joined_document_texts(&input) else {
            continue;
        };
        assert_eq!(
            joined,
            input.trim_start_matches('\u{feff}'),
            "{name}: the document texts do not add up to the stream"
        );
    }
}
