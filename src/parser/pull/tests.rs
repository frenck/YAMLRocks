use std::path::{Path, PathBuf};

use super::differential::{compare_events, read_events};
use super::{
    compare_composer_details, compare_with_decoder, Comparison, Event, EventKind, Indicators,
    Parser, MISPLACED_KEY_MESSAGE, MISSING_COMMA_MESSAGE, MISSING_DASH_MESSAGE,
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
/// what the round-trip composer reads off it with what it reads off the old
/// parser, and describe each difference. A stricter rejection is only
/// expected where `stricter_allowed` says so.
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

        if let Some(difference) = compare_composer_details(input, ParseOptions::for_schema(schema))
        {
            found.push(format!("{name} ({schema:?}): {difference}"));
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

/// Every event of `input`, read with each block sequence entry's `-`
/// recorded.
fn raw_events(input: &str) -> Vec<Event<'_>> {
    let mut parser = Parser::new(input);
    parser.set_record_dashes(true);

    let mut found = Vec::new();
    loop {
        let event = parser.next_event().expect("the input parses");
        let is_end = matches!(event.kind, EventKind::StreamEnd);
        found.push(event);
        if is_end {
            return found;
        }
    }
}

/// The indicators an event carries, if it is a node.
fn indicators_of<'a>(event: &'a Event<'_>) -> Option<&'a Indicators> {
    match &event.kind {
        EventKind::Scalar { indicators, .. }
        | EventKind::Alias { indicators, .. }
        | EventKind::MappingStart { indicators, .. }
        | EventKind::SequenceStart { indicators, .. } => indicators.as_deref(),
        _ => None,
    }
}

/// For each node of `input` with a `-` in front of it, in order: what the
/// node is (a scalar's text, `[` for a sequence, `{` for a mapping), and the
/// zero-based line and column of its `-`.
fn dashes(input: &str) -> Vec<(String, u32, u32)> {
    raw_events(input)
        .iter()
        .filter_map(|event| {
            let dash = indicators_of(event)?.dash?;
            let node = match &event.kind {
                EventKind::Scalar { value, .. } => value.to_string(),
                EventKind::SequenceStart { .. } => "[".to_owned(),
                EventKind::MappingStart { .. } => "{".to_owned(),
                EventKind::Alias { name, .. } => format!("*{name}"),
                _ => unreachable!("only a node has indicators"),
            };
            Some((node, dash.line, dash.column))
        })
        .collect()
}

fn dash(node: &str, line: u32, column: u32) -> (String, u32, u32) {
    (node.to_owned(), line, column)
}

#[test]
fn directives_travel_with_their_text_and_start() {
    let input = "# head\n%YAML 1.2\n%TAG !e! tag:example.com,2000:\n---\na\n---\nb\n";
    let starts: Vec<_> = raw_events(input)
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::DocumentStart { directives, .. } => Some(directives),
            _ => None,
        })
        .collect();

    let [Some(directives), None] = &starts[..] else {
        panic!("the first document has directives, the second none: {starts:?}");
    };
    assert_eq!(
        directives.texts,
        ["YAML 1.2", "TAG !e! tag:example.com,2000:"]
    );
    // The run starts at its first `%`, past the comment in front of it.
    assert_eq!(
        (
            directives.start.line,
            directives.start.column,
            directives.start.offset
        ),
        (1, 0, 7)
    );
    assert!(directives.tag_handles.contains_key("!e!"));
}

#[test]
fn a_block_sequence_entry_carries_its_dash() {
    assert_eq!(
        dashes("- a\n- *b\n-   c\n- k: v\n"),
        [
            dash("a", 0, 0),
            dash("*b", 1, 0),
            dash("c", 2, 0),
            dash("{", 3, 0)
        ]
    );
}

#[test]
fn an_indentless_sequence_entry_carries_its_dash() {
    assert_eq!(
        dashes("k:\n- a\n-\nj:\n  - b\n"),
        [dash("a", 1, 0), dash("", 2, 0), dash("b", 4, 2)]
    );
}

#[test]
fn a_compact_nested_sequence_has_a_dash_on_each_level() {
    // The outer `-` goes to the inner sequence, the inner ones to its
    // entries.
    assert_eq!(
        dashes("- - a\n  - b\n- c\n"),
        [
            dash("[", 0, 0),
            dash("a", 0, 2),
            dash("b", 1, 2),
            dash("c", 2, 0)
        ]
    );
}

#[test]
fn an_empty_entry_carries_its_dash() {
    // The empty node stands where the next token is, the dash where it was
    // written.
    let events = raw_events("-\n- b\n");
    let empty = events
        .iter()
        .find(|event| matches!(&event.kind, EventKind::Scalar { value, .. } if value.is_empty()))
        .expect("an empty entry");
    let dash = indicators_of(empty).and_then(|indicators| indicators.dash);

    assert_eq!(dash.map(|dash| (dash.line, dash.offset)), Some((0, 0)));
    assert_eq!((empty.span.line, empty.span.offset), (1, 2));
}

#[test]
fn a_dash_before_a_comment_goes_to_the_entry_below() {
    assert_eq!(
        dashes("- # note\n  a\n- b # note\n"),
        [dash("a", 0, 0), dash("b", 2, 0)]
    );
}

#[test]
fn an_explicit_key_and_a_dash_land_on_different_nodes() {
    // `- ? a` puts the dash on the mapping and the `?` on its key; `? - a`
    // puts the `?` on the sequence and the dash on its entry.
    for input in ["- ? a\n  : b\n", "? - a\n: b\n"] {
        let events = raw_events(input);
        let nodes: Vec<_> = events.iter().filter_map(indicators_of).collect();

        assert_eq!(nodes.len(), 2, "{input:?}: {nodes:?}");
        for indicators in nodes {
            assert!(
                indicators.explicit_key.is_some() != indicators.dash.is_some(),
                "{input:?}: {indicators:?}"
            );
        }
    }
}

#[test]
fn dashes_are_not_recorded_unless_asked_for() {
    let mut parser = Parser::new("k:\n- a\n- - b\nj:\n  - c\n");
    loop {
        let event = parser.next_event().expect("the input parses");
        assert!(indicators_of(&event).is_none(), "{event:?}");
        if matches!(event.kind, EventKind::StreamEnd) {
            break;
        }
    }
}

#[test]
fn a_stray_document_end_is_already_on_the_document_it_follows() {
    // A `...` with no document open only ever follows a document's own
    // `...`, so the `DocumentEnd` before it already says the document was
    // closed; the old composer reads nothing more out of it.
    let ends: Vec<_> = raw_events("---\n...\n...\n---\n...\n")
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::DocumentEnd { explicit } => Some(explicit),
            _ => None,
        })
        .collect();
    assert_eq!(ends, [true, true]);

    for input in [
        "---\n...\n...\n",
        "...\n---\n",
        "...\n...\na\n",
        "a\n...\n...\n---\n...\n...\n",
        "---\n---\n...\n...\n%YAML 1.2\n---\n...\n...\n",
        "--- # c\n... # c\n... # c\n--- a\n",
    ] {
        assert_eq!(
            compare_composer_details(input, ParseOptions::default()),
            None
        );
    }
}

#[test]
fn comments_are_kept_only_when_asked_for() {
    let input = "# head\na: 1 # trailing\n";

    let mut parser = Parser::new(input);
    while !matches!(parser.next_event().unwrap().kind, EventKind::StreamEnd) {}
    assert!(parser.take_comments().is_empty());

    let mut parser = Parser::new_with_file_id(input, 3);
    parser.set_record_comments(true);
    while !matches!(parser.next_event().unwrap().kind, EventKind::StreamEnd) {}
    let comments: Vec<_> = parser
        .take_comments()
        .into_iter()
        .map(|comment| (comment.text, comment.span.file_id, comment.span.offset))
        .collect();
    assert_eq!(
        comments,
        [("head".to_owned(), 3, 0), ("trailing".to_owned(), 3, 12)]
    );
    assert!(parser.take_comments().is_empty(), "taken once");
}

#[test]
fn the_byte_order_mark_is_reported() {
    for (input, had_bom) in [("\u{FEFF}a: 1\n", true), ("a: 1\n", false)] {
        let mut parser = Parser::new(input);
        while !matches!(parser.next_event().unwrap().kind, EventKind::StreamEnd) {}
        assert_eq!(parser.had_bom(), had_bom, "{input:?}");
    }
}

#[test]
fn every_span_carries_the_file_id() {
    let mut parser = Parser::new_with_file_id("%YAML 1.2\n---\n- a\n- {b: c}\n", 5);
    parser.set_record_dashes(true);
    loop {
        let event = parser.next_event().expect("the input parses");
        assert_eq!(event.span.file_id, 5, "{event:?}");
        if let Some(dash) = indicators_of(&event).and_then(|indicators| indicators.dash) {
            assert_eq!(dash.file_id, 5);
        }
        if let EventKind::DocumentStart {
            directives: Some(directives),
            ..
        } = &event.kind
        {
            assert_eq!(directives.start.file_id, 5);
        }
        if matches!(event.kind, EventKind::StreamEnd) {
            break;
        }
    }
}

#[test]
fn the_composer_reads_the_same_details_off_both_parsers() {
    for input in [
        "\u{FEFF}# c\n%YAML 1.2\n%TAG !e! tag:e.com,2000:\n--- # d\n- !e!x a # e\n-\n- - b\n  -\n",
        "k:\n- a\n-\nj: # c\n  - b\n  - # d\n    c\n",
        "? - a\n: - b\n",
        "- ? c\n  : d\n",
        "---\n...\n--- \n...\n...\n%YAML 1.2\n---\n",
    ] {
        for options in [
            ParseOptions::default(),
            ParseOptions::for_schema(Schema::Yaml11PyYaml),
        ] {
            if let Some(difference) = compare_composer_details(input, options) {
                panic!("{difference}");
            }
        }
    }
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

        // What the round-trip composer reads besides the events. Only an
        // input both parsers accept has any to compare.
        if let Some(difference) = compare_composer_details(&input, ParseOptions::default()) {
            failures.push(format!("{name}: {difference}"));
            *tally.entry("composer details differ").or_default() += 1;
        } else if outcome == "both accept" {
            *tally
                .entry("both accept, composer details agree")
                .or_default() += 1;
        }
    }

    println!("{} files under {}", files.len(), root.display());
    for (outcome, count) in &tally {
        println!("  {outcome}: {count}");
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
