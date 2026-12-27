"""Messages that name something from the input show it safely.

A double-quoted scalar can hold any character through an escape, so a key, a
file name or a secret name can carry terminal escape sequences and line breaks.
An exception or a log record has to show those escaped, and cut a huge name off.
"""

from __future__ import annotations

import logging

import pytest

import yamlrocks

#: The YAML spelling of a hostile name, and how a message shows it.
HOSTILE = r"a\e[31mX\nfake line\u202e"
SHOWN = r"a\e[31mX\nfake line\u202e"

#: How many characters of a name a message shows.
MAX_CHARS = 100

#: Every character a message escapes.
UNSAFE = [
    *map(chr, range(0x20)),
    *map(chr, range(0x7F, 0xA0)),
    *"\u061c\u200e\u200f\u2028\u2029\u202a\u202b\u202c\u202d\u202e",
    *"\u2066\u2067\u2068\u2069\ufffe\uffff",
]


def _message(document: str, **arguments) -> str:
    """The text of the error loading ``document`` raises."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError) as caught:
        yamlrocks.loads(document, **arguments)
    return str(caught.value)


def _warning(caplog, document: str, **arguments) -> str:
    """The text of the one warning loading ``document`` logs."""
    with caplog.at_level(logging.WARNING, logger="yamlrocks"):
        yamlrocks.loads(document, **arguments)
    [record] = caplog.records
    return record.getMessage()


# -- Escaping ----------------------------------------------------------------


@pytest.mark.parametrize("extra", [0, yamlrocks.OPT_ROUND_TRIP])
def test_duplicate_key_error_escapes_the_key(extra):
    """A repeated key is escaped in the error of both readers."""
    document = f'"{HOSTILE}": 1\n"{HOSTILE}": 2\n'
    message = _message(document, option=yamlrocks.OPT_DUPLICATE_KEYS_ERROR | extra)
    assert message == f"duplicate mapping key: {SHOWN} at line 2, column 1"


def test_duplicate_key_warning_escapes_the_key(caplog):
    """A repeated key is escaped in the log record."""
    document = f'"{HOSTILE}": 1\n"{HOSTILE}": 2\n'
    message = _warning(caplog, document, option=yamlrocks.OPT_DUPLICATE_KEYS_WARN)
    assert message.startswith(f"duplicate mapping key '{SHOWN}' at line 2")


def test_nested_duplicate_key_escapes_direction_marks():
    """A direction mark in a string inside a repeated collection key is escaped."""
    document = '? ["a\\u202e"]\n: 1\n? ["a\\u202e"]\n: 2\n'
    message = _message(document, option=yamlrocks.OPT_DUPLICATE_KEYS_ERROR)
    assert message.startswith(r"duplicate mapping key: [a\u202e] at")


@pytest.mark.parametrize(
    ("target", "expected"),
    [
        (f"{HOSTILE}.yaml", f"cannot read included file '{SHOWN}.yaml': "),
        (f"../{HOSTILE}", f"'../{SHOWN}' resolves outside the configured include"),
    ],
)
def test_include_error_escapes_the_target(tmp_path, target, expected):
    """The target of an include is escaped in the errors about it."""
    message = _message(
        f'a: !include "{target}"\n',
        option=yamlrocks.OPT_INCLUDES,
        include_dir=tmp_path,
    )
    assert message.startswith(expected)


def test_missing_secret_escapes_the_name(tmp_path, caplog):
    """The name of an undefined secret is escaped in the error and the warning."""
    document = f'a: !secret "{HOSTILE}"\n'
    expected = f"secret '{SHOWN}' is not defined in any secrets.yaml"
    option = yamlrocks.OPT_SECRETS
    assert _message(document, option=option, include_dir=tmp_path).startswith(expected)

    option |= yamlrocks.OPT_SECRET_NOT_FOUND_WARN
    logged = _warning(caplog, document, option=option, include_dir=tmp_path)
    assert logged == f"{expected} at line 1"


def test_missing_env_var_escapes_the_name():
    """The name of an undefined environment variable is escaped."""
    message = _message('a: !env_var "X\\e[31m"\n', option=yamlrocks.OPT_ENV_VAR)
    assert message.startswith(r"environment variable X\e[31m is not defined")


def test_schema_error_escapes_the_property_and_the_path():
    """A property name is escaped in the message, and kept in ``schema_path``."""
    with pytest.raises(yamlrocks.YAMLRocksSchemaError) as caught:
        yamlrocks.loads('"k\\e[31m\\nx": 1\n', schema={"additionalProperties": False})

    shown = r"k\e[31m\nx"
    expected = f"additional property '{shown}' is not allowed at $.{shown} ("
    assert expected in str(caught.value)
    assert caught.value.schema_path == "$.k\x1b[31m\nx"


def test_scanner_error_escapes_the_character():
    """A direction mark where an escape goes is not echoed as it is."""
    assert r"escape character: '\\u202e'" in _message('"\\\u202e"')
    assert r"unicode escape: '\u202e'" in _message('"\\x\u202e"')


def test_node_edit_escapes_the_anchor_and_the_text():
    """An error of a round-trip edit escapes the anchor or text it names."""
    source = b'a: &x\xe2\x80\xae 1\nb: *x\xe2\x80\xae\nc: "t\\e\\n"\n'
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    with pytest.raises(ValueError, match=r"anchor '&x\\u202e', still referenced"):
        doc.node["a"].anchor = None
    with pytest.raises(ValueError, match=r'the text "t\\e\\n" does not read as !!int'):
        doc.node["c"].tag = "!!int"


@pytest.mark.parametrize("char", UNSAFE, ids=lambda char: f"U+{ord(char):04X}")
def test_the_location_escapes_what_the_message_does(char):
    """The file in the location, rendered in Python, is escaped as Rust does it."""
    key = f'"\\u{ord(char):04x}"'
    message = _message(
        f"{key}: 1\n{key}: 2\n", option=yamlrocks.OPT_DUPLICATE_KEYS_ERROR
    )
    shown = message.removeprefix("duplicate mapping key: ").partition(" at line")[0]
    assert shown.isprintable()

    error = yamlrocks.YAMLRocksDecodeError(
        "broken", file=char, line=1, include_stack=[(char, 2)]
    )
    assert str(error) == (
        f'broken in "{shown}", line 1\n  included from "{shown}", line 2'
    )
    assert error.file == char


# -- Length ------------------------------------------------------------------


@pytest.mark.parametrize("option", [0, yamlrocks.OPT_ROUND_TRIP])
def test_unknown_alias_is_cut_off(option):
    """A huge undefined alias is cut off in the error of both readers."""
    message = _message(f"a: *{'x' * 5000}\n", option=option)
    assert message == f"unknown alias: *{'x' * MAX_CHARS}... at line 1, column 4"


def test_long_names_are_cut_between_characters():
    """The cut counts characters, not bytes, and never splits an escape."""
    assert f"*{'é' * MAX_CHARS} at" in _message(f"a: *{'é' * MAX_CHARS}\n")

    key = f'"{"x" * (MAX_CHARS - 1)}\\n"'
    message = _message(
        f"{key}: 1\n{key}: 2\n", option=yamlrocks.OPT_DUPLICATE_KEYS_ERROR
    )
    assert f": {'x' * (MAX_CHARS - 1)}... at" in message


def test_long_paths_are_cut_off(tmp_path):
    """A path gets more room than a name, but not without end."""
    schema = {"additionalProperties": False}
    assert f"at $.{'k' * 500} (" in _message(f"{'k' * 500}: 1\n", schema=schema)
    assert len(_message(f"? {'k' * 5000}\n: 1\n", schema=schema)) < 1300

    message = _message(
        f'a: !include "{"d" * 5000}"\n',
        option=yamlrocks.OPT_INCLUDES,
        include_dir=tmp_path,
    )
    assert len(message) < 1200
    assert len(str(yamlrocks.YAMLRocksDecodeError("m", file="d" * 5000))) < 1100


def test_a_path_of_escapes_is_cut_by_what_is_shown():
    """The room of a path counts the characters shown, not the ones it holds."""
    error = yamlrocks.YAMLRocksDecodeError("m", file="\u202e" * 1000)
    assert len(str(error)) < 1100
    assert str(error).endswith('\\u202e..."')

    exact = "d" * 999
    assert str(yamlrocks.YAMLRocksDecodeError("m", file=f"{exact}\n")) == (
        f'm in "{exact}..."'
    )
    assert str(yamlrocks.YAMLRocksDecodeError("m", file=f"{exact}d")) == (
        f'm in "{exact}d"'
    )

    # A file in the include stack is shown the same way.
    stacked = yamlrocks.YAMLRocksDecodeError("m", include_stack=[(f"{exact}\n", 2)])
    assert str(stacked) == f'm\n  included from "{exact}...", line 2'


def test_a_file_name_that_is_not_utf8_is_escaped():
    """The bytes Python keeps as lone surrogates never reach a stream raw."""
    # What `os.fsdecode(b"\x9b31m.yaml")` gives where file names are bytes.
    name = "\udc9b31m.yaml"
    error = yamlrocks.YAMLRocksDecodeError("m", file=name)
    assert str(error) == 'm in "\\udc9b31m.yaml"'
    assert str(error).isprintable()


# -- Clean text --------------------------------------------------------------


def test_a_clean_message_is_unchanged():
    """Printable text, a backslash and non-ASCII included, is shown as it is."""
    document = "'C:\\new é 日本 \"q\"': 1\n'C:\\new é 日本 \"q\"': 2\n"
    message = _message(document, option=yamlrocks.OPT_DUPLICATE_KEYS_ERROR)
    expected = 'duplicate mapping key: C:\\new é 日本 "q" at line 2, column 1'
    assert message == expected
