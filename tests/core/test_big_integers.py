"""Integers too large for 64 bits, in every radix and on every load path.

A big integer keeps the radix it was written in until Python builds the
``int``: Python reads hex, octal and binary in linear time and at any length,
while decimal text costs quadratic time and is capped by
``sys.get_int_max_str_digits()``. These tests pin both halves: a long hex
literal is an ``int`` everywhere, and an over-long decimal one is refused the
way PyYAML refuses it, never turned into a ``str``.
"""

from __future__ import annotations

import sys
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import pytest
import yaml

import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP
YAML_1_1 = yamlrocks.OPT_YAML_1_1


def fast(text: str, option: int = 0) -> Any:
    """Load through the fast path."""
    return yamlrocks.loads(text, option=option)


def round_trip_to_dict(text: str, option: int = 0) -> Any:
    """Load for round-trip and convert the whole document."""
    return yamlrocks.loads(text, option=option | RT).to_dict()


def round_trip_read(text: str, option: int = 0) -> Any:
    """Load for round-trip and read the one value by its key."""
    document = yamlrocks.loads(text, option=option | RT)
    return {"a": document["a"]}


def annotated(text: str, option: int = 0) -> Any:
    """Load with source annotations, numbers included."""
    return yamlrocks.loads(
        text, option=option | yamlrocks.OPT_ANNOTATED | yamlrocks.OPT_ANNOTATE_NUMBERS
    )


LOADERS = [
    pytest.param(fast, id="fast"),
    pytest.param(round_trip_to_dict, id="round-trip-to_dict"),
    pytest.param(round_trip_read, id="round-trip-read"),
    pytest.param(annotated, id="annotated"),
]


@pytest.fixture
def small_int_digit_limit() -> Iterator[None]:
    """Pin Python's decimal digit limit to its default for the test."""
    previous = sys.get_int_max_str_digits()
    sys.set_int_max_str_digits(4300)
    yield
    sys.set_int_max_str_digits(previous)


@pytest.mark.parametrize("loader", LOADERS)
@pytest.mark.parametrize("digits", [4000, 40000])
def test_a_long_hex_integer_loads_as_its_int(
    loader: Callable[[str], Any], digits: int
) -> None:
    """A hex literal of thousands of digits is the right `int` on every load path."""
    value = loader("a: 0x" + "f" * digits + "\n")["a"]
    assert isinstance(value, int)
    assert value == 16**digits - 1


@pytest.mark.parametrize("loader", LOADERS)
@pytest.mark.parametrize(
    ("text", "option", "expected"),
    [
        ("0o" + "7" * 3000, 0, 8**3000 - 1),
        ("-0x" + "f" * 4000, 0, -(16**4000 - 1)),
        ("+0x" + "f" * 4000, 0, 16**4000 - 1),
        ("0b" + "1" * 20000, YAML_1_1, 2**20000 - 1),
        ("0" + "7" * 3000, YAML_1_1, 8**3000 - 1),
        ("-0" + "7" * 3000, YAML_1_1, -(8**3000 - 1)),
        ("0x" + "_".join(["ffff"] * 1000), YAML_1_1, 16**4000 - 1),
        ("+0b1_" + "0" * 100, YAML_1_1, 2**100),
    ],
    ids=[
        "octal",
        "negative-hex",
        "plus-hex",
        "1.1-binary",
        "1.1-c-style-octal",
        "1.1-negative-c-style-octal",
        "1.1-underscored-hex",
        "1.1-plus-underscored-binary",
    ],
)
def test_every_radix_and_sign_loads_as_its_int(
    loader: Callable[[str, int], Any], text: str, option: int, expected: int
) -> None:
    """Octal, binary, C-style octal, signs and separators all load as the right `int`."""
    value = loader(f"a: {text}\n", option)["a"]
    assert isinstance(value, int)
    assert value == expected


def test_a_long_hex_integer_matches_pyyaml() -> None:
    """The fast path and PyYAML agree on a hex literal past Python's decimal limit."""
    text = "a: 0x" + "f" * 4000 + "\n"
    assert yamlrocks.loads(text, option=YAML_1_1) == yaml.safe_load(text)


def test_a_long_hex_integer_loads_through_an_include(tmp_path: Path) -> None:
    """A long hex literal in an included file is the right `int` too."""
    (tmp_path / "sub.yaml").write_text("0x" + "f" * 40000 + "\n")
    source = "a: !include sub.yaml\n"

    value = yamlrocks.loads(
        source, option=yamlrocks.OPT_INCLUDES, include_dir=str(tmp_path)
    )["a"]
    assert value == 16**40000 - 1

    document = yamlrocks.loads(
        source, option=RT | yamlrocks.OPT_INCLUDES, include_dir=str(tmp_path)
    )
    assert document["a"] == 16**40000 - 1


@pytest.mark.usefixtures("small_int_digit_limit")
@pytest.mark.parametrize("loader", LOADERS)
def test_a_decimal_past_the_digit_limit_raises_like_pyyaml(
    loader: Callable[[str], Any],
) -> None:
    """A decimal literal past `sys.get_int_max_str_digits()` raises PyYAML's `ValueError`, not a `str`."""
    text = "a: " + "9" * 5000 + "\n"
    with pytest.raises(ValueError, match="Exceeds the limit") as pyyaml_error:
        yaml.safe_load(text)
    with pytest.raises(ValueError, match="Exceeds the limit") as error:
        loader(text)
    assert str(error.value) == str(pyyaml_error.value)


@pytest.mark.parametrize("loader", LOADERS)
def test_a_decimal_loads_when_the_digit_limit_is_raised(
    loader: Callable[[str], Any],
) -> None:
    """Raising `sys.get_int_max_str_digits()` lets a long decimal literal load."""
    previous = sys.get_int_max_str_digits()
    sys.set_int_max_str_digits(0)
    try:
        assert loader("a: " + "9" * 5000 + "\n")["a"] == 10**5000 - 1
    finally:
        sys.set_int_max_str_digits(previous)


def test_a_round_trip_document_with_a_long_decimal_still_loads_and_emits() -> None:
    """Round-trip refuses only the read of an over-long decimal; the rest still works."""
    text = "a: " + "9" * 5000 + "\nb: 1\n"
    document = yamlrocks.loads(text, option=RT)
    assert document["b"] == 1
    assert document.to_yaml() == text.encode()


def test_a_big_hex_key_is_found_by_its_int() -> None:
    """A long hex key is found, replaced and deleted by the `int` it reads as."""
    key = 16**4000 - 1
    document = yamlrocks.loads("? 0x" + "f" * 4000 + "\n: a\nb: c\n", option=RT)
    assert key in document
    assert document[key] == "a"

    document[key] = "z"
    assert document.to_dict() == {key: "z", "b": "c"}

    del document[key]
    assert document.to_dict() == {"b": "c"}


@pytest.mark.parametrize(
    "option",
    [0, RT, yamlrocks.OPT_ANNOTATED],
    ids=["fast", "round-trip", "annotated"],
)
def test_one_big_integer_in_decimal_and_hex_is_one_duplicate_key(option: int) -> None:
    """The same big integer written in decimal and in hex is one key, so it repeats."""
    value = 16**1000 - 1
    text = f"? {value}\n: a\n? {hex(value)}\n: b\n"
    with pytest.raises(yamlrocks.YAMLRocksDuplicateKeyError, match="at line 3"):
        yamlrocks.loads(text, option=option | yamlrocks.OPT_DUPLICATE_KEYS_ERROR)


@pytest.mark.parametrize(
    "option",
    [0, RT, yamlrocks.OPT_ANNOTATED],
    ids=["fast", "round-trip", "annotated"],
)
@pytest.mark.parametrize(
    ("float_key", "int_key"),
    [
        ("9223372036854775808.0", "9223372036854775808"),
        ("-1e20", "-100000000000000000000"),
        ("1e300", str(int(1e300))),
        ("1.8446744073709551616e19", "0x10000000000000000"),
    ],
    ids=["just-past-i64", "negative", "huge", "hex-integer"],
)
def test_a_whole_float_and_the_big_integer_it_equals_repeat(
    option: int, float_key: str, int_key: str
) -> None:
    """A whole float past 64 bits and the big integer it equals are one key, so it repeats."""
    text = f"{float_key}: a\n{int_key}: b\n"
    with pytest.raises(yamlrocks.YAMLRocksDuplicateKeyError, match="at line 2"):
        yamlrocks.loads(text, option=option | yamlrocks.OPT_DUPLICATE_KEYS_ERROR)


def test_a_whole_float_and_the_big_integer_it_equals_warn(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """In warn mode the pair is reported, and loads as the one key a `dict` keeps."""
    text = "9223372036854775808.0: a\n9223372036854775808: b\n"

    with caplog.at_level("WARNING", logger="yamlrocks"):
        loaded = yamlrocks.loads(text, option=yamlrocks.OPT_DUPLICATE_KEYS_WARN)

    # The first spelling of the key stays, so it is still the float.
    [(key, value)] = loaded.items()
    assert (type(key), key, value) == (float, 2**63, "b")
    assert "duplicate mapping key '9223372036854775808' at line 2" in caplog.text


def test_a_merged_big_integer_does_not_override_the_whole_float_it_equals() -> None:
    """A merge sees the float and the big integer as one key, so the explicit one wins."""
    text = "9223372036854775808.0: a\n<<: {9223372036854775808: b}\n"

    assert yamlrocks.loads(text) == {2**63: "a"}


def test_one_big_integer_in_decimal_and_hex_is_one_key() -> None:
    """Without a duplicate check, decimal and hex spellings collapse like a `dict`."""
    value = 16**1000 - 1
    text = f"? {value}\n: a\n? {hex(value)}\n: b\n"
    assert yamlrocks.loads(text) == {value: "b"}

    document = yamlrocks.loads(text, option=RT)
    assert document.to_dict() == {value: "b"}
    assert document[value] == "b"
    assert len(document) == 1


def test_a_big_hex_integer_round_trips_byte_for_byte() -> None:
    """An unmodified document keeps the hex spelling; an edit next to it does too."""
    text = "a: 0x" + "f" * 40000 + "  # hex\nb: 1\n"
    document = yamlrocks.loads(text, option=RT)
    assert document.to_yaml() == text.encode()

    document["b"] = 2
    assert document.to_yaml() == text.replace("b: 1", "b: 2").encode()


@pytest.mark.usefixtures("small_int_digit_limit")
def test_dumps_of_a_loaded_long_hex_integer_reads_back() -> None:
    """`dumps` writes an `int` past Python's decimal limit in hex, which reads back equal."""
    value = yamlrocks.loads("0x" + "f" * 40000)
    assert yamlrocks.dumps(value) == b"0x" + b"f" * 40000 + b"\n"
    assert yamlrocks.loads(yamlrocks.dumps(value)) == value
    assert yamlrocks.loads(yamlrocks.dumps(-value)) == -value


def test_dumps_of_a_big_integer_within_the_limit_stays_decimal() -> None:
    """An `int` Python writes in decimal is still written in decimal."""
    assert yamlrocks.dumps(16**100) == f"{16**100}\n".encode()


@pytest.mark.usefixtures("small_int_digit_limit")
def test_assigning_a_long_integer_to_a_round_trip_document() -> None:
    """Assigning an `int` past Python's decimal limit writes it in hex and reads back."""
    value = 16**40000 - 1
    document = yamlrocks.loads("a: 1\n", option=RT)
    document["a"] = value
    assert document.to_yaml() == b"a: 0x" + b"f" * 40000 + b"\n"
    assert yamlrocks.loads(document.to_yaml(), option=RT)["a"] == value


@pytest.mark.usefixtures("small_int_digit_limit")
def test_to_json_refuses_an_integer_past_the_digit_limit() -> None:
    """JSON has only decimal, so `to_json` refuses an `int` Python will not write out."""
    with pytest.raises(yamlrocks.YAMLRocksEncodeError, match="no JSON form"):
        yamlrocks.to_json({"a": 16**40000})
    assert yamlrocks.to_json({"a": 16**100}) == f'{{"a":{16**100}}}'.encode()


def test_annotated_big_integer_carries_its_position() -> None:
    """An annotated big integer is a `YAMLRocksAnnotatedInt` with its line."""
    value = annotated("x: 1\na: 0x" + "f" * 40 + "\n")["a"]
    assert isinstance(value, yamlrocks.YAMLRocksAnnotatedInt)
    assert value == 16**40 - 1
    assert value.__line__ == 2


@pytest.mark.parametrize(
    ("text", "schema"),
    [
        ("0x10000000000000000", {"const": 2**64}),
        ("18446744073709551616", {"const": 2**64}),
        ("0x10000000000000000", {"enum": [1, 2**64]}),
        ("0o2000000000000000000000", {"const": 2**64}),
        ("-0x8000000000000000", {"const": -(2**63)}),
    ],
)
def test_schema_compares_big_integers_by_value(text: str, schema: dict) -> None:
    """A big integer in any radix equals the same schema `const` or `enum` value."""
    assert yamlrocks.loads(text, schema=schema) == yamlrocks.loads(text)


def test_schema_unique_items_sees_one_value_in_two_radixes() -> None:
    """`uniqueItems` treats the decimal and hex spelling of one big integer as duplicates."""
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match="not unique"):
        yamlrocks.loads(
            "[18446744073709551616, 0x10000000000000000]", schema={"uniqueItems": True}
        )


def test_locate_finds_a_hex_key_by_a_huge_int() -> None:
    """`locate()` finds a key written in hex by an `int` too large for a decimal identity."""
    number = 1 << 20000
    doc = yamlrocks.loads(f"? {number:#x}\n: v\n", option=yamlrocks.OPT_ROUND_TRIP)
    assert doc[number] == "v"
    located = doc.locate([number])
    assert located is not None
    assert located.value == "v"


def test_locate_finds_a_long_decimal_key_by_a_huge_int() -> None:
    """`locate()` finds a decimal key past 4300 digits when the digit limit is raised."""
    number = 10**5000 + 7
    previous = sys.get_int_max_str_digits()
    sys.set_int_max_str_digits(0)
    try:
        doc = yamlrocks.loads(f"? {number}\n: v\n", option=yamlrocks.OPT_ROUND_TRIP)
        assert doc[number] == "v"
        located = doc.locate([number])
    finally:
        sys.set_int_max_str_digits(previous)
    assert located is not None
    assert located.value == "v"


@pytest.mark.parametrize("decimal_first", [True, False])
def test_locate_picks_the_later_of_a_hex_and_a_long_decimal_key(
    decimal_first: bool,
) -> None:
    """`locate()` and `[]` agree on the later key when a hex and a long decimal key are equal."""
    number = 1 << 20000
    previous = sys.get_int_max_str_digits()
    sys.set_int_max_str_digits(0)
    try:
        hex_key = f"? {number:#x}\n: from-hex\n"
        decimal_key = f"? {number}\n: from-decimal\n"
        text = decimal_key + hex_key if decimal_first else hex_key + decimal_key
        doc = yamlrocks.loads(text, option=yamlrocks.OPT_ROUND_TRIP)
        expected = "from-hex" if decimal_first else "from-decimal"
        assert doc[number] == expected
        located = doc.locate([number])
    finally:
        sys.set_int_max_str_digits(previous)
    assert located is not None
    assert located.value == expected
