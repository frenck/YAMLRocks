"""The 1024 character limit on implicit mapping keys.

YAML 1.2.2 (sections 7.4.2 and 8.2.2) limits an implicit key to 1024 characters.
Like libyaml, and so PyYAML, the count runs from the key's first character (a
property in front of it included) up to its `:`, in characters rather than
bytes. Every boundary verdict here matches PyYAML's. A longer key stays valid as
an explicit `? key`, and both emitters switch to that form on their own.
"""

from __future__ import annotations

import pytest

import yamlrocks

LIMIT = 1024

MESSAGE = (
    f"an implicit mapping key cannot be longer than {LIMIT} characters "
    "(write a longer key as an explicit '? ' key)"
)

LOAD_PATHS = [
    pytest.param(0, id="fast"),
    pytest.param(yamlrocks.OPT_ROUND_TRIP, id="round-trip"),
    pytest.param(yamlrocks.OPT_ANNOTATED, id="annotated"),
]


def keyed(length: int) -> dict[str, tuple[str, int, int]]:
    """Documents whose implicit key spans `length` characters up to its `:`.

    Each maps to the document and the 1-based line and column where its key
    starts, which is where an overlong key is reported.
    """
    return {
        "plain": (f"{'k' * length}: v\n", 1, 1),
        "plain-space-before-colon": (f"{'k' * (length - 1)} : v\n", 1, 1),
        "plain-spaces-before-colon": (f"{'k' * (length - 2)}  : v\n", 1, 1),
        "single-quoted": (f"'{'k' * (length - 2)}': v\n", 1, 1),
        "double-quoted": (f'"{"k" * (length - 2)}": v\n', 1, 1),
        "flow-sequence": (f"[{'k' * (length - 2)}]: v\n", 1, 1),
        "flow-mapping": (f"{{{'k' * (length - 5)}: v}}: v\n", 1, 1),
        "nested": (f"top:\n  {'k' * length}: v\n", 2, 3),
        "sequence-entry": (f"- {'k' * length}: v\n", 1, 3),
        "anchor": (f"&a {'k' * (length - 3)}: v\n", 1, 1),
        "tag": (f"!!str {'k' * (length - 6)}: v\n", 1, 1),
        "anchor-flow-sequence": (f"&a [{'k' * (length - 5)}]: v\n", 1, 1),
        "multibyte": (f"{'é' * length}: v\n", 1, 1),
        "in-flow-mapping": (f"{{{'k' * length}: v}}\n", 1, 2),
        "in-flow-sequence": (f"[{'k' * length}: v]\n", 1, 2),
        "quoted-in-flow-mapping": (f'{{"{"k" * (length - 2)}": v}}\n', 1, 2),
        "anchor-in-flow-mapping": (f"{{&a {'k' * (length - 3)}: v}}\n", 1, 2),
        "collection-in-flow-mapping": (f"{{[{'k' * (length - 2)}]: v}}\n", 1, 2),
        "later-in-flow-mapping": (f"{{a: 1, {'k' * length}: v}}\n", 1, 8),
    }


AT_LIMIT = keyed(LIMIT)
PAST_LIMIT = keyed(LIMIT + 1)


@pytest.mark.parametrize("name", AT_LIMIT)
@pytest.mark.parametrize("option", LOAD_PATHS)
def test_key_of_1024_characters_loads(name, option):
    """Load an implicit key that is exactly 1024 characters long."""
    src, _, _ = AT_LIMIT[name]
    yamlrocks.loads(src, option=option)


@pytest.mark.parametrize("name", PAST_LIMIT)
@pytest.mark.parametrize("option", LOAD_PATHS)
def test_key_of_1025_characters_is_rejected(name, option):
    """Reject an implicit key of 1025 characters, at its start, on every path."""
    src, line, column = PAST_LIMIT[name]
    with pytest.raises(yamlrocks.YAMLRocksParseError) as error:
        yamlrocks.loads(src, option=option)

    assert str(error.value) == f"{MESSAGE} at line {line}, column {column}"
    assert (error.value.line, error.value.column) == (line, column)


def test_key_too_long_in_an_included_file_is_rejected(tmp_path):
    """Reject an overlong key in a file pulled in by `!include`, at that file."""
    src, line, column = PAST_LIMIT["plain"]
    (tmp_path / "included.yaml").write_text(src)
    (tmp_path / "root.yaml").write_text("k: !include included.yaml\n")

    with pytest.raises(yamlrocks.YAMLRocksParseError) as error:
        yamlrocks.load(
            str(tmp_path / "root.yaml"),
            option=yamlrocks.OPT_ANNOTATED | yamlrocks.OPT_INCLUDES,
        )

    assert error.value.file.endswith("included.yaml")
    assert (error.value.line, error.value.column) == (line, column)


def test_long_value_is_not_a_key():
    """Load a long value, or a long flow collection that is no key, as before."""
    long = "v" * 5000
    items = ", ".join(["item"] * 2000)
    assert yamlrocks.loads(f"k: {long}\n") == {"k": long}
    assert yamlrocks.loads(f"k: [{items}]\n") == {"k": ["item"] * 2000}
    assert yamlrocks.loads(f"[{items}]\n") == ["item"] * 2000
    assert yamlrocks.loads(f"{{a: [{items}]}}\n") == {"a": ["item"] * 2000}


@pytest.mark.parametrize(
    ("src", "key"),
    [
        pytest.param(f"? {'k' * 5000}\n: v\n", "k" * 5000, id="block"),
        pytest.param(f"? &a !!str {'k' * 5000}\n: v\n", "k" * 5000, id="properties"),
        pytest.param(f"? [{'k' * 5000}]\n: v\n", ("k" * 5000,), id="flow-sequence"),
        pytest.param(f"{{? {'k' * 5000}: v}}\n", "k" * 5000, id="in-flow-mapping"),
        pytest.param(f"[? {'k' * 5000} : v]\n", None, id="in-flow-sequence"),
        pytest.param(f"{{? [{'k' * 5000}]: v}}\n", ("k" * 5000,), id="nested-in-flow"),
    ],
)
@pytest.mark.parametrize("option", LOAD_PATHS)
def test_explicit_key_has_no_length_limit(src, key, option):
    """Load an explicit `? key` of 5000 characters on every path."""
    data = yamlrocks.loads(src, option=option)

    if option == yamlrocks.OPT_ROUND_TRIP:
        assert data.to_yaml() == src.encode()
    elif key is None:
        assert data == [{"k" * 5000: "v"}]
    else:
        assert data == {key: "v"}


EMIT_KEYS = [
    pytest.param("k" * 1025, id="plain"),
    pytest.param("é" * 1025, id="multibyte"),
    pytest.param("a: b " * 300, id="quoted"),
    pytest.param("line\n" * 300, id="line-breaks"),
    pytest.param("word " * 400, id="foldable"),
    pytest.param(tuple(f"item{i}" for i in range(300)), id="sequence"),
]

EMIT_OPTIONS = [
    pytest.param({}, id="default"),
    pytest.param({"option": yamlrocks.OPT_SORT_KEYS}, id="sort-keys"),
    pytest.param({"option": yamlrocks.OPT_INDENT_4}, id="indent-4"),
    pytest.param({"option": yamlrocks.OPT_FLOW_STYLE}, id="flow-style"),
    pytest.param({"option": yamlrocks.OPT_INDENTLESS_SEQUENCES}, id="indentless"),
    pytest.param({"option": yamlrocks.OPT_SINGLE_QUOTES}, id="single-quotes"),
    pytest.param({"width": 20}, id="width"),
]


@pytest.mark.parametrize("key", EMIT_KEYS)
@pytest.mark.parametrize("kwargs", EMIT_OPTIONS)
@pytest.mark.parametrize(
    "shape",
    [
        pytest.param(lambda key: {key: 1}, id="only-key"),
        pytest.param(lambda key: {"a": 1, key: {"b": [1, 2]}}, id="later-key"),
        pytest.param(lambda key: [{key: None, "z": 2}], id="in-sequence"),
        pytest.param(lambda key: {"outer": {key: "x"}}, id="nested"),
    ],
)
def test_long_key_dumps_and_loads_back(key, kwargs, shape):
    """Dump a key too long to be implicit in a form that loads back, with or without `represent`."""
    data = shape(key)
    out = yamlrocks.dumps(data, **kwargs)

    assert yamlrocks.loads(out) == data
    assert yamlrocks.dumps(data, represent=lambda _: None, **kwargs) == out
    assert yamlrocks.loads(out, option=yamlrocks.OPT_ROUND_TRIP).to_yaml() == out


@pytest.mark.parametrize(
    ("data", "expected"),
    [
        pytest.param({"k" * 1024: 1}, b"k" * 1024 + b": 1\n", id="block-at-limit"),
        pytest.param(
            {"k" * 1025: 1}, b"? " + b"k" * 1025 + b"\n: 1\n", id="block-past-limit"
        ),
        pytest.param(
            [{"k" * 1025: 1, "z": 2}],
            b"- ? " + b"k" * 1025 + b"\n  : 1\n  z: 2\n",
            id="after-dash",
        ),
    ],
)
def test_long_key_uses_the_explicit_form(data, expected):
    """Write a key past 1024 characters as `? key`, and one at the limit inline."""
    assert yamlrocks.dumps(data) == expected


def test_long_key_in_a_flow_mapping_uses_the_explicit_form():
    """Write a flow mapping key past 1024 characters as `{? key: value}`."""
    key = "k" * 1025
    out = yamlrocks.dumps({"m": {key: 1}}, option=yamlrocks.OPT_FLOW_STYLE)

    assert out == b"{m: {? " + key.encode() + b": 1}}\n"
    assert yamlrocks.loads(out) == {"m": {key: 1}}


def test_long_key_added_to_a_round_trip_document_loads_back():
    """Re-emit a long key added to a loaded document in the explicit form."""
    key = "k" * 2000
    doc = yamlrocks.loads(b"a: 1  # note\nm: {b: 2}\n", option=yamlrocks.OPT_ROUND_TRIP)
    doc[key] = 3
    doc["m"][key] = 4

    out = doc.to_yaml()

    assert out.startswith(b"a: 1  # note\nm: {b: 2, ? " + key.encode() + b": 4}\n")
    assert out.endswith(b"? " + key.encode() + b"\n: 3\n")
    assert yamlrocks.loads(out) == {"a": 1, "m": {"b": 2, key: 4}, key: 3}


def test_unmodified_document_with_long_explicit_key_reemits_byte_for_byte():
    """Re-emit an explicit long key as it was written."""
    src = f"a: 1\n? {'k' * 3000}  # long\n: v\nb: [x, {{? {'k' * 3000}: y}}]\n".encode()
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_yaml() == src
