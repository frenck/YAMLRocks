use std::path::{Path, PathBuf};

use super::differential::{compare_events, read_events};
use super::{
    compare_with_decoder, Comparison, MISPLACED_KEY_MESSAGE, MISSING_COMMA_MESSAGE,
    MISSING_DASH_MESSAGE,
};
use crate::parser::ParseOptions;
use crate::resolver::Schema;

/// The events of `input`, one `test.event` line each.
fn events(input: &str) -> Vec<String> {
    read_events(input, ParseOptions::default()).expect("the input parses")
}

/// The error the parser reports for `input`: message, line and column, the
/// last two zero-based.
fn error(input: &str) -> (String, u32, u32) {
    let error = read_events(input, ParseOptions::default()).expect_err("the input is rejected");
    (error.message, error.span.line, error.span.column)
}

/// The directory of the test data, in the checkout.
pub(crate) fn test_data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data")
}

/// The YAML test suite's cases, when its submodule is checked out: every
/// directory holding an `in.yaml`, variants (`DE56/00`) included. The
/// `name` and `tags` trees only link to the same cases again.
pub(crate) fn suite_cases() -> Vec<PathBuf> {
    let mut cases = Vec::new();
    collect_cases(&test_data().join("yaml_test_suite/cases"), &mut cases);
    cases.sort();
    cases
}

fn collect_cases(dir: &Path, cases: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    for path in entries.flatten().map(|entry| entry.path()) {
        let name = path.file_name().unwrap_or_default();
        if !path.is_dir() || name == "name" || name == "tags" {
            continue;
        }
        if path.join("in.yaml").is_file() {
            cases.push(path.clone());
        }
        collect_cases(&path, cases);
    }
}

/// Every `.yaml` and `.yml` file under `dir`. A directory that cannot be
/// read fails the test, so a corpus cannot quietly shrink to nothing.
pub(crate) fn yaml_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|error| panic!("{}: {error}", dir.display()));

    for entry in entries {
        let path = entry
            .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
            .path();
        if path.is_dir() {
            yaml_files(&path, files);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "yaml" || extension == "yml")
        {
            files.push(path);
        }
    }
}

/// The text of a corpus file, or `None` when it is not UTF-8 (which no
/// reader takes). A file that cannot be read fails the test.
pub(crate) fn read_corpus_file(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    String::from_utf8(bytes).ok()
}

/// Compare the parser with the decoder on `input` under both readings, and
/// describe each difference. A stricter rejection is only expected where
/// `stricter_allowed` says so.
fn differences(name: &str, input: &str, stricter_allowed: bool) -> Vec<String> {
    let mut found = Vec::new();
    for schema in [Schema::Yaml12, Schema::Yaml11PyYaml] {
        match compare_with_decoder(input, schema) {
            Comparison::Differ(difference) => {
                found.push(format!("{name} ({schema:?}): {difference}"))
            }
            Comparison::Stricter if !stricter_allowed => {
                found.push(format!("{name} ({schema:?}): only the parser rejects it"));
            }
            _ => {}
        }
    }
    found
}

#[test]
fn a_block_mapping_reads_as_alternating_keys_and_values() {
    assert_eq!(
        events("a: 1\nb:\n  - x\n  -\n"),
        [
            "+STR", "+DOC", "+MAP", "=VAL :a", "=VAL :1", "=VAL :b", "+SEQ", "=VAL :x", "=VAL :",
            "-SEQ", "-MAP", "-DOC", "-STR",
        ]
    );
}

#[test]
fn an_indentless_sequence_opens_and_closes() {
    assert_eq!(
        events("k:\n- a\nj: 1\n"),
        [
            "+STR", "+DOC", "+MAP", "=VAL :k", "+SEQ", "=VAL :a", "-SEQ", "=VAL :j", "=VAL :1",
            "-MAP", "-DOC", "-STR",
        ]
    );
}

#[test]
fn properties_travel_on_the_node() {
    assert_eq!(
        events("%TAG !e! tag:e.com,2000:\n--- !e!x\n- &a !!str b\n- *a\n...\n"),
        [
            "+STR",
            "+DOC ---",
            "+SEQ <tag:e.com,2000:x>",
            "=VAL &a <tag:yaml.org,2002:str> :b",
            "=ALI *a",
            "-SEQ",
            "-DOC ...",
            "-STR",
        ]
    );
}

#[test]
fn a_flow_collection_can_be_a_flow_pair_key() {
    // The marker after the key turns into the pair's mapping start in front
    // of it.
    assert_eq!(
        events("[[a]: b, &x {c: d}: *x, *x : e]\n"),
        [
            "+STR",
            "+DOC",
            "+SEQ []",
            "+MAP {}",
            "+SEQ []",
            "=VAL :a",
            "-SEQ",
            "=VAL :b",
            "-MAP",
            "+MAP {}",
            "+MAP {} &x",
            "=VAL :c",
            "=VAL :d",
            "-MAP",
            "=ALI *x",
            "-MAP",
            "+MAP {}",
            "=ALI *x",
            "=VAL :e",
            "-MAP",
            "-SEQ",
            "-DOC",
            "-STR",
        ]
    );
}

#[test]
fn empty_nodes_are_empty_plain_scalars() {
    assert_eq!(
        events("? \n: \n---\n- !!str\n- &a\n"),
        [
            "+STR",
            "+DOC",
            "+MAP",
            "=VAL :",
            "=VAL :",
            "-MAP",
            "-DOC",
            "+DOC ---",
            "+SEQ",
            "=VAL <tag:yaml.org,2002:str> :",
            "=VAL &a :",
            "-SEQ",
            "-DOC",
            "-STR",
        ]
    );
}

#[test]
fn the_decoders_errors_come_out_alike() {
    for (input, message, line, column) in [
        ("a: 1\n[x]\n", "expected ':' after mapping key", 1, 0),
        // The properties are skipped, so the block collection key wins over
        // the undefined handle.
        (
            "a: 1\n!e!x ? b\n",
            "a block collection cannot be a mapping key",
            1,
            5,
        ),
        ("[a]\n[b]\n", "trailing content after document", 1, 0),
        ("&a &b x\n", "a node cannot have two anchors", 0, 3),
        ("!e!x a\n", "undefined tag handle: !e!", 0, 0),
        (
            "- &a *b\n",
            "an alias node cannot have an anchor or tag",
            0,
            5,
        ),
        (
            "%YAML 1.2\n%YAML 1.2\n--- a\n",
            "duplicate %YAML directive",
            1,
            0,
        ),
        (
            "%FOO\n",
            "directive must be followed by a document start (---)",
            0,
            0,
        ),
        ("[*a]\n", "unknown alias: *a", 0, 1),
        // A scanner error later in the stream wins over an earlier grammar
        // error, as the old pipeline scans everything first.
        (
            "[a]\n[b]\n'open\n",
            "unterminated single-quoted scalar",
            2,
            0,
        ),
        // An anchor binds once its node is complete, so a collection cannot
        // hold an alias to itself.
        ("&a [*a]\n", "unknown alias: *a", 0, 4),
    ] {
        let found = error(input);
        let expected = (message.to_owned(), line, column);
        // Hold the expectation against the decoder too, so a change in either
        // shows here.
        assert!(
            matches!(
                compare_with_decoder(input, Schema::Yaml12),
                Comparison::BothReject
            ),
            "{input:?}"
        );
        assert_eq!(found, expected, "{input:?}");
    }
}

#[test]
fn the_nesting_depth_is_counted_as_the_decoder_counts_it() {
    // 1000 nested collections are fine, a node in the innermost is not.
    let deepest = format!("{}{}", "- ".repeat(999), "[]\n");
    assert!(read_events(&deepest, ParseOptions::default()).is_ok());

    let too_deep = format!("{}{}", "- ".repeat(1000), "a\n");
    assert_eq!(
        error(&too_deep),
        ("maximum nesting depth (1000) exceeded".to_owned(), 0, 2000)
    );
    assert!(matches!(
        compare_with_decoder(&too_deep, Schema::Yaml12),
        Comparison::BothReject
    ));
}

#[test]
fn only_the_parser_rejects_what_no_yaml_allows() {
    // The decoder reads past each of these, mostly as one more entry. No
    // YAML allows them.
    for (input, message) in [
        ("- \"a\"\n  \"b\"\n", MISSING_DASH_MESSAGE),
        ("- [a]\n  [b]\n", MISSING_DASH_MESSAGE),
        // An empty key below a folded item (from the round-trip tests, which
        // rely on the decoder reading it as a second item).
        ("-  e\n ::\n", MISSING_DASH_MESSAGE),
        // The decoder stops at the unknown alias in the item without a `-`,
        // at the same line and column but, through the scanner, another
        // offset.
        ("- k: v\n *a b: c\n", MISSING_DASH_MESSAGE),
        // The decoder skips the key marker the scanner puts in front of the
        // anchor, and loads `{(('b', 'c'), (None, 'd')): None}`.
        ("&a ? b: c: d\n", MISPLACED_KEY_MESSAGE),
        ("[&a ? b : c]\n", MISSING_COMMA_MESSAGE),
        ("{a: [] ? b: c}\n", MISSING_COMMA_MESSAGE),
        ("{&a ? b : c}\n", MISSING_COMMA_MESSAGE),
        // An empty key right after a value: the decoder loads
        // `{a: 'b c', None: 'd'}`.
        ("{a: b c: d}\n", MISSING_COMMA_MESSAGE),
    ] {
        assert!(
            matches!(
                compare_with_decoder(input, Schema::Yaml12),
                Comparison::Stricter
            ),
            "{input:?}"
        );
        assert_eq!(error(input).0, message, "{input:?}");
    }
}

#[test]
fn a_flow_mapping_entry_needs_a_comma_before_the_next() {
    // Reported at the token where the `,` belongs.
    assert_eq!(
        error("{a: [] ? b: c}\n"),
        (MISSING_COMMA_MESSAGE.to_owned(), 0, 7)
    );
    assert_eq!(
        error("{&a ? b : c}\n"),
        (MISSING_COMMA_MESSAGE.to_owned(), 0, 4)
    );

    // With the commas in place, or nothing to separate, every reader agrees.
    for input in [
        "{&a, ? b : c}\n",
        "{a: [], ? b: c}\n",
        "{a: b,}\n",
        "{a, b}\n",
        "{}\n",
        "{? a}\n",
        "{a: {b: c}, [d]: e}\n",
    ] {
        assert_eq!(differences(input, input, false), Vec::<String>::new());
    }
}

#[test]
fn both_accepting_is_not_enough_to_agree() {
    // The pull parser's events for `{a: b}`, with the key and the value
    // swapped, with an entry lost, and with a scalar changed: each must count
    // as a difference, though both sides accept the input.
    let input = "{a: b, c: d}\n";
    let options = ParseOptions::default();
    let parsed = events(input);
    assert!(matches!(
        compare_events(input, options, &parsed),
        Comparison::BothAccept
    ));

    let mut swapped = parsed.clone();
    swapped.swap(3, 4);
    let mut lost = parsed.clone();
    lost.drain(5..7);
    let mut changed = parsed.clone();
    changed[6] = "=VAL 'd".to_owned();
    for wrong in [swapped, lost, changed] {
        assert!(
            matches!(
                compare_events(input, options, &wrong),
                Comparison::Differ(_)
            ),
            "{wrong:?}"
        );
    }
}

#[test]
fn the_suite_reads_as_its_events() {
    // Every valid case of the YAML test suite (when its submodule is checked
    // out) reads as the events the suite lists for it.
    let mut failures = Vec::new();
    for case in suite_cases() {
        if case.join("error").exists() {
            continue;
        }

        let input = std::fs::read_to_string(case.join("in.yaml")).unwrap();
        let expected = std::fs::read_to_string(case.join("test.event")).unwrap();
        let expected: Vec<&str> = expected.lines().collect();
        match read_events(&input, ParseOptions::default()) {
            Ok(lines) if lines == expected => {}
            Ok(lines) => failures.push(format!(
                "{}:\n  parsed:   {lines:?}\n  expected: {expected:?}",
                case.display()
            )),
            Err(error) => failures.push(format!("{}: {error:?}", case.display())),
        }
    }

    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn the_parser_agrees_with_the_decoder_on_the_suite_and_the_corpus() {
    // Every case of the YAML test suite, valid and invalid, and every file of
    // the curated corpus. None of them needs the parser's stricter rules.
    let mut inputs = Vec::new();
    for case in suite_cases() {
        inputs.push(case.join("in.yaml"));
    }
    yaml_files(&test_data().join("corpus"), &mut inputs);

    let mut failures = Vec::new();
    for path in &inputs {
        if let Some(input) = read_corpus_file(path) {
            failures.extend(differences(&path.display().to_string(), &input, false));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn every_invalid_suite_case_is_rejected_alike() {
    for case in suite_cases() {
        if !case.join("error").exists() {
            continue;
        }

        let input = std::fs::read_to_string(case.join("in.yaml")).unwrap();
        let comparison = compare_with_decoder(&input, Schema::Yaml12);
        assert!(
            matches!(comparison, Comparison::BothReject),
            "{}: {comparison:?}",
            case.display()
        );
    }
}

/// Compare the parser with the decoder over every YAML file under a
/// directory, and print the tally: the real-world corpus by default
/// (`tests/data/realworld`, a set of submodules), or the directory in
/// `YAMLROCKS_PARSER_CORPUS`, which must then be readable. Too slow for every
/// run, so ignored unless asked for (`cargo test --lib -- --ignored
/// parser_corpus`).
#[test]
#[ignore = "reads the whole real-world corpus"]
fn parser_corpus() {
    let root = std::env::var_os("YAMLROCKS_PARSER_CORPUS")
        .map_or_else(|| test_data().join("realworld"), PathBuf::from);
    let mut files = Vec::new();
    yaml_files(&root, &mut files);
    files.sort();

    let mut tally = std::collections::BTreeMap::<&str, usize>::new();
    let mut failures = Vec::new();
    for path in &files {
        let Some(input) = read_corpus_file(path) else {
            *tally.entry("not UTF-8, skipped").or_default() += 1;
            continue;
        };

        let name = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .display()
            .to_string();
        let outcome = match compare_with_decoder(&input, Schema::Yaml12) {
            Comparison::BothAccept => "both accept",
            Comparison::BothReject => "both reject alike",
            Comparison::Stricter => {
                let (message, line, column) = error(&input);
                println!(
                    "only the parser rejects {name}: {message} at line {}, column {}",
                    line + 1,
                    column + 1
                );
                "only the parser rejects"
            }
            Comparison::NodeLimit => "decoder node limit, not compared",
            Comparison::Differ(difference) => {
                failures.push(format!("{name}: {difference}"));
                "differ"
            }
        };
        *tally.entry(outcome).or_default() += 1;
    }

    println!("{} files under {}", files.len(), root.display());
    for (outcome, count) in &tally {
        println!("  {outcome}: {count}");
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
