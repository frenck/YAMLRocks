use crate::decode::{DecodeError, DecodeErrorKind, Value, WarnOptions};
use crate::parser::{MISSING_COMMA_MESSAGE, MISSING_DASH_MESSAGE};
use crate::resolver::Schema;

/// What a load passes the decoder besides the input.
#[derive(Clone, Copy, Debug, Default)]
struct Options {
    schema: Schema,
    duplicate_keys_error: bool,
    reject_complex_keys: bool,
    resolve_timestamps: bool,
    single_document: bool,
    warn: WarnOptions,
}

/// Every switch on, under PyYAML's schema: the most a load asks of the
/// decoder at once.
const EVERYTHING: Options = Options {
    schema: Schema::Yaml11PyYaml,
    duplicate_keys_error: true,
    reject_complex_keys: true,
    resolve_timestamps: true,
    single_document: true,
    warn: WarnOptions {
        duplicate_keys: true,
        yaml_1_1: true,
    },
};

/// Decode `input` under `options`, with each warning as its message.
fn decode(input: &str, options: Options) -> Result<(Vec<Value<'_>>, Vec<String>), DecodeError> {
    super::decode_collecting(
        input,
        options.schema,
        options.duplicate_keys_error,
        options.reject_complex_keys,
        options.resolve_timestamps,
        options.single_document,
        options.warn,
        super::HandledTags::None,
    )
    .map(|(documents, warnings)| {
        let messages = warnings.iter().map(|warning| warning.text(None)).collect();
        (documents, messages)
    })
}

/// The error the decoder reports for `input` under `options`: kind, message,
/// line and column, the last two zero-based.
fn error(input: &str, options: Options) -> (DecodeErrorKind, String, u32, u32) {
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

/// What decoding `input` under `options` gives, written out: the documents in
/// a compact typed notation, `; ` between them, then each warning after a
/// ` | `; or the error's kind, message, and one-based line and column.
///
/// The notation tells every kind of value apart: a string is quoted, a float
/// carries an `f` (`f2.5`, `fNaN`), a big integer an `n`, a tag stands in
/// angle brackets before its value, and a date or datetime shows as its
/// fields.
fn outcome(input: &str, options: Options) -> String {
    match decode(input, options) {
        Ok((documents, warnings)) => {
            let mut text = documents
                .iter()
                .map(notation)
                .collect::<Vec<_>>()
                .join("; ");
            for warning in warnings {
                text.push_str(" | ");
                text.push_str(&warning);
            }
            text
        }
        Err(error) => format!(
            "{:?}: {} at {}:{}",
            error.kind,
            error.message,
            error.span.line + 1,
            error.span.column + 1
        ),
    }
}

fn notation(value: &Value<'_>) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(boolean) => boolean.to_string(),
        Value::Int(int) => int.to_string(),
        Value::BigInt(digits) => format!("{digits}n"),
        Value::Float(float) => format!("f{float:?}"),
        Value::String(text) | Value::PlainTimestamp(text) => format!("{text:?}"),
        Value::Timestamp(timestamp) => format!("{timestamp:?}"),
        Value::Sequence(items) => {
            let items: Vec<_> = items.iter().map(notation).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Mapping(pairs) => {
            let pairs: Vec<_> = pairs
                .iter()
                .map(|(key, value)| format!("{}: {}", notation(key), notation(value)))
                .collect();
            format!("{{{}}}", pairs.join(", "))
        }
        Value::Tagged(tag, value) => format!("<{tag}> {}", notation(value)),
        Value::Shared(shared) => notation(shared.value()),
    }
}

/// Assert each input decodes under `options` to what is written next to it
/// (see [`outcome`]). Every input is checked before failing, so one run
/// shows all that changed.
fn assert_outcomes(options: Options, cases: &[(&str, &str)]) {
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|&(input, expected)| {
            let found = outcome(input, options);
            (found != expected).then(|| {
                format!("  {input:?}\n    expected: {expected:?}\n    found:    {found:?}")
            })
        })
        .collect();
    assert!(
        failures.is_empty(),
        "under {options:?}:\n{}",
        failures.join("\n")
    );
}

#[test]
fn values_come_out_as_written() {
    let (documents, warnings) =
        decode("a: 1\nb: [x, 2.5]\nc: {d: ~}\n", Options::default()).unwrap();
    assert_eq!(
        documents,
        [Value::Mapping(vec![
            (s("a"), Value::Int(1)),
            (s("b"), Value::Sequence(vec![s("x"), Value::Float(2.5)])),
            (s("c"), Value::Mapping(vec![(s("d"), Value::Null)])),
        ])]
    );
    assert!(warnings.is_empty());

    assert_outcomes(
        Options::default(),
        &[
            ("a: 1\nb: [x, 2.5]\nc: {d: ~}\n", "{\"a\": 1, \"b\": [\"x\", f2.5], \"c\": {\"d\": null}}"),
            (
                "- .nan\n- -.inf\n- -0.0\n- 0x1F\n- 123456789012345678901234567890\n",
                "[fNaN, f-inf, f-0.0, 31, 123456789012345678901234567890n]",
            ),
            (
                "a: yes\nb: 0777\nc: 2001-12-14\nd: '2001-12-14'\ne: !!str 2001-12-14\n",
                "{\"a\": \"yes\", \"b\": \"0777\", \"c\": \"2001-12-14\", \"d\": \"2001-12-14\", \"e\": \"2001-12-14\"}",
            ),
            ("!!str : a\n? !!null\n: b\nc: !!int\n", "{\"\": \"a\", null: \"b\", \"c\": \"\"}"),
            ("k: !t\n- a\n- b\nj: !t &x\n- c\nl: *x\n", "{\"k\": <!t> [\"a\", \"b\"], \"j\": <!t> [\"c\"], \"l\": <!t> [\"c\"]}"),
            (
                "%TAG !e! tag:example.com,2000:\n--- !e!x\n- !e!y [a]\n- !<tag:x> b\n",
                "<tag:example.com,2000:x> [<tag:example.com,2000:y> [\"a\"], <!<tag:x>> \"b\"]",
            ),
            ("", ""),
            ("---\n", "null"),
            ("--- a\n--- b\n...\n", "\"a\"; \"b\""),
            ("a\n...\n%YAML 1.2\n---\nb\n", "\"a\"; \"b\""),
        ],
    );

    // The same scalars under YAML 1.1 with timestamps resolved.
    assert_outcomes(
        Options {
            schema: Schema::Yaml11,
            resolve_timestamps: true,
            ..Options::default()
        },
        &[
            (
                "a: yes\nb: 0777\nc: 2001-12-14\nd: '2001-12-14'\ne: !!str 2001-12-14\n",
                "{\"a\": true, \"b\": 511, \"c\": Date { year: 2001, month: 12, day: 14 }, \"d\": \"2001-12-14\", \"e\": \"2001-12-14\"}",
            ),
            ("- 0b101\n- 1_000\n- 190:20:30\n- 2001-12-14t21:59:43.10-05:00\n", "[5, 1000, 685230, DateTime { year: 2001, month: 12, day: 14, hour: 21, minute: 59, second: 43, microsecond: 100000, offset_minutes: Some(-300) }]"),
        ],
    );
}

#[test]
fn merge_keys_resolve() {
    assert_outcomes(
        Options::default(),
        &[
            (
                "base: &b {x: 1, y: 2}\nuse:\n  <<: *b\n  y: 3\n",
                "{\"base\": {\"x\": 1, \"y\": 2}, \"use\": {\"x\": 1, \"y\": 3}}",
            ),
            (
                "a: &a {x: 1}\nb: &b {y: 2}\nc:\n  <<: [*a, *b]\n  <<: {z: 3}\n",
                "{\"a\": {\"x\": 1}, \"b\": {\"y\": 2}, \"c\": {\"x\": 1, \"y\": 2, \"z\": 3}}",
            ),
            (
                "a: {<<: 1, '<<': 2}\nb: {!!merge : {x: 1}}\n",
                "{\"a\": {\"<<\": 2}, \"b\": {\"x\": 1}}",
            ),
            (
                "- [<<: {x: 1}]\n- {? <<: {y: 2}}\n",
                "[[{\"x\": 1}], {\"y\": 2}]",
            ),
            (
                "<<: &x {a: 1}\n? [<<]\n: *x\n",
                "{\"a\": 1, [\"<<\"]: {\"a\": 1}}",
            ),
        ],
    );
}

#[test]
fn duplicate_keys_are_reported_where_the_key_starts() {
    let options = Options {
        duplicate_keys_error: true,
        ..Options::default()
    };
    // An explicit key is reported at its `?`.
    assert_eq!(
        error("? a\n: 1\n?   a\n: 2\n", options),
        (
            DecodeErrorKind::DuplicateKey,
            "duplicate mapping key: a".to_owned(),
            2,
            0
        )
    );

    let warn = Options {
        warn: WarnOptions {
            duplicate_keys: true,
            ..WarnOptions::default()
        },
        ..Options::default()
    };
    let (_, warnings) = decode("a: 1\n&x a: 2\n{b: 1, b: 2}: 3\n", warn).unwrap();
    assert_eq!(
        warnings,
        [
            "duplicate mapping key 'a' at line 2, column 1; keeping the last value",
            "duplicate mapping key 'b' at line 3, column 8; keeping the last value",
        ]
    );

    assert_outcomes(
        options,
        &[
            (
                "a: 1\nb: 2\na: 3\n",
                "DuplicateKey: duplicate mapping key: a at 3:1",
            ),
            (
                "1: a\n1.0: b\ntrue: c\n",
                "DuplicateKey: duplicate mapping key: 1.0 at 2:1",
            ),
            (
                "{a: 1, ? a : 2, a}\n",
                "DuplicateKey: duplicate mapping key: a at 1:8",
            ),
            (
                "? [a]\n: 1\n? [a]\n: 2\n",
                "DuplicateKey: duplicate mapping key: [a] at 3:1",
            ),
            ("<<: {a: 1}\n<<: {b: 2}\n", "{\"a\": 1, \"b\": 2}"),
            (
                "- {a: 1, a: 2}\n- [a: 1, a: 2]\n",
                "DuplicateKey: duplicate mapping key: a at 1:10",
            ),
            (
                "a: 1\n&x a: 2\n!t a: 3\n",
                "DuplicateKey: duplicate mapping key: a at 2:1",
            ),
        ],
    );
    assert_outcomes(
        warn,
        &[
            ("a: 1\nb: 2\na: 3\n", "{\"a\": 1, \"b\": 2, \"a\": 3} | duplicate mapping key 'a' at line 3, column 1; keeping the last value"),
            ("1: a\n1.0: b\ntrue: c\n", "{1: \"a\", f1.0: \"b\", true: \"c\"} | duplicate mapping key '1.0' at line 2, column 1; keeping the last value | duplicate mapping key 'true' at line 3, column 1; keeping the last value"),
            ("{a: 1, ? a : 2, a}\n", "{\"a\": 1, \"a\": 2, \"a\": null} | duplicate mapping key 'a' at line 1, column 8; keeping the last value | duplicate mapping key 'a' at line 1, column 17; keeping the last value"),
            ("? [a]\n: 1\n? [a]\n: 2\n", "{[\"a\"]: 1, [\"a\"]: 2} | duplicate mapping key '[a]' at line 3, column 1; keeping the last value"),
            ("<<: {a: 1}\n<<: {b: 2}\n", "{\"a\": 1, \"b\": 2}"),
            ("- {a: 1, a: 2}\n- [a: 1, a: 2]\n", "[{\"a\": 1, \"a\": 2}, [{\"a\": 1}, {\"a\": 2}]] | duplicate mapping key 'a' at line 1, column 10; keeping the last value"),
            ("a: 1\n&x a: 2\n!t a: 3\n", "{\"a\": 1, \"a\": 2, <!t> \"a\": 3} | duplicate mapping key 'a' at line 2, column 1; keeping the last value | duplicate mapping key '!t a' at line 3, column 1; keeping the last value"),
        ],
    );
}

#[test]
fn complex_keys_are_reported_where_the_key_starts() {
    let options = Options {
        reject_complex_keys: true,
        ..Options::default()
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

    assert_outcomes(
        Options::default(),
        &[
            ("{a: 1}: b\n", "{{\"a\": 1}: \"b\"}"),
            ("? [1, 2]\n: v\n", "{[1, 2]: \"v\"}"),
            ("[[a]: b, [c]: *x]\n", "Parse: unknown alias: *x at 1:15"),
            ("[&x {a: 1}: *x]\n", "[{{\"a\": 1}: {\"a\": 1}}]"),
            (
                "[? [a] : b, : c, d: e]\n",
                "[{[\"a\"]: \"b\"}, {null: \"c\"}, {\"d\": \"e\"}]",
            ),
            ("{? {a: 1}}\n", "{{\"a\": 1}: null}"),
            ("? - a\n: b\n", "{[\"a\"]: \"b\"}"),
            ("k: {{ x }}\n", "{\"k\": {{\"x\": null}: null}}"),
        ],
    );
    assert_outcomes(
        options,
        &[
            (
                "{a: 1}: b\n",
                "ComplexKey: complex mapping key (a mapping used as a key) at 1:1",
            ),
            (
                "? [1, 2]\n: v\n",
                "ComplexKey: complex mapping key (a sequence used as a key) at 1:1",
            ),
            (
                "[[a]: b, [c]: *x]\n",
                "ComplexKey: complex mapping key (a sequence used as a key) at 1:2",
            ),
            (
                "[&x {a: 1}: *x]\n",
                "ComplexKey: complex mapping key (a mapping used as a key) at 1:2",
            ),
            (
                "[? [a] : b, : c, d: e]\n",
                "ComplexKey: complex mapping key (a sequence used as a key) at 1:2",
            ),
            (
                "{? {a: 1}}\n",
                "ComplexKey: complex mapping key (a mapping used as a key) at 1:2",
            ),
            (
                "? - a\n: b\n",
                "ComplexKey: complex mapping key (a sequence used as a key) at 1:1",
            ),
            (
                "k: {{ x }}\n",
                "ComplexKey: complex mapping key (a mapping used as a key) at 1:5",
            ),
        ],
    );
}

#[test]
fn a_second_document_is_refused_where_it_starts() {
    let options = Options {
        single_document: true,
        ..Options::default()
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

    assert_outcomes(
        options,
        &[
            ("a\n...\n...\n", "\"a\""),
            ("a\n...\n# done\n", "\"a\""),
            // A scanner error further on: the second document still wins when
            // it starts first.
            ("a: 1\n---\n[unterminated\n", "ExtraDocument: expected a single document in the stream, but found another document at 2:1"),
            ("a: 1\na: 2\n---\nb: 'x\n", "ExtraDocument: expected a single document in the stream, but found another document at 3:1"),
            ("{a: 1}: 2\n---\nb: 'x\n", "ExtraDocument: expected a single document in the stream, but found another document at 2:1"),
            ("a: 1\na: 2\nb: 'x\n---\n", "Parse: a multi-line quoted scalar must be indented past its block context at 4:1"),
            ("a: *x\n---\nb: 'x\n", "Parse: unterminated single-quoted scalar at 3:4"),
        ],
    );
    // With every switch on it also wins over an opt-in error before it: the
    // repeated key, the complex key.
    assert_outcomes(
        EVERYTHING,
        &[
            ("a\n...\n...\n", "\"a\""),
            ("a: 1\n---\n[unterminated\n", "ExtraDocument: expected a single document in the stream, but found another document at 2:1"),
            ("a: 1\na: 2\n---\nb: 'x\n", "ExtraDocument: expected a single document in the stream, but found another document at 3:1"),
            ("{a: 1}: 2\n---\nb: 'x\n", "ExtraDocument: expected a single document in the stream, but found another document at 2:1"),
            ("a: 1\na: 2\nb: 'x\n---\n", "Parse: a multi-line quoted scalar must be indented past its block context at 4:1"),
            ("a: *x\n---\nb: 'x\n", "Parse: unterminated single-quoted scalar at 3:4"),
        ],
    );
}

#[test]
fn a_later_scanner_error_wins() {
    let options = Options {
        duplicate_keys_error: true,
        ..Options::default()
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

    assert_outcomes(
        Options::default(),
        &[
            (
                "[*x]\n'open\n",
                "Parse: unterminated single-quoted scalar at 2:1",
            ),
            (
                "[a]\n[b]\n'open\n",
                "Parse: unterminated single-quoted scalar at 3:1",
            ),
            (
                "{[a]: 1}\n\"open\n",
                "Parse: unterminated double-quoted scalar at 2:1",
            ),
        ],
    );
    assert_outcomes(
        EVERYTHING,
        &[
            (
                "[*x]\n'open\n",
                "Parse: unterminated single-quoted scalar at 2:1",
            ),
            (
                "[a]\n[b]\n'open\n",
                "Parse: unterminated single-quoted scalar at 3:1",
            ),
            (
                "{[a]: 1}\n\"open\n",
                "Parse: unterminated double-quoted scalar at 2:1",
            ),
        ],
    );
}

#[test]
fn warnings_come_out_where_the_scalars_are() {
    let options = Options {
        schema: Schema::Yaml11,
        warn: WarnOptions {
            duplicate_keys: true,
            yaml_1_1: true,
        },
        ..Options::default()
    };
    let (_, warnings) = decode("a: yes\nb: 0777\n? !!bool\n: c\na: 1:30\n", options).unwrap();
    assert_eq!(warnings.len(), 4, "{warnings:?}");

    assert_outcomes(
        options,
        &[
            ("a: yes\nb: 0777\n? !!bool\n: c\na: 1:30\n", "{\"a\": true, \"b\": 511, \"\": \"c\", \"a\": 90} | YAML 1.1 syntax 'yes' resolves as bool in 1.1 but str in 1.2 at line 1, column 4 | YAML 1.1 syntax '0777' resolves as int in 1.1 but str in 1.2 at line 2, column 4 | YAML 1.1 syntax '1:30' resolves as int in 1.1 but str in 1.2 at line 5, column 4 | duplicate mapping key 'a' at line 5, column 1; keeping the last value"),
            ("[y, n, on, off, 0b101, 1_000, 190:20:30, .5]\n", "[true, false, true, false, 5, 1000, 685230, f0.5] | YAML 1.1 syntax 'y' resolves as bool in 1.1 but str in 1.2 at line 1, column 2 | YAML 1.1 syntax 'n' resolves as bool in 1.1 but str in 1.2 at line 1, column 5 | YAML 1.1 syntax 'on' resolves as bool in 1.1 but str in 1.2 at line 1, column 8 | YAML 1.1 syntax 'off' resolves as bool in 1.1 but str in 1.2 at line 1, column 12 | YAML 1.1 syntax '0b101' resolves as int in 1.1 but str in 1.2 at line 1, column 17 | YAML 1.1 syntax '1_000' resolves as int in 1.1 but str in 1.2 at line 1, column 24 | YAML 1.1 syntax '190:20:30' resolves as int in 1.1 but str in 1.2 at line 1, column 31"),
            ("- !!bool yes\n- 'yes'\n- !!int\n", "[true, \"yes\", \"\"] | YAML 1.1 syntax 'yes' resolves as bool in 1.1 but str in 1.2 at line 1, column 10"),
        ],
    );
}

#[test]
fn each_document_reads_under_its_own_yaml_directive() {
    let warn = WarnOptions {
        duplicate_keys: false,
        yaml_1_1: true,
    };

    // A directive picks the schema of the one document after it, whatever the
    // options select.
    let mixed = [
        (
            "%YAML 1.1\n---\nyes\n...\n%YAML 1.2\n---\nyes\n",
            "true; \"yes\" | YAML 1.1 syntax 'yes' resolves as bool in 1.1 but str in 1.2 at line 3, column 1",
        ),
        (
            "%YAML 1.2\n---\nyes\n...\n%YAML 1.1\n---\nyes\n",
            "\"yes\"; true | YAML 1.1 syntax 'yes' resolves as bool in 1.1 but str in 1.2 at line 7, column 1",
        ),
    ];
    for schema in [Schema::Yaml12, Schema::Yaml11] {
        let options = Options {
            schema,
            warn,
            ..Options::default()
        };
        assert_outcomes(options, &mixed);
    }

    // A document without a directive, even right after a versioned one,
    // reads under the options.
    let unversioned = "%YAML 1.1\n---\non\n---\nno\n";
    assert_outcomes(
        Options {
            schema: Schema::Yaml12,
            warn,
            ..Options::default()
        },
        &[(
            unversioned,
            "true; \"no\" | YAML 1.1 syntax 'on' resolves as bool in 1.1 but str in 1.2 at line 3, column 1",
        )],
    );
    assert_outcomes(
        Options {
            schema: Schema::Yaml11,
            warn,
            ..Options::default()
        },
        &[(
            unversioned,
            "true; false | YAML 1.1 syntax 'on' resolves as bool in 1.1 but str in 1.2 at line 3, column 1 | YAML 1.1 syntax 'no' resolves as bool in 1.1 but str in 1.2 at line 5, column 1",
        )],
    );

    // Keys compare by what they read as, so a document read as 1.1 repeats
    // `yes` as `true`, and one read as 1.2 does not.
    let rejecting = Options {
        duplicate_keys_error: true,
        ..Options::default()
    };
    assert_outcomes(
        rejecting,
        &[
            (
                "%YAML 1.1\n---\na\n...\n%YAML 1.2\n---\nyes: 1\ntrue: 2\n",
                "\"a\"; {\"yes\": 1, true: 2}",
            ),
            (
                "%YAML 1.2\n---\na\n...\n%YAML 1.1\n---\nyes: 1\ntrue: 2\n",
                "DuplicateKey: duplicate mapping key: true at 8:1",
            ),
        ],
    );

    // PyYAML compat reads every document the PyYAML way, as it always has.
    assert_outcomes(
        Options {
            schema: Schema::Yaml11PyYaml,
            ..Options::default()
        },
        &[("%YAML 1.2\n---\nyes\n", "true")],
    );
}

#[test]
fn the_node_limit_holds() {
    // Nine levels of ten aliases each pass ten million nodes.
    let mut bomb = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n");
    for level in 1..9 {
        let aliases = vec![format!("*a{}", level - 1); 10].join(", ");
        bomb.push_str(&format!("a{level}: &a{level} [{aliases}]\n"));
    }
    let message = "document expands to too many nodes (possible alias bomb)";
    assert_eq!(
        error(&bomb, Options::default()),
        (DecodeErrorKind::Parse, message.to_owned(), 6, 44)
    );

    // The budget spans the stream: each document fits on its own, the third
    // one passes it.
    let document = format!(
        "--- [&a [{}x], [{}*a]]\n",
        "x, ".repeat(999),
        "*a, ".repeat(3999)
    );
    let stream = document.repeat(3);
    let (kind, found, line, _) = error(&stream, Options::default());
    assert_eq!(
        (kind, found.as_str(), line),
        (DecodeErrorKind::Parse, message, 2)
    );
}

#[test]
fn deep_nesting_is_capped_without_overflowing_the_stack() {
    for input in [
        format!("{}{}", "[".repeat(5000), "]".repeat(5000)),
        format!("{}{}", "- ".repeat(1000), "a\n"),
        format!("{}b{}", "{a: ".repeat(1000), "}".repeat(1000)),
        "[".repeat(1001),
    ] {
        assert_eq!(
            error(&input, Options::default()).1,
            "maximum nesting depth (1000) exceeded"
        );
    }

    // At the cap, on a thread with a small stack: the decoder grows the
    // stack as it goes.
    let decoded = std::thread::Builder::new()
        .stack_size(128 * 1024)
        .spawn(move || {
            let mut shapes = Vec::new();
            for input in [
                format!("{}{}", "[".repeat(999), "]".repeat(999)),
                format!("{}{}", "- ".repeat(999), "a\n"),
            ] {
                let (documents, _) = decode(&input, Options::default()).expect("at the cap");
                let mut depth = 0;
                let mut node = &documents[0];
                while let Value::Sequence(items) = node {
                    depth += 1;
                    match items.first() {
                        Some(item) => node = item,
                        None => break,
                    }
                }
                shapes.push((depth, notation(node)));
                documents
                    .into_iter()
                    .for_each(crate::stack::drop_value_tree);
            }
            shapes
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(decoded, [(999, "[]".to_owned()), (999, "\"a\"".to_owned())]);
}

#[test]
fn what_no_yaml_allows_is_rejected_under_every_option() {
    // None of these may be read past. Under any options, the construct is
    // the error, at the same place.
    assert_outcomes(
        Options::default(),
        &[
            (
                "- \"a\"\n  \"b\"\n",
                "Parse: a block sequence entry must start with '-' at 2:3",
            ),
            (
                "&a ? b: c: d\n",
                "Parse: a mapping key is not allowed here at 1:1",
            ),
            (
                "[&a ? b : c]\n",
                "Parse: expected ',' or the end of the flow collection at 1:5",
            ),
            (
                "{a: [] ? b: c}\n",
                "Parse: expected ',' or the end of the flow collection at 1:8",
            ),
            (
                "{a: b c: d}\n",
                "Parse: expected ',' or the end of the flow collection at 1:8",
            ),
        ],
    );
    assert_outcomes(
        EVERYTHING,
        &[
            (
                "- \"a\"\n  \"b\"\n",
                "Parse: a block sequence entry must start with '-' at 2:3",
            ),
            (
                "&a ? b: c: d\n",
                "Parse: a mapping key is not allowed here at 1:1",
            ),
            (
                "[&a ? b : c]\n",
                "Parse: expected ',' or the end of the flow collection at 1:5",
            ),
            (
                "{a: [] ? b: c}\n",
                "Parse: expected ',' or the end of the flow collection at 1:8",
            ),
            (
                "{a: b c: d}\n",
                "Parse: expected ',' or the end of the flow collection at 1:8",
            ),
        ],
    );

    // The construct inside a collection key, or inside a repeated key's
    // value: the construct still wins over the key check.
    for (input, options) in [
        (
            "? [&a ? b : c]\n: v\n",
            Options {
                reject_complex_keys: true,
                ..Options::default()
            },
        ),
        (
            "{a: 1, a: {b: c d: e}}\n",
            Options {
                duplicate_keys_error: true,
                ..Options::default()
            },
        ),
    ] {
        assert_eq!(error(input, options).1, MISSING_COMMA_MESSAGE, "{input:?}");
    }

    // A single-document load whose scan fails: the decoder stops at the
    // construct in the first document, before the second one, and reports
    // the scanner error further on. Found by fuzzing.
    let single_document = Options {
        single_document: true,
        ..Options::default()
    };
    for input in [
        "- -\r .\r\r---\r- . .\r>*",
        "\t\n -\t[:]:]\n -\t[:]:[:]:!foo \"bar\"\n...\n--- !<tag:\n'x\n",
        "-\n \n ...-\r ? \n ivate\n---\n!foo \"ba r\"> #?\nag5:examplC\r:r\"\n",
    ] {
        let stopped = super::extra_document_check(input, Schema::Yaml12).unwrap();
        assert_eq!(stopped.message, MISSING_DASH_MESSAGE, "{input:?}");
        assert_eq!(error(input, single_document).0, DecodeErrorKind::Parse);
    }
    assert_outcomes(
        single_document,
        &[
            (
                "- -\r .\r\r---\r- . .\r>*",
                "Parse: unexpected content after block scalar indicator at 6:2",
            ),
            (
                "\t\n -\t[:]:]\n -\t[:]:[:]:!foo \"bar\"\n...\n--- !<tag:\n'x\n",
                "Parse: unterminated verbatim tag: expected '>' at 5:5",
            ),
            (
                "-\n \n ...-\r ? \n ivate\n---\n!foo \"ba r\"> #?\nag5:examplC\r:r\"\n",
                "Parse: a value must be indented past its mapping key \
                 (a key needs a ':' on the same line) at 5:2",
            ),
        ],
    );
}
