use std::path::{Path, PathBuf};

use super::differential::option_matrix;
use super::{compare_with_decoder, Comparison, DecodeOptions};
use crate::decode::{DecodeError, DecodeErrorKind, Value, WarnOptions};
use crate::parser::pull::tests::{read_corpus_file, suite_cases, test_data, yaml_files};
use crate::parser::pull::{MISSING_COMMA_MESSAGE, MISSING_DASH_MESSAGE};
use crate::resolver::Schema;

/// Decode `input` with the pull decoder under `options`.
fn decode(
    input: &str,
    options: DecodeOptions,
) -> Result<(Vec<Value<'_>>, Vec<String>), DecodeError> {
    super::decode_collecting(
        input,
        options.schema,
        options.duplicate_keys_error,
        options.reject_complex_keys,
        options.resolve_timestamps,
        options.single_document,
        options.warn,
    )
}

/// The error the pull decoder reports for `input` under `options`: kind,
/// message, line and column, the last two zero-based.
fn error(input: &str, options: DecodeOptions) -> (DecodeErrorKind, String, u32, u32) {
    let error = decode(input, options).expect_err("the input is rejected");
    (
        error.kind,
        error.message,
        error.span.line,
        error.span.column,
    )
}

fn s(text: &str) -> Value<'static> {
    Value::String(text.to_owned().into())
}

/// Compare both decoders on `input` under every combination of options, and
/// describe each difference. A stricter rejection only counts as one where
/// `stricter_allowed` says it may not happen.
fn differences(name: &str, input: &str, stricter_allowed: bool) -> Vec<String> {
    let mut found = Vec::new();
    for options in option_matrix() {
        match compare_with_decoder(input, options) {
            Comparison::Differ(difference) => found.push(format!("{name}: {difference}")),
            Comparison::Stricter if !stricter_allowed => {
                found.push(format!(
                    "{name} ({options:?}): only the pull decoder rejects it"
                ));
            }
            _ => {}
        }
        // One difference per input is enough to go on.
        if !found.is_empty() {
            break;
        }
    }
    found
}

/// Assert both decoders agree on every input, under every combination of
/// options.
fn assert_agree(inputs: &[&str]) {
    let failures: Vec<String> = inputs
        .iter()
        .flat_map(|input| differences(input, input, false))
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn the_option_matrix_covers_every_combination() {
    let matrix: Vec<DecodeOptions> = option_matrix().collect();
    assert_eq!(matrix.len(), 3 * 64);

    let distinct: std::collections::HashSet<String> = matrix
        .iter()
        .map(|options| format!("{options:?}"))
        .collect();
    assert_eq!(distinct.len(), matrix.len());
}

#[test]
fn values_come_out_as_today() {
    let options = DecodeOptions::default();
    let (documents, warnings) = decode("a: 1\nb: [x, 2.5]\nc: {d: ~}\n", options).unwrap();
    assert_eq!(
        documents,
        [Value::Mapping(vec![
            (s("a"), Value::Int(1)),
            (s("b"), Value::Sequence(vec![s("x"), Value::Float(2.5)])),
            (s("c"), Value::Mapping(vec![(s("d"), Value::Null)])),
        ])]
    );
    assert!(warnings.is_empty());

    assert_agree(&[
        "a: 1\nb: [x, 2.5]\nc: {d: ~}\n",
        "- .nan\n- -.inf\n- -0.0\n- 0x1F\n- 123456789012345678901234567890\n",
        "a: yes\nb: 0777\nc: 2001-12-14\nd: '2001-12-14'\ne: !!str 2001-12-14\n",
        "!!str : a\n? !!null\n: b\nc: !!int\n",
        "k: !t\n- a\n- b\nj: !t &x\n- c\nl: *x\n",
        "%TAG !e! tag:example.com,2000:\n--- !e!x\n- !e!y [a]\n- !<tag:x> b\n",
        "",
        "---\n",
        "--- a\n--- b\n...\n",
        "a\n...\n%YAML 1.2\n---\nb\n",
    ]);
}

#[test]
fn merge_keys_resolve_as_today() {
    assert_agree(&[
        "base: &b {x: 1, y: 2}\nuse:\n  <<: *b\n  y: 3\n",
        "a: &a {x: 1}\nb: &b {y: 2}\nc:\n  <<: [*a, *b]\n  <<: {z: 3}\n",
        "a: {<<: 1, '<<': 2}\nb: {!!merge : {x: 1}}\n",
        "- [<<: {x: 1}]\n- {? <<: {y: 2}}\n",
        "<<: &x {a: 1}\n? [<<]\n: *x\n",
    ]);
}

#[test]
fn duplicate_keys_are_reported_where_the_key_starts() {
    let options = DecodeOptions {
        duplicate_keys_error: true,
        ..DecodeOptions::default()
    };
    // An explicit key is reported at its `?`, as the old decoder does.
    assert_eq!(
        error("? a\n: 1\n?   a\n: 2\n", options),
        (
            DecodeErrorKind::DuplicateKey,
            "duplicate mapping key: a".to_owned(),
            2,
            0
        )
    );

    let warn = DecodeOptions {
        warn: WarnOptions {
            duplicate_keys: true,
            ..WarnOptions::default()
        },
        ..DecodeOptions::default()
    };
    let (_, warnings) = decode("a: 1\n&x a: 2\n{b: 1, b: 2}: 3\n", warn).unwrap();
    assert_eq!(
        warnings,
        [
            "duplicate mapping key 'a' at line 2, column 1; keeping the last value",
            "duplicate mapping key 'b' at line 3, column 8; keeping the last value",
        ]
    );

    assert_agree(&[
        "a: 1\nb: 2\na: 3\n",
        "1: a\n1.0: b\ntrue: c\n",
        "{a: 1, ? a : 2, a}\n",
        "? [a]\n: 1\n? [a]\n: 2\n",
        "<<: {a: 1}\n<<: {b: 2}\n",
        "- {a: 1, a: 2}\n- [a: 1, a: 2]\n",
        "a: 1\n&x a: 2\n!t a: 3\n",
    ]);
}

#[test]
fn complex_keys_are_reported_where_the_key_starts() {
    let options = DecodeOptions {
        reject_complex_keys: true,
        ..DecodeOptions::default()
    };
    for (input, line, column) in [
        ("{a: 1}: b\n", 0, 0),
        ("? [1, 2]\n: v\n", 0, 0),
        ("[[a]: b]\n", 0, 1),
        ("[&x {a: 1}: *x]\n", 0, 1),
        ("[? [a] : b]\n", 0, 1),
    ] {
        let (kind, _, found_line, found_column) = error(input, options);
        assert_eq!(kind, DecodeErrorKind::ComplexKey, "{input:?}");
        assert_eq!((found_line, found_column), (line, column), "{input:?}");
    }

    assert_agree(&[
        "{a: 1}: b\n",
        "? [1, 2]\n: v\n",
        "[[a]: b, [c]: *x]\n",
        "[&x {a: 1}: *x]\n",
        "[? [a] : b, : c, d: e]\n",
        "{? {a: 1}}\n",
        "? - a\n: b\n",
        "k: {{ x }}\n",
    ]);
}

#[test]
fn a_second_document_is_refused_where_it_starts() {
    let options = DecodeOptions {
        single_document: true,
        ..DecodeOptions::default()
    };
    // Its `---`, the directive in front of it, or a bare document's first
    // token after `...`, before anything in it is checked.
    for (input, line, column) in [
        ("a: 1\n---\nb: 2\n", 1, 0),
        ("a: 1\n---\n", 1, 0),
        ("a\n...\n%YAML 1.2\n---\nb\n", 2, 0),
        ("a\n...\n%YAML 1.2\n%YAML 1.2\n---\nb\n", 2, 0),
        ("a\n...\n%FOO\nb\n", 2, 0),
        ("a\n...\n...\n&x b\n", 3, 0),
        ("a\n...\n*missing\n", 2, 0),
    ] {
        let (kind, _, found_line, found_column) = error(input, options);
        assert_eq!(kind, DecodeErrorKind::ExtraDocument, "{input:?}");
        assert_eq!((found_line, found_column), (line, column), "{input:?}");
    }

    assert_agree(&[
        "a: 1\n---\nb: 2\n",
        "a\n...\n%YAML 1.2\n%YAML 1.2\n---\nb\n",
        "a\n...\n%FOO\nb\n",
        "a\n...\n...\n",
        "a\n...\n# done\n",
        // A scanner error further on: the second document still wins when it
        // starts first, also over an opt-in error before it.
        "a: 1\n---\n[unterminated\n",
        "a: 1\na: 2\n---\nb: 'x\n",
        "{a: 1}: 2\n---\nb: 'x\n",
        "a: 1\na: 2\nb: 'x\n---\n",
        "a: *x\n---\nb: 'x\n",
    ]);
}

#[test]
fn a_later_scanner_error_wins_as_today() {
    let options = DecodeOptions {
        duplicate_keys_error: true,
        ..DecodeOptions::default()
    };
    assert_eq!(
        error("a: 1\na: 2\nb: 'open\n", options),
        (
            DecodeErrorKind::Parse,
            "unterminated single-quoted scalar".to_owned(),
            2,
            3
        )
    );

    assert_agree(&[
        "a: 1\na: 2\nb: 'open\n",
        "[*x]\n'open\n",
        "[a]\n[b]\n'open\n",
        "{[a]: 1}\n\"open\n",
    ]);
}

#[test]
fn warnings_come_out_as_today() {
    let options = DecodeOptions {
        schema: Schema::Yaml11,
        warn: WarnOptions {
            duplicate_keys: true,
            yaml_1_1: true,
        },
        ..DecodeOptions::default()
    };
    let (_, warnings) = decode("a: yes\nb: 0777\n? !!bool\n: c\na: 1:30\n", options).unwrap();
    assert_eq!(warnings.len(), 4, "{warnings:?}");

    assert_agree(&[
        "a: yes\nb: 0777\n? !!bool\n: c\na: 1:30\n",
        "[y, n, on, off, 0b101, 1_000, 190:20:30, .5]\n",
        "- !!bool yes\n- 'yes'\n- !!int\n",
    ]);
}

#[test]
fn the_node_limit_holds_as_today() {
    // Nine levels of ten aliases each pass ten million nodes.
    let mut bomb = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n");
    for level in 1..9 {
        let aliases = vec![format!("*a{}", level - 1); 10].join(", ");
        bomb.push_str(&format!("a{level}: &a{level} [{aliases}]\n"));
    }
    let message = "document expands to too many nodes (possible alias bomb)";
    assert_eq!(error(&bomb, DecodeOptions::default()).1, message);
    assert!(matches!(
        compare_with_decoder(&bomb, DecodeOptions::default()),
        Comparison::BothReject
    ));

    // The budget spans the stream: each document fits on its own, the third
    // one passes it.
    let document = format!(
        "--- [&a [{}x], [{}*a]]\n",
        "x, ".repeat(999),
        "*a, ".repeat(3999)
    );
    let stream = document.repeat(3);
    assert_eq!(error(&stream, DecodeOptions::default()).2, 2);
    assert!(matches!(
        compare_with_decoder(&stream, DecodeOptions::default()),
        Comparison::BothReject
    ));
}

#[test]
fn deep_nesting_is_capped_without_overflowing_the_stack() {
    for input in [
        format!("{}{}", "[".repeat(5000), "]".repeat(5000)),
        format!("{}{}", "- ".repeat(1000), "a\n"),
        format!("{}b{}", "{a: ".repeat(1000), "}".repeat(1000)),
    ] {
        assert_eq!(
            error(&input, DecodeOptions::default()).1,
            "maximum nesting depth (1000) exceeded"
        );
    }

    // At the cap, on a thread with a small stack: the decoder grows the
    // stack as it goes, as the old one does.
    let deepest = format!("{}{}", "[".repeat(999), "]".repeat(999));
    let decoded = std::thread::Builder::new()
        .stack_size(128 * 1024)
        .spawn(move || {
            let documents = decode(&deepest, DecodeOptions::default()).map(|(documents, _)| {
                documents
                    .into_iter()
                    .for_each(crate::stack::drop_value_tree);
            });
            documents.is_ok()
        })
        .unwrap()
        .join()
        .unwrap();
    assert!(decoded);

    assert_agree(&[
        &format!("{}{}", "[".repeat(999), "]".repeat(999)),
        &format!("{}{}", "- ".repeat(999), "a\n"),
        &"[".repeat(1001),
    ]);
}

#[test]
fn only_the_pull_decoder_rejects_what_no_yaml_allows() {
    // The pull parser's stricter cases, under every option.
    for input in [
        "- \"a\"\n  \"b\"\n",
        "&a ? b: c: d\n",
        "[&a ? b : c]\n",
        "{a: [] ? b: c}\n",
        "{a: b c: d}\n",
    ] {
        for options in option_matrix() {
            assert!(
                matches!(compare_with_decoder(input, options), Comparison::Stricter),
                "{input:?} {options:?}"
            );
        }
    }

    // The old decoder checks a key once its value is read and reports it
    // where the key starts, so with the construct inside a collection key it
    // reads past it and reports the key, before the construct. Still the same
    // construct.
    for (input, options) in [
        (
            "? [&a ? b : c]\n: v\n",
            DecodeOptions {
                reject_complex_keys: true,
                ..DecodeOptions::default()
            },
        ),
        (
            "{a: 1, a: {b: c d: e}}\n",
            DecodeOptions {
                duplicate_keys_error: true,
                ..DecodeOptions::default()
            },
        ),
    ] {
        assert_eq!(error(input, options).1, MISSING_COMMA_MESSAGE, "{input:?}");
        assert!(
            matches!(compare_with_decoder(input, options), Comparison::Stricter),
            "{input:?}"
        );
    }

    // A single-document load whose scan fails: the old decoder reads past the
    // construct in the first document and reports the second, the pull
    // decoder stops at it and reports the scanner error. Found by fuzzing.
    let single_document = DecodeOptions {
        single_document: true,
        ..DecodeOptions::default()
    };
    for (input, construct) in [
        ("- -\r .\r\r---\r- . .\r>*", MISSING_DASH_MESSAGE),
        (
            "\t\n -\t[:]:]\n -\t[:]:[:]:!foo \"bar\"\n...\n--- !<tag:\n'x\n",
            MISSING_DASH_MESSAGE,
        ),
        (
            "-\n \n ...-\r ? \n ivate\n---\n!foo \"ba r\"> #?\nag5:examplC\r:r\"\n",
            MISSING_DASH_MESSAGE,
        ),
    ] {
        let stopped = super::extra_document_check(input, Schema::Yaml12).unwrap();
        assert_eq!(stopped.message, construct, "{input:?}");
        assert_eq!(error(input, single_document).0, DecodeErrorKind::Parse);
        assert!(
            matches!(
                compare_with_decoder(input, single_document),
                Comparison::Stricter
            ),
            "{input:?}"
        );
    }
}

#[test]
fn the_decoders_agree_on_the_suite_and_the_corpus() {
    // Every case of the YAML test suite, valid and invalid, and every file of
    // the curated corpus, under every combination of options. None of them
    // needs the parser's stricter rules.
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

        // PyYAML's dialect reads a few of them (flow collections indented
        // less than the spec wants); both decoders must then agree on them.
        let input = std::fs::read_to_string(case.join("in.yaml")).unwrap();
        for options in option_matrix() {
            let comparison = compare_with_decoder(&input, options);
            let agreed = match comparison {
                Comparison::BothReject => true,
                Comparison::BothAccept => options.schema == Schema::Yaml11PyYaml,
                _ => false,
            };
            assert!(agreed, "{} {options:?}: {comparison:?}", case.display());
        }
    }
}

/// Compare both decoders, under every combination of options, over the
/// files under `root`: the YAML files only, or with `all_files` every file
/// (a fuzz corpus has no extensions). Prints the tally and fails on any
/// difference.
fn compare_over(root: &Path, all_files: bool) {
    let mut files = Vec::new();
    if all_files {
        every_file(root, &mut files);
    } else {
        yaml_files(root, &mut files);
    }
    files.sort();

    let mut tally = std::collections::BTreeMap::<&str, usize>::new();
    let mut failures = Vec::new();
    for path in &files {
        let Some(input) = read_corpus_file(path) else {
            *tally.entry("not UTF-8, skipped").or_default() += 1;
            continue;
        };

        let name = path
            .strip_prefix(root)
            .unwrap_or(path)
            .display()
            .to_string();
        let mut outcomes = std::collections::BTreeSet::new();
        for options in option_matrix() {
            let outcome = match compare_with_decoder(&input, options) {
                Comparison::BothAccept => "both accept",
                Comparison::BothReject => "both reject alike",
                Comparison::Stricter => "only the pull decoder rejects",
                Comparison::Differ(difference) => {
                    failures.push(format!("{name}: {difference}"));
                    "differ"
                }
            };
            outcomes.insert(outcome);
            if outcome == "differ" {
                break;
            }
        }

        // A file counts once per outcome it had under some options.
        for outcome in outcomes {
            *tally.entry(outcome).or_default() += 1;
        }
    }

    println!(
        "{} files under {}, each under {} option combinations",
        files.len(),
        root.display(),
        option_matrix().count()
    );
    for (outcome, count) in &tally {
        println!("  {outcome}: {count} file(s)");
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Every file under `dir`.
fn every_file(dir: &Path, files: &mut Vec<PathBuf>) {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|error| panic!("{}: {error}", dir.display()));

    for entry in entries {
        let path = entry
            .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
            .path();
        if path.is_dir() {
            every_file(&path, files);
        } else {
            files.push(path);
        }
    }
}

/// Compare both decoders over the real-world corpus (`tests/data/realworld`,
/// a set of submodules) or the YAML files under the directory in
/// `YAMLROCKS_DECODE_CORPUS`. Too slow for every run, so ignored unless asked
/// for (`cargo test --release --lib -- --ignored decode_corpus`).
#[test]
#[ignore = "reads the whole real-world corpus"]
fn decode_corpus() {
    let root = std::env::var_os("YAMLROCKS_DECODE_CORPUS")
        .map_or_else(|| test_data().join("realworld"), PathBuf::from);
    compare_over(&root, false);
}

/// Compare both decoders over every file under the directory in
/// `YAMLROCKS_DECODE_FUZZ_CORPUS`, such as the inputs the fuzz targets
/// collected (`fuzz/corpus`). Ignored unless asked for.
#[test]
#[ignore = "reads a fuzz corpus"]
fn decode_fuzz_corpus() {
    let root = std::env::var_os("YAMLROCKS_DECODE_FUZZ_CORPUS")
        .map(PathBuf::from)
        .expect("YAMLROCKS_DECODE_FUZZ_CORPUS names the corpus directory");
    compare_over(&root, true);
}
