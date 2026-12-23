"""The exception hierarchy: base class, subtree, builtin compatibility, and the
structured ``file``/``line``/``column`` (and ``include_stack``/``schema_path``)
attributes."""

from __future__ import annotations

import os
import pickle

import pytest

import yamlrocks
from yamlrocks import exceptions as ex


def test_everything_derives_from_the_base():
    """Every concrete error is a YAMLRocksError."""
    for name in ex.__all__:
        cls = getattr(ex, name)
        assert issubclass(cls, ex.YAMLRocksError)


def test_category_builtin_compatibility():
    """Decode and option errors are ValueErrors; encode errors are TypeErrors."""
    assert issubclass(ex.YAMLRocksDecodeError, ValueError)
    assert issubclass(ex.YAMLRocksOptionError, ValueError)
    assert issubclass(ex.YAMLRocksEncodeError, TypeError)


def test_parse_error_is_specific_and_located():
    """A syntax error is a YAMLRocksParseError carrying 1-based line/column."""
    with pytest.raises(ex.YAMLRocksParseError) as info:
        yamlrocks.loads(b'key: "unterminated')
    exc = info.value
    assert isinstance(exc, ex.YAMLRocksDecodeError)
    assert isinstance(exc, ValueError)
    assert exc.line == 1
    assert exc.column == 6
    assert exc.file is None  # in-memory input has no path
    assert exc.message


@pytest.mark.parametrize(
    "raw",
    [
        b"a: \xed\xa0\x80",  # UTF-8 lone surrogate
        b"\xff",  # invalid UTF-8 start byte
        b"key: \xc0\xaf",  # overlong UTF-8
        b"\xff\xfe\x00",  # UTF-16 LE, odd byte count
        b"\xff\xfe\x00\xd8",  # UTF-16 LE, unpaired surrogate
    ],
)
def test_malformed_encoding_is_a_yamlrocks_error(raw):
    """A malformed byte encoding raises a YAMLRocksError (not a bare ValueError
    leaking from Rust), so `except YAMLRocksError` catches it."""
    with pytest.raises(ex.YAMLRocksError) as info:
        yamlrocks.loads(raw)
    # It stays ValueError-compatible for existing callers.
    assert isinstance(info.value, ValueError)


@pytest.mark.parametrize("kind", [bytes, bytearray, memoryview])
@pytest.mark.parametrize(
    "read", [yamlrocks.loads, yamlrocks.loads_all, yamlrocks.upgrade]
)
def test_invalid_utf8_input_is_located(read, kind):
    """Bytes that are not UTF-8 carry a position, however they are passed in."""
    with pytest.raises(ex.YAMLRocksDecodeError) as info:
        read(kind(b"a: 1\nb: \xff\n"))
    assert (info.value.file, info.value.line, info.value.column) == (None, 2, 4)
    assert str(info.value).endswith(" from index 8 at line 2, column 4")


def test_duplicate_key_error(tmp_path):
    """A duplicate key under OPT_DUPLICATE_KEYS_ERROR is its own class."""
    with pytest.raises(ex.YAMLRocksDuplicateKeyError):
        yamlrocks.loads(b"a: 1\na: 2\n", option=yamlrocks.OPT_DUPLICATE_KEYS_ERROR)


def test_schema_error_carries_schema_path():
    """A schema failure is a YAMLRocksSchemaError with the failing path."""
    schema = {"type": "object", "properties": {"n": {"type": "integer"}}}
    with pytest.raises(ex.YAMLRocksSchemaError) as info:
        yamlrocks.loads(b"n: not-an-int\n", schema=schema)
    assert info.value.schema_path is not None


def test_include_not_found_is_specific(tmp_path):
    """A missing include is a YAMLRocksIncludeNotFoundError with file + chain."""
    (tmp_path / "main.yaml").write_text("x: !include nope.yaml\n")
    with pytest.raises(ex.YAMLRocksIncludeNotFoundError) as info:
        yamlrocks.load(str(tmp_path / "main.yaml"), option=yamlrocks.OPT_INCLUDES)
    exc = info.value
    assert isinstance(exc, ex.YAMLRocksIncludeError)
    assert isinstance(exc, ex.YAMLRocksDecodeError)
    assert exc.file is not None
    assert isinstance(exc.include_stack, list)


def test_circular_include_is_specific(tmp_path):
    """A cycle raises YAMLRocksCircularIncludeError."""
    (tmp_path / "a.yaml").write_text("x: !include b.yaml\n")
    (tmp_path / "b.yaml").write_text("y: !include a.yaml\n")
    with pytest.raises(ex.YAMLRocksCircularIncludeError):
        yamlrocks.load(str(tmp_path / "a.yaml"), option=yamlrocks.OPT_INCLUDES)


def test_include_depth_is_specific(tmp_path):
    """An over-deep include chain raises YAMLRocksIncludeDepthError."""
    for i in range(60):
        target = f"!include f{i + 1}.yaml" if i < 59 else "done"
        (tmp_path / f"f{i}.yaml").write_text(f"v: {target}\n")
    with pytest.raises(ex.YAMLRocksIncludeDepthError):
        yamlrocks.load(str(tmp_path / "f0.yaml"), option=yamlrocks.OPT_INCLUDES)


def test_include_confinement_is_specific(tmp_path):
    """An escape attempt raises YAMLRocksIncludeConfinementError."""
    (tmp_path / "outside.yaml").write_text("x: 1\n")
    cfg = tmp_path / "config"
    cfg.mkdir()
    (cfg / "main.yaml").write_text("x: !include ../outside.yaml\n")
    with pytest.raises(ex.YAMLRocksIncludeConfinementError):
        yamlrocks.load(str(cfg / "main.yaml"), option=yamlrocks.OPT_INCLUDES)


def test_secret_not_found_is_specific(tmp_path):
    """A missing secret raises YAMLRocksSecretNotFoundError (a SecretError)."""
    (tmp_path / "secrets.yaml").write_text("api_key: x\n")
    (tmp_path / "main.yaml").write_text("v: !secret missing\n")
    with pytest.raises(ex.YAMLRocksSecretNotFoundError) as info:
        yamlrocks.load(str(tmp_path / "main.yaml"), option=yamlrocks.OPT_SECRETS)
    assert isinstance(info.value, ex.YAMLRocksSecretError)


def test_env_var_error_is_specific(monkeypatch):
    """An undefined !env_var raises YAMLRocksEnvVarError."""
    monkeypatch.delenv("YAMLROCKS_UNSET_XYZ", raising=False)
    with pytest.raises(ex.YAMLRocksEnvVarError):
        yamlrocks.loads(
            b"v: !env_var YAMLROCKS_UNSET_XYZ\n", option=yamlrocks.OPT_ENV_VAR
        )


def test_unserializable_error_is_specific():
    """A value with no representation raises YAMLRocksUnserializableError."""
    with pytest.raises(ex.YAMLRocksUnserializableError) as info:
        yamlrocks.dumps(object())
    assert isinstance(info.value, ex.YAMLRocksEncodeError)
    assert isinstance(info.value, TypeError)


def test_load_enriches_file_attribute(tmp_path):
    """Errors from load() know the path they came from."""
    bad = tmp_path / "bad.yaml"
    bad.write_text('key: "unterminated')
    with pytest.raises(ex.YAMLRocksParseError) as info:
        yamlrocks.load(str(bad))
    assert info.value.file == os.fspath(bad)


# -- Where an error points -----------------------------------------------------

INC = yamlrocks.OPT_INCLUDES
RESULTS = {
    "data": 0,
    "annotated": yamlrocks.OPT_ANNOTATED,
    "round-trip": yamlrocks.OPT_ROUND_TRIP,
}
each_result = pytest.mark.parametrize(
    "result", [pytest.param(flags, id=name) for name, flags in RESULTS.items()]
)


@pytest.fixture
def config(tmp_path):
    """Write files to a directory and load its main.yaml, returning the error."""

    def failing_load(files, **options):
        for name, text in files.items():
            path = tmp_path / name
            path.parent.mkdir(exist_ok=True)
            path.write_bytes(text if isinstance(text, bytes) else text.encode())
        with pytest.raises(yamlrocks.YAMLRocksDecodeError) as info:
            yamlrocks.load(str(tmp_path / "main.yaml"), **options)
        return info.value

    return failing_load


def _location(exc, base):
    """The location attributes of an error, with files relative to ``base``."""

    def name(file):
        return None if file is None else os.path.relpath(file, base).replace("\\", "/")

    stack = [(name(file), line) for file, line in exc.include_stack]
    return name(exc.file), exc.line, exc.column, stack


# Each way to hand a load a handler for `!j`, which gets the tag's value.
HANDLERS = {
    "tag_handler": lambda handle: {"tag_handler": lambda tag, value: handle(value)},
    "tags": lambda handle: {"tags": {"!j": handle}},
}
each_handler = pytest.mark.parametrize(
    "handler", [pytest.param(given, id=name) for name, given in HANDLERS.items()]
)
each_data_result = pytest.mark.parametrize(
    "result",
    [pytest.param(RESULTS[name], id=name) for name in ("data", "annotated")],
)

# A `!j` whose value is broken YAML, at line 2 and column 4.
BROKEN_TEXT = "a: 1\nk: !j '[1'\n"
BROKEN_TEXT_MESSAGE = "unclosed flow collection at end of input at line 1, column 3"


# Each way to include `d/inc.yaml`, whose content is a mapping.
INCLUDES = {
    "!include": "!include d/inc.yaml",
    "!include_dir_named": "!include_dir_named d",
    "!include_dir_list": "!include_dir_list d",
    "!include_dir_merge_named": "!include_dir_merge_named d",
    "!include_dir_merge_list": "!include_dir_merge_list d",
}
each_include = pytest.mark.parametrize(
    "directive",
    [pytest.param(text, id=name) for name, text in INCLUDES.items()],
)


@each_result
@each_include
def test_a_duplicate_key_names_the_included_file(directive, result, config, tmp_path):
    """A duplicate key in an included file carries that file with its line."""
    exc = config(
        {"main.yaml": f"k: {directive}\n", "d/inc.yaml": "\na: 1\nb: 2\na: 3\n"},
        option=INC | result | yamlrocks.OPT_DUPLICATE_KEYS_ERROR,
    )
    assert type(exc) is ex.YAMLRocksDuplicateKeyError
    assert _location(exc, tmp_path) == ("d/inc.yaml", 4, 1, [])


@each_result
def test_a_duplicate_key_across_merged_files_names_the_second(result, config, tmp_path):
    """A key two merged files both hold is reported in the file that repeats it."""
    exc = config(
        {
            "main.yaml": "k: !include_dir_merge_named d\n",
            "d/one.yaml": "a: 1\n",
            "d/two.yaml": "b: 1\na: 2\n",
        },
        option=INC | result | yamlrocks.OPT_DUPLICATE_KEYS_ERROR,
    )
    assert _location(exc, tmp_path) == ("d/two.yaml", 2, 1, [])


@each_result
@each_include
def test_a_schema_error_names_the_included_file(directive, result, config, tmp_path):
    """A schema failure in an included file carries that file with its line."""
    exc = config(
        {"main.yaml": f"k: {directive}\n", "d/inc.yaml": "# c\na: 1\nbad: text\n"},
        option=INC | result,
        schema={"$ref": "#/$defs/bad", "$defs": {"bad": _BAD_IS_AN_INTEGER}},
    )
    assert type(exc) is ex.YAMLRocksSchemaError
    assert _location(exc, tmp_path) == ("d/inc.yaml", 3, 6, [])
    assert exc.schema_path.endswith(".bad")


# `bad` is an integer, however deep the include form puts it.
_BAD_IS_AN_INTEGER = {
    "properties": {"bad": {"type": "integer"}},
    "additionalProperties": {"$ref": "#/$defs/bad"},
    "items": {"$ref": "#/$defs/bad"},
}


@each_result
@each_include
def test_a_parse_error_names_the_included_file(directive, result, config, tmp_path):
    """Malformed YAML in an included file carries it, and what included it."""
    exc = config(
        {"main.yaml": f"a: 1\nk: {directive}\n", "d/inc.yaml": "a: 1\nb: 'x\n"},
        option=INC | result,
    )
    assert type(exc) is ex.YAMLRocksParseError
    assert _location(exc, tmp_path) == ("d/inc.yaml", 2, 4, [("main.yaml", 2)])


@pytest.mark.parametrize("result", [0, yamlrocks.OPT_ANNOTATED])
def test_a_complex_key_names_the_included_file(result, config, tmp_path):
    """A rejected complex key in an included file carries that file."""
    exc = config(
        {"main.yaml": "k: !include inc.yaml\n", "inc.yaml": "a: 1\ns: {{ x }}\n"},
        option=INC | result | yamlrocks.OPT_REJECT_COMPLEX_KEYS,
    )
    assert type(exc) is ex.YAMLRocksComplexKeyError
    assert _location(exc, tmp_path) == ("inc.yaml", 2, 5, [])


@pytest.mark.parametrize("result", [0, yamlrocks.OPT_ANNOTATED])
def test_an_alias_bomb_names_the_included_file(result, config, tmp_path):
    """An alias bomb in an included file is reported in it by a load."""
    exc = config(
        {"main.yaml": "k: !include inc.yaml\n", "inc.yaml": _BOMB}, option=INC | result
    )
    assert _location(exc, tmp_path)[0] == "inc.yaml"
    assert exc.line is not None


def test_an_alias_bomb_read_from_a_document_names_the_included_file(tmp_path):
    """So is one that only surfaces when a round-trip document is read."""
    (tmp_path / "main.yaml").write_text("\n\nk: !include inc.yaml\n")
    (tmp_path / "inc.yaml").write_text(_BOMB)
    doc = yamlrocks.load(tmp_path / "main.yaml", option=INC | yamlrocks.OPT_ROUND_TRIP)
    for read in (doc.to_dict, doc.walk, lambda: doc["k"].to_dict()):
        with pytest.raises(ex.YAMLRocksParseError, match="alias bomb") as info:
            read()
        assert info.value.file == str(tmp_path / "inc.yaml")


# Each level lists the one before ten times over.
_BOMB = "l0: &l0 [x]\n" + "".join(
    f"l{n}: &l{n} [{', '.join([f'*l{n - 1}'] * 10)}]\n" for n in range(1, 10)
)


@each_result
def test_a_missing_include_in_the_main_file_names_its_directive(
    result, config, tmp_path
):
    """The directive that asks for a missing file is on the include stack."""
    exc = config({"main.yaml": "x: 1\nk: !include no.yaml\n"}, option=INC | result)
    assert type(exc) is ex.YAMLRocksIncludeNotFoundError
    assert _location(exc, tmp_path) == ("no.yaml", None, None, [("main.yaml", 2)])


@each_result
def test_the_include_stack_pairs_each_file_with_its_own_line(result, config, tmp_path):
    """Three files deep, every pair is a file and the line in that same file."""
    files = {
        "main.yaml": "#\n" * 4 + "k: !include b.yaml\n",
        "b.yaml": "#\nk: !include c.yaml\n",
        "c.yaml": "#\n" * 8 + "k: !include missing.yaml\n",
    }
    exc = config(files, option=INC | result)
    stack = [("main.yaml", 5), ("b.yaml", 2), ("c.yaml", 9)]
    assert _location(exc, tmp_path) == ("missing.yaml", None, None, stack)
    assert str(exc).splitlines()[1:] == [
        f'  included from "{tmp_path / file}", line {line}'
        for file, line in reversed(stack)
    ]

    # An error with a position of its own is below the last directive.
    files["c.yaml"] = "#\n" * 8 + "k: ]\n"
    exc = config(files, option=INC | result)
    assert _location(exc, tmp_path) == ("c.yaml", 9, 4, stack[:2])


def test_a_missing_include_in_a_directory_member(config, tmp_path):
    """A file from a directory include is on the stack like any other."""
    exc = config(
        {
            "main.yaml": "k: !include_dir_list d\n",
            "d/one.yaml": "a: 1\n",
            "d/two.yaml": "\nz: !include no.yaml\n",
        },
        option=INC,
    )
    stack = [("main.yaml", 1), ("d/two.yaml", 2)]
    assert _location(exc, tmp_path) == ("d/no.yaml", None, None, stack)


@pytest.mark.skipif(
    not hasattr(os, "geteuid") or os.geteuid() == 0,
    reason="needs permission bits that stop a read",
)
def test_an_unreadable_directory_below_an_include_is_named(config, tmp_path):
    """The text names the directory that failed, not only the directive above it."""
    locked = tmp_path / "d" / "locked"
    locked.mkdir(parents=True)
    locked.chmod(0)
    try:
        exc = config(
            {"main.yaml": "k: !include_dir_list d\n"},
            option=INC | yamlrocks.OPT_INCLUDE_DIR_RECURSIVE,
        )
    finally:
        locked.chmod(0o700)
    assert _location(exc, tmp_path) == ("d/locked", None, None, [("main.yaml", 1)])
    assert str(exc).startswith(f"cannot read directory '{locked}': ")


def test_a_circular_include_lists_every_directive_of_the_loop(tmp_path, config):
    """The stack shows how a circular include came back to where it was."""
    exc = config(
        {
            "main.yaml": "x: 1\nk: !include a.yaml\n",
            "a.yaml": "\n\nk: !include b.yaml\n",
            "b.yaml": "\nk: !include a.yaml\n",
        },
        option=INC,
    )
    stack = [("main.yaml", 2), ("a.yaml", 3), ("b.yaml", 2)]
    assert _location(exc, tmp_path) == ("a.yaml", None, None, stack)


@pytest.mark.parametrize(
    ("directive", "error", "column"),
    [
        ("!include ../no.yaml", ex.YAMLRocksIncludeConfinementError, 13),
        ("!include", ex.YAMLRocksIncludeError, 12),
        ("!secret no", ex.YAMLRocksSecretNotFoundError, 12),
        ("!env_var YAMLROCKS_UNSET_XYZ", ex.YAMLRocksEnvVarError, 13),
    ],
)
def test_a_bad_directive_is_located_where_it_is_written(
    directive, error, column, config, tmp_path
):
    """An error in a directive itself carries its own file, line and column."""
    option = INC | yamlrocks.OPT_SECRETS | yamlrocks.OPT_ENV_VAR
    exc = config({"main.yaml": f"x: 1\nk: {directive}\n"}, option=option)
    assert type(exc) is error
    assert _location(exc, tmp_path) == ("main.yaml", 2, column, [])

    exc = config(
        {"main.yaml": "k: !include inc.yaml\n", "inc.yaml": f"\n\nk: {directive}\n"},
        option=option,
    )
    assert type(exc) is error
    assert _location(exc, tmp_path) == ("inc.yaml", 3, column, [("main.yaml", 1)])


def test_a_too_deep_include_is_located_where_it_is_written(config, tmp_path):
    """The include past the depth limit carries its own file and line."""
    files = {f"f{n}.yaml": f"\nv: !include f{n + 1}.yaml\n" for n in range(60)}
    exc = config({"main.yaml": "v: !include f0.yaml\n", **files}, option=INC)
    assert type(exc) is ex.YAMLRocksIncludeDepthError
    stack = [("main.yaml", 1), *((f"f{n}.yaml", 2) for n in range(49))]
    assert _location(exc, tmp_path) == ("f49.yaml", 2, 13, stack)


@each_result
@each_include
def test_invalid_utf8_names_the_included_file(directive, result, config, tmp_path):
    """An included file that is not UTF-8 is there, so it is not reported missing."""
    exc = config(
        {"main.yaml": f"a: 1\nk: {directive}\n", "d/inc.yaml": b"a: 1\nb: \xff\n"},
        option=INC | result,
    )
    assert type(exc) is ex.YAMLRocksDecodeError
    assert exc.message.startswith("invalid UTF-8: ")
    assert _location(exc, tmp_path) == ("d/inc.yaml", 2, 4, [("main.yaml", 2)])


@pytest.mark.parametrize(
    ("content", "line", "column"),
    [
        (b"\xff", 1, 1),
        (b"\xef\xbb\xbfa: \xff", 1, 4),
        ("é: ☃".encode() + b"\xff", 1, 5),
        (b"a: 1\r\nb: 2\rc: \xff", 3, 4),
        (b"a: 1\nb: \xe2\x98", 2, 4),
    ],
    ids=["first byte", "behind a BOM", "wide characters", "CR and CRLF", "cut off"],
)
def test_invalid_utf8_is_located_in_characters(content, line, column, config, tmp_path):
    """The position is the one an editor shows, in an included file and the main one."""
    exc = config({"main.yaml": content})
    assert type(exc) is ex.YAMLRocksDecodeError
    assert _location(exc, tmp_path) == ("main.yaml", line, column, [])

    exc = config({"main.yaml": "k: !include i.yaml\n", "i.yaml": content}, option=INC)
    assert _location(exc, tmp_path) == ("i.yaml", line, column, [("main.yaml", 1)])


@pytest.mark.parametrize(
    ("secrets", "line", "column"),
    [
        (b"a: 1\ns: \xff\n", 2, 4),
        ("a: 1\ns: 'x\n", 2, 4),
        ("# c\n- 1\n", 2, 1),
        ("s: 1\nt: [1, !secret s]\n", 2, 16),
    ],
    ids=["invalid UTF-8", "malformed", "a list", "nested secret"],
)
def test_a_broken_secrets_file_is_located(secrets, line, column, config, tmp_path):
    """An error in a secrets.yaml carries that file and the line in it."""
    exc = config(
        {"main.yaml": "x: 1\nk: !secret s\n", "secrets.yaml": secrets},
        option=yamlrocks.OPT_SECRETS,
    )
    assert type(exc) is ex.YAMLRocksIncludeError
    assert _location(exc, tmp_path) == ("secrets.yaml", line, column, [])


@each_result
def test_a_string_without_a_path_gets_no_file_name(result, tmp_path):
    """`loads()` on a string invents no name for it, on the include stack either."""
    option = INC | yamlrocks.OPT_ENV_VAR | result
    with pytest.raises(ex.YAMLRocksIncludeNotFoundError) as missing:
        yamlrocks.loads("\nk: !include no.yaml\n", option=option, include_dir=tmp_path)
    assert missing.value.file == str(tmp_path / "no.yaml")
    assert missing.value.include_stack == [(None, 2)]
    assert str(missing.value).endswith("\n  included from line 2")

    with pytest.raises(ex.YAMLRocksEnvVarError) as undefined:
        yamlrocks.loads(
            "k: !env_var YAMLROCKS_UNSET_XYZ\n", option=option, include_dir=tmp_path
        )
    assert (undefined.value.file, undefined.value.line) == (None, 1)
    assert str(undefined.value).endswith("is not defined at line 1, column 13")


@each_result
def test_str_names_the_file_as_pyyaml_does(result, config, tmp_path):
    """With a file known, `str()` has a mark in PyYAML's form, once, on its line."""
    option = INC | result | yamlrocks.OPT_DUPLICATE_KEYS_ERROR
    exc = config({"main.yaml": "a: 1\na: 2\n"}, option=option)
    main = tmp_path / "main.yaml"
    assert str(exc) == f'duplicate mapping key: a in "{main}", line 2, column 1'
    assert exc.message == "duplicate mapping key: a"

    exc = config({"main.yaml": "a: x\n"}, option=option, schema=_A_IS_AN_INTEGER)
    assert str(exc) == (
        "schema validation failed: expected type integer, found string at $.a "
        f'in "{main}", line 1, column 4'
    )

    exc = config(
        {"main.yaml": "\na: !include inc.yaml\n", "inc.yaml": "b: 'x\n"}, option=option
    )
    assert str(exc) == (
        f'unterminated single-quoted scalar in "{tmp_path / "inc.yaml"}", '
        f'line 1, column 4\n  included from "{main}", line 2'
    )


_A_IS_AN_INTEGER = {"properties": {"a": {"type": "integer"}}}


def test_str_without_a_file_keeps_the_position():
    """Without a file, `str()` says at which line, and a schema error in brackets."""
    with pytest.raises(ex.YAMLRocksParseError) as info:
        yamlrocks.loads("a: 'x")
    assert str(info.value) == "unterminated single-quoted scalar at line 1, column 4"

    with pytest.raises(ex.YAMLRocksSchemaError) as info:
        yamlrocks.loads("a: x", schema=_A_IS_AN_INTEGER)
    assert str(info.value).endswith("found string at $.a (line 1, column 4)")


@each_data_result
@each_handler
@each_include
def test_a_handler_error_names_the_included_file(
    directive, handler, result, config, tmp_path
):
    """An error from parsing a tag's text is placed at the tag, in its own file."""
    exc = config(
        {"main.yaml": f"a: 1\nk: {directive}\n", "d/inc.yaml": BROKEN_TEXT},
        option=INC | result,
        **handler(yamlrocks.loads),
    )
    assert type(exc) is ex.YAMLRocksParseError
    assert _location(exc, tmp_path) == ("d/inc.yaml", 2, 4, [])
    assert exc.message == BROKEN_TEXT_MESSAGE
    assert str(exc) == f'{BROKEN_TEXT_MESSAGE} in "{exc.file}", line 2, column 4'


@each_data_result
@each_handler
def test_a_handler_error_is_placed_at_its_tag(handler, result, tmp_path):
    """The main file is named when there is one, and a string has only the position."""
    path = tmp_path / "main.yaml"
    path.write_text(BROKEN_TEXT)
    options = {"option": result, **handler(yamlrocks.loads)}
    place = f'in "{path}", line 2, column 4'
    for load, source, end in [
        (yamlrocks.load, path, place),
        (yamlrocks.load_all, path, place),
        (yamlrocks.loads, BROKEN_TEXT, "at line 2, column 4"),
        (yamlrocks.loads_all, BROKEN_TEXT, "at line 2, column 4"),
    ]:
        with pytest.raises(ex.YAMLRocksParseError) as info:
            load(source, **options)
        assert str(info.value) == f"{BROKEN_TEXT_MESSAGE} {end}"


@each_data_result
@pytest.mark.parametrize(
    ("source", "line", "column"),
    [
        ("a: 1\nk: !j\n  b: 1\n", 2, 4),
        ("k: !j\n- 1\n", 1, 4),
        ("k: &x !j {b: 1}\n", 1, 4),
        ("k:\n  !j\n  - 1\n", 2, 3),
        ("k: !j\n", 1, 4),
        ("!j b: 1\n", 1, 1),
        ("? !j [1]\n: 1\n", 1, 3),
        ("b: &x !j 1\nc: *x\n", 1, 4),
        ("b: [1, !o [!j 2]]\n", 1, 12),
        ("b:\n  <<: !j {c: 1}\n", 2, 7),
    ],
    ids=[
        "mapping",
        "sequence",
        "behind an anchor",
        "below its key",
        "empty",
        "key",
        "collection key",
        "aliased",
        "inside another tag",
        "merge source",
    ],
)
def test_a_handler_error_points_at_the_tag(source, line, column, result):
    """An error a handler raises itself gets the place of the tag, not of its content."""

    def refuse(value):
        raise ex.YAMLRocksDecodeError("no good")

    with pytest.raises(ex.YAMLRocksDecodeError) as info:
        yamlrocks.loads(source, option=result, tags={"!j": refuse, "!o": list})
    assert (info.value.line, info.value.column) == (line, column)
    assert str(info.value) == f"no good at line {line}, column {column}"


@each_data_result
@pytest.mark.parametrize(
    ("secrets", "line", "column"),
    [
        ("# note\ns: !j x\n", 2, 4),
        ("s:\n  k: !j x\n", 2, 6),
        ("b: &b 1\ns: !j\n  k: *b\n", 2, 4),
        ("b: &b 1\ns: {k: !j [*b]}\n", 2, 8),
        ("b: &b !j [1]\ns: [*b]\n", 1, 4),
    ],
    ids=["value", "inside", "mapping with an alias", "sequence with one", "aliased"],
)
def test_a_handler_error_names_the_secrets_file(
    secrets, line, column, result, config, tmp_path
):
    """A tag in a secret is placed in its secrets.yaml, not at the `!secret`."""

    def refuse(value):
        raise ex.YAMLRocksDecodeError("no good")

    exc = config(
        {"main.yaml": "x: 1\ny: 2\nk: !secret s\n", "secrets.yaml": secrets},
        option=yamlrocks.OPT_SECRETS | result,
        tags={"!j": refuse},
    )
    assert _location(exc, tmp_path) == ("secrets.yaml", line, column, [])


@each_data_result
def test_a_handler_error_moves_its_include_directives_to_the_message(result):
    """Directives in the text a handler reads do not lead to the tag."""

    def refuse(value):
        raise ex.YAMLRocksDecodeError("no good", include_stack=[(None, 7)])

    with pytest.raises(ex.YAMLRocksDecodeError) as info:
        yamlrocks.loads("a: 1\nk: !j 1\n", option=result, tags={"!j": refuse})
    assert info.value.include_stack == []
    assert info.value.message == "no good\n  included from line 7"
    assert str(info.value) == f"{info.value.message} at line 2, column 4"


@each_data_result
def test_a_handler_error_that_names_a_file_keeps_it(result, config, tmp_path):
    """A handler that loads a file of its own raises an error about that file."""
    exc = config(
        {"main.yaml": "k: !j other.yaml\n", "other.yaml": "a: 1\nb: 'x\n"},
        option=result,
        tags={"!j": lambda name: yamlrocks.load(tmp_path / name)},
    )
    assert _location(exc, tmp_path) == ("other.yaml", 2, 4, [])
    assert exc.message == "unterminated single-quoted scalar"


@each_data_result
def test_a_handler_error_of_another_kind_is_left_alone(result):
    """An error that is not one of YAMLRocks reaches the caller as it was raised."""
    error = ValueError("mine")

    def refuse(value):
        raise error

    with pytest.raises(ValueError, match=r"^mine$") as info:
        yamlrocks.loads("k: !j 1\n", option=result, tags={"!j": refuse})
    assert info.value is error
    assert vars(error) == {}


def _refuse(*_):
    """A callback that refuses what it is called for."""
    raise ex.YAMLRocksDecodeError("no good")


# One load for each step that can fail on the main file, with its options.
ROOT_ERRORS = {
    "syntax": ("a: [1\n", {}),
    "utf-8": (b"a: \xff\n", {}),
    "utf-16": (b"\xff\xfea", {}),
    "duplicate key": ("a: 1\na: 2\n", {"option": yamlrocks.OPT_DUPLICATE_KEYS_ERROR}),
    "schema": ("a: x\n", {"schema": {"required": ["b"]}}),
    "schema resolver": (
        "# yaml-language-server: $schema=x\na: 1\n",
        {"schema": "auto", "schema_resolver": _refuse},
    ),
    "tag handler": ("a: !j 1\n", {"tags": {"!j": _refuse}}),
}


@pytest.mark.parametrize("extra", [0, INC], ids=["plain", "with includes"])
@pytest.mark.parametrize("result", [0, yamlrocks.OPT_ANNOTATED], ids=["data", "ann"])
@pytest.mark.parametrize(("source", "options"), ROOT_ERRORS.values(), ids=ROOT_ERRORS)
def test_root_path_names_every_error_in_the_text(
    source, options, result, extra, tmp_path
):
    """`loads(root_path=...)` raises the error `load()` raises for that file."""
    path = tmp_path / "main.yaml"
    path.write_bytes(source if isinstance(source, bytes) else source.encode())
    option = options.get("option", 0) | result | extra
    options = {
        **options,
        "option": option,
        **({"include_dir": tmp_path} if extra else {}),
    }

    with pytest.raises(ex.YAMLRocksDecodeError) as loaded:
        yamlrocks.load(path, **options)
    with pytest.raises(ex.YAMLRocksDecodeError) as info:
        yamlrocks.loads(source, root_path=path, **options)
    assert info.value.file == str(path)
    assert str(info.value) == str(loaded.value)


def test_root_path_leaves_other_errors_alone(tmp_path):
    """An error that names a file, or is not one of YAMLRocks, is not touched."""
    named = ex.YAMLRocksDecodeError("no", file="other.yaml")
    foreign = ValueError("no")
    for error in (named, foreign):

        def refuse(value, error=error):
            raise error

        with pytest.raises(ValueError, match="no") as info:
            yamlrocks.loads("!j 1", root_path="main.yaml", tags={"!j": refuse})
        assert info.value is error
    assert named.file == "other.yaml"
    assert vars(foreign) == {}


def test_root_path_does_not_read_the_attributes_of_other_errors():
    """Looking at an error that is not one of YAMLRocks could run its code."""
    reads = []

    class Foreign(Exception):
        @property
        def file(self):
            reads.append("file")

    def refuse(value):
        raise Foreign

    with pytest.raises(Foreign):
        yamlrocks.loads("!j 1", root_path="main.yaml", tags={"!j": refuse})
    assert reads == []


def test_root_path_does_not_blame_the_file_for_the_options():
    """A mistake in the call is not one in the file, so its error names none."""
    option = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_REJECT_COMPLEX_KEYS
    with pytest.raises(ex.YAMLRocksOptionError) as info:
        yamlrocks.loads("a: 1", root_path="main.yaml", option=option)
    assert "main.yaml" not in str(info.value)


@pytest.mark.skipif(os.name == "nt", reason="file names are text on Windows")
@pytest.mark.parametrize("load", [yamlrocks.load, yamlrocks.load_all])
def test_a_file_name_that_is_not_utf8_is_kept(load, tmp_path):
    """The name on the error opens the file, also when it has no UTF-8 spelling."""
    path = os.path.join(tmp_path, os.fsdecode(b"\xff.yaml"))
    try:
        with open(path, "w") as handle:
            handle.write("a: [1\n")
    except OSError:
        pytest.skip("the file system takes UTF-8 names only")

    with pytest.raises(ex.YAMLRocksParseError) as info:
        load(path)
    assert info.value.file == path


class _Unhashable:
    """What a handler can make of a key that no `dict` takes."""

    __hash__ = None


UNHASHABLE_TAGS = {"!u": lambda value: _Unhashable(), "!ok": str, "!t": tuple}


@each_data_result
@each_include
def test_an_unhashable_key_names_the_included_file(directive, result, config, tmp_path):
    """The error is placed at the tag of the key, in the file the key is in."""
    exc = config(
        {
            "main.yaml": f"a: 1\nk: {directive}\n",
            "d/inc.yaml": "a: 1\n\n!u b: 1\n",
        },
        option=INC | result,
        tags=UNHASHABLE_TAGS,
    )
    assert _location(exc, tmp_path) == ("d/inc.yaml", 3, 1, [])
    assert exc.message == "mapping key is not hashable in Python"
    assert isinstance(exc.__cause__, TypeError)


@each_data_result
@pytest.mark.parametrize(
    ("source", "line", "column"),
    [
        ("a: 1\n!u b: 1\n", 2, 1),
        ("? !u [1]\n: 1\n", 1, 3),
        ("? [!ok 1, !u 2]\n: 1\n", 1, 11),
        ("? {!ok a: [1, !u b]}\n: 1\n", 1, 15),
        ("? !plain [1, !u 2]\n: 1\n", 1, 14),
        ("? !t [1, !u 2]\n: 1\n", 1, 3),
        ("a: &x !u b\n*x : 1\n", 1, 4),
        ("a: &x [!u b]\n? [1, *x]\n: 1\n", 1, 8),
        ("<<: !ok x\n!u b: 1\n", 2, 1),
        ("a:\n  <<: {!u b: 1}\n", 2, 8),
    ],
    ids=[
        "scalar",
        "sequence",
        "inside a sequence",
        "inside a mapping",
        "under a tag without a handler",
        "under a tag with one",
        "alias",
        "alias inside",
        "next to a merge",
        "merged",
    ],
)
def test_an_unhashable_key_points_at_the_tag(source, line, column, result):
    """Of the tags in a key, the one whose handler made it unhashable is named."""
    with pytest.raises(ex.YAMLRocksDecodeError, match="not hashable") as info:
        yamlrocks.loads(source, option=result, tags=UNHASHABLE_TAGS)
    assert (info.value.line, info.value.column) == (line, column)


@each_data_result
def test_an_error_from_hashing_a_key_is_placed(result, config, tmp_path):
    """A YAMLRocks error a key raises itself is placed at its tag as well."""

    class Refusing:
        def __hash__(self):
            raise ex.YAMLRocksDecodeError("no good")

    exc = config(
        {"main.yaml": "k: !include inc.yaml\n", "inc.yaml": "a: 1\n!r b: 1\n"},
        option=INC | result,
        tags={"!r": lambda value: Refusing()},
    )
    assert _location(exc, tmp_path) == ("inc.yaml", 2, 1, [])
    assert exc.message == "no good"


class _HashRaises:
    """A key whose hash raises each of `errors` once, and then works."""

    def __init__(self, *errors):
        self.errors = list(errors)

    def __hash__(self):
        if self.errors:
            raise self.errors.pop(0)
        return 1


@each_data_result
@pytest.mark.parametrize("error", [TypeError("no"), ex.YAMLRocksDecodeError("no")])
def test_a_key_that_fails_to_hash_only_once_is_placed(error, result):
    """The tag of a whole key is known without hashing the key again."""
    key = _HashRaises(error)
    with pytest.raises(ex.YAMLRocksDecodeError) as info:
        yamlrocks.loads("a: 1\n!r b: 1\n", option=result, tags={"!r": lambda _: key})
    assert (info.value.line, info.value.column) == (2, 1)


@each_data_result
def test_a_key_that_fails_to_compare_is_placed(result):
    """A `TypeError` from comparing a key a handler made is placed at its tag."""

    class Incomparable:
        def __hash__(self):
            return hash("a")

        def __eq__(self, other):
            raise TypeError("no")

    tags = {"!r": lambda _: Incomparable()}
    with pytest.raises(ex.YAMLRocksDecodeError) as info:
        yamlrocks.loads("a: 1\n!r b: 1\n", option=result, tags=tags)
    assert (info.value.line, info.value.column) == (2, 1)


@each_data_result
def test_an_interrupt_while_locating_a_key_is_raised(result):
    """Hashing the parts of a failed key again does not swallow an interrupt."""
    key = _HashRaises(TypeError("no"), KeyboardInterrupt("stop"))
    with pytest.raises(KeyboardInterrupt, match="stop"):
        yamlrocks.loads("? [!r b]\n: 1\n", option=result, tags={"!r": lambda _: key})


@each_data_result
def test_a_failed_search_for_a_key_keeps_its_error(result):
    """A handler that drops itself from the registry leaves nothing to find."""
    tags = {}

    def drop(value):
        tags.clear()
        return _Unhashable()

    tags["!d"] = drop
    with pytest.raises(ex.YAMLRocksDecodeError, match="not hashable"):
        yamlrocks.loads("? !d [1]\n: 1\n", option=result, tags=tags)


# Each callback for an undefined reference, with the directive that calls it.
MISSING = {
    "on_missing_secret": ("!secret nope", yamlrocks.OPT_SECRETS, 12),
    "on_missing_env_var": ("!env_var YR_NOPE", yamlrocks.OPT_ENV_VAR, 13),
}


@each_result
@pytest.mark.parametrize("callback", MISSING)
def test_a_missing_reference_callback_error_is_placed(
    callback, result, config, tmp_path, monkeypatch
):
    """The error points at the undefined name, as the one it stands in for does."""
    monkeypatch.delenv("YR_NOPE", raising=False)
    directive, flag, column = MISSING[callback]
    option = INC | flag | result

    def refuse(name, file, line):
        raise ex.YAMLRocksDecodeError(f"no {name}")

    files = {"main.yaml": "x: 1\ny: !include inc.yaml\n"}
    files["inc.yaml"] = f"a: 1\nb: 2\nk: {directive}\n"
    exc = config(files, option=option, **{callback: refuse})
    assert _location(exc, tmp_path) == ("inc.yaml", 3, column, [])
    raised = config(files, option=option)
    assert (exc.file, exc.line, exc.column) == (raised.file, raised.line, raised.column)

    exc = config({"main.yaml": files["inc.yaml"]}, option=option, **{callback: refuse})
    assert _location(exc, tmp_path) == ("main.yaml", 3, column, [])

    with pytest.raises(ex.YAMLRocksDecodeError) as info:
        yamlrocks.loads(
            files["inc.yaml"],
            option=option,
            include_dir=tmp_path,
            **{callback: refuse},
        )
    assert _location(info.value, tmp_path) == (None, 3, column, [])


def test_a_schema_resolver_error_points_at_the_reference(config, tmp_path):
    """An error from parsing the schema is placed at the reference to it."""
    source = "# note\n# yaml-language-server: $schema=s.yaml\na: 1\n"
    options = {"schema": "auto", "schema_resolver": lambda ref: yamlrocks.loads("[1")}
    message = "unclosed flow collection at end of input at line 1, column 3"

    exc = config({"main.yaml": source}, **options)
    assert type(exc) is ex.YAMLRocksParseError
    assert _location(exc, tmp_path) == ("main.yaml", 2, 33, [])
    assert exc.message == message

    with pytest.raises(ex.YAMLRocksParseError) as info:
        yamlrocks.loads(source, **options)
    assert str(info.value) == f"{message} at line 2, column 33"


def test_a_schema_resolver_error_that_names_a_file_keeps_it(config, tmp_path):
    """A schema file that does not parse is the file to fix."""
    exc = config(
        {
            "main.yaml": "# yaml-language-server: $schema=s.yaml\na: 1\n",
            "s.yaml": "type: object\nx: 'y\n",
        },
        schema="auto",
        schema_resolver=lambda ref: yamlrocks.load(tmp_path / ref),
    )
    assert _location(exc, tmp_path) == ("s.yaml", 2, 4, [])


WARN = yamlrocks.OPT_DUPLICATE_KEYS_WARN | yamlrocks.OPT_YAML_1_1_WARN


def _warnings(caplog, load, *args, **options):
    """The messages a load logs, warning about duplicate keys and YAML 1.1 syntax."""
    caplog.clear()
    with caplog.at_level("WARNING", logger="yamlrocks"):
        load(*args, **options)
    return [record.message for record in caplog.records]


@each_result
@each_include
def test_a_warning_names_the_included_file(directive, result, caplog, tmp_path):
    """A logged warning names the file its position is in, as an error does."""
    (tmp_path / "main.yaml").write_text(f"k: {directive}\n")
    (tmp_path / "d").mkdir()
    included = tmp_path / "d" / "inc.yaml"
    included.write_text("a: 1\nb: 0777\na: 2\n")

    option = INC | WARN | yamlrocks.OPT_YAML_1_1 | result
    messages = _warnings(caplog, yamlrocks.load, tmp_path / "main.yaml", option=option)
    assert sorted(messages) == [
        "YAML 1.1 syntax '0777' resolves as int in 1.1 but str in 1.2 "
        f'in "{included}", line 2, column 4',
        f"duplicate mapping key 'a' in \"{included}\", line 3, column 1; "
        "keeping the last value",
    ]


@each_result
def test_a_logger_warning_names_its_secrets_file(result, caplog, tmp_path):
    """Of several secrets.yaml files, the one with the wrong `logger` value is named."""
    (tmp_path / "d").mkdir()
    (tmp_path / "main.yaml").write_text("a: !secret one\nb: !include d/inc.yaml\n")
    (tmp_path / "d" / "inc.yaml").write_text("c: !secret two\n")
    (tmp_path / "secrets.yaml").write_text("logger: debug\none: 1\n")
    secrets = tmp_path / "d" / "secrets.yaml"
    secrets.write_text("two: 2\nlogger: hunter2\n")

    option = INC | yamlrocks.OPT_SECRETS | result
    messages = _warnings(caplog, yamlrocks.load, tmp_path / "main.yaml", option=option)
    assert messages == [
        "secrets.yaml: 'logger: debug' expected, but a different value was found "
        f'in "{secrets}", line 2, column 9'
    ]


@each_result
@pytest.mark.parametrize("extra", [0, INC], ids=["plain", "with includes"])
def test_a_warning_names_the_main_file(extra, result, caplog, tmp_path):
    """`load()` and `load_all()` name the file they read, and a string has no name."""
    path = tmp_path / "main.yaml"
    path.write_text("a: 1\na: 2\n")
    option = WARN | result
    named = [
        f"duplicate mapping key 'a' in \"{path}\", line 2, column 1; "
        "keeping the last value"
    ]
    unnamed = ["duplicate mapping key 'a' at line 2, column 1; keeping the last value"]

    assert _warnings(caplog, yamlrocks.load, path, option=option | extra) == named
    base = {"include_dir": tmp_path} if extra else {}
    text = path.read_text()
    assert _warnings(caplog, yamlrocks.loads, text, option=option | extra, **base) == (
        unnamed
    )

    assert _warnings(caplog, yamlrocks.load_all, path, option=option) == named
    assert _warnings(caplog, yamlrocks.load_all, os.fsencode(path), option=option) == (
        named
    )
    with path.open("rb") as stream:
        assert _warnings(caplog, yamlrocks.load_all, stream, option=option) == unnamed
    assert _warnings(caplog, yamlrocks.loads_all, text, option=option) == unnamed


def test_load_all_names_the_file_in_str(tmp_path):
    """`load_all` names the file too, which the core never sees."""
    path = tmp_path / "stream.yaml"
    path.write_text("a: 1\n---\nb: 'x\n")
    with pytest.raises(ex.YAMLRocksParseError) as info:
        yamlrocks.load_all(path)
    assert str(info.value).endswith(f'in "{path}", line 3, column 4')


def test_a_located_error_survives_pickling(config):
    """An error sent between processes keeps its location."""
    exc = config(
        {"main.yaml": "a: !include inc.yaml\n", "inc.yaml": "b: 'x\n"}, option=INC
    )
    copy = pickle.loads(pickle.dumps(exc))
    assert str(copy) == str(exc)
    assert vars(copy) == vars(exc)
