"""How a value assigned over a scalar is written in round-trip mode.

A number, bool, null or date can be spelled in more ways than one (``0x1F`` and
``31``). Assigning the value a scalar already has changes nothing, so the text
in the file stays. Any other value gets the spelling a new value gets, except
that a string over a quoted one keeps the quotes, where they can hold it.

See ``test_directive_assignment`` for the same rule on a ``!secret``, and
``test_block_scalars`` for a string assigned over a block scalar.
"""

from __future__ import annotations

import datetime
import math
import random
from collections.abc import Callable
from typing import Any

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

#: The ways a document can read its scalars.
READINGS = {
    "default": 0,
    "yaml-1.1": yamlrocks.OPT_YAML_1_1,
    "compat": yamlrocks.OPT_PYYAML_COMPAT,
    "timestamps": yamlrocks.OPT_TIMESTAMPS,
}

#: Spellings that no reading writes itself, by the readings where the text is
#: a string and so not covered here.
SPELLINGS = {
    "1.50": (),
    "+1.5": (),
    "1.5E+3": (),
    "1.0e-7": (),
    "0x1F": (),
    "-0": (),
    "+1": (),
    "0o17": ("yaml-1.1", "compat"),
    "010": ("default", "timestamps"),
    "0b101": ("default", "timestamps"),
    "1_000": ("default", "timestamps"),
    "1:30": ("default", "timestamps"),
    "+12345678901234567890123": (),
    "0x1FFFFFFFFFFFFFFFFFFFF": (),
    ".NaN": (),
    "-.INF": (),
    "True": (),
    "FALSE": (),
    "yes": ("default", "timestamps"),
    "Off": ("default", "timestamps"),
    "~": (),
    "null": (),
    "NULL": (),
    "2001-1-2 3:04:05 Z": ("default", "yaml-1.1"),
    "2001-12-14t21:59:43.10-05:00": ("default", "yaml-1.1"),
    "2001-12-14 21:59:43.10": ("default", "yaml-1.1"),
}

KEPT = [
    pytest.param(text, option, id=f"{name}-{text}")
    for text, strings in SPELLINGS.items()
    for name, option in READINGS.items()
    if name not in strings
]


def load(source: str, option: int = 0) -> Any:
    """`source` as a round-trip document."""
    return yamlrocks.loads(source, option=RT | option)


def same(one: Any, other: Any) -> bool:
    """Whether two scalars are one value: of one type, and spelled the same."""
    return type(one) is type(other) and repr(one) == repr(other)


# -- The value the scalar already has ------------------------------------------


def assign_item(doc: Any) -> None:
    """Assign a mapping value to itself."""
    doc["map"]["x"] = doc["map"]["x"]


def assign_list_item(doc: Any) -> None:
    """Assign a list item to itself, by a negative index."""
    doc["list"][-1] = doc["list"][-1]


def assign_in_flow(doc: Any) -> None:
    """Assign the values inside flow collections to themselves."""
    doc["flow"][0] = doc["flow"][0]
    doc["flow"][1]["x"] = doc["flow"][1]["x"]


def assign_node_value(doc: Any) -> None:
    """Assign through the node cursor."""
    node = doc.node["map"]["x"]
    node.value = node.value


@pytest.mark.parametrize(("text", "option"), KEPT)
@pytest.mark.parametrize(
    "assign", [assign_item, assign_list_item, assign_in_flow, assign_node_value]
)
def test_assigning_a_scalar_its_own_value_changes_nothing(
    assign: Callable[[Any], None], text: str, option: int
) -> None:
    """The document stays as it was, whichever way the value goes in."""
    source = (
        f"map:\n  x:   {text}  # note\n"
        f"list:\n- a\n- {text}\n"
        f"flow: [ {text}, {{x: {text}}} ]\n"
    )
    doc = load(source, option)

    assign(doc)

    assert doc.to_yaml() == source.encode()


@pytest.mark.parametrize(("text", "option"), KEPT)
def test_a_whole_collection_keeps_the_spelling_of_equal_values(
    text: str, option: int
) -> None:
    """Assigning `to_dict()` with one leaf changed keeps the text of the others."""
    doc = load(f"m:\n  x: {text}\n  port: 1\n  l:\n  - {text}\n  - 2\n", option)
    data = doc["m"].to_dict()
    data["port"] = 5

    doc["m"] = data

    expected = f"m:\n  x: {text}\n  port: 5\n  l:\n  - {text}\n  - 2\n"
    assert reemit.emit_both_ways(doc) == expected.encode()


def test_a_whole_flow_collection_keeps_the_spelling_inside_it() -> None:
    """Items of a flow list assigned as a whole are matched by index."""
    doc = load("m: [0x1F, {x: 1.50}, ~]\nz: 1\n")
    doc["m"] = doc["m"].to_dict()

    text = doc.to_yaml().decode()
    assert "0x1F" in text
    assert "1.50" in text
    assert "~" in text


def test_a_spelling_stays_with_its_place_in_a_collection() -> None:
    """Under another key or index, a value is written as any new one."""
    doc = load("l:\n- 0x1F\n- 0x20\nm:\n  a: 1.50\n")
    doc["l"] = [0, *doc["l"].to_dict()]
    doc["m"] = {"b": 1.5}

    assert doc.to_yaml() == b"l:\n- 0\n- 31\n- 32\nm:\n  b: 1.5\n"


def test_keys_of_different_types_do_not_share_a_spelling() -> None:
    """`1`, `1.0` and `true` are three keys, also inside an assigned mapping."""
    doc = load("m:\n  1: 0x1F\n")
    doc["m"] = {True: 31}
    assert doc.to_yaml() == b"m:\n  true: 31\n"


def test_a_scalar_document_keeps_its_spelling() -> None:
    """The root of a document, alone or in a stream, is covered as well."""
    doc = load("0x1F\n")
    doc.node.value = 31
    assert doc.to_yaml() == b"0x1F\n"

    stream = load("0x1F\n---\n1.50\n")
    stream[1] = 1.5
    assert stream.to_yaml() == b"0x1F\n---\n1.50\n"


def test_an_anchor_and_its_aliases_stay() -> None:
    """An anchored number assigned its own value is still what its alias reads."""
    source = "a: &n 0x1F\nb: *n\n"
    doc = load(source)
    doc["a"] = 31
    assert doc.to_yaml() == source.encode()


@pytest.mark.parametrize(
    ("source", "value"),
    [
        ("a: !!float 1\n", 1.0),
        ('a: !!int "0x1F"\n', 31),
        ("a: !!null ~\n", None),
        ("a: !!float -NaN\n", math.nan),
    ],
)
def test_a_core_tag_counts_in_what_the_old_text_reads_as(
    source: str, value: Any
) -> None:
    """The text is compared under the tag it has, which stays with it."""
    doc = load(source)
    doc["a"] = value
    assert doc.to_yaml() == source.encode()


def test_a_collection_drops_the_tag_and_so_the_text_that_needs_it() -> None:
    """Without its `!!float`, `1` would read back as an integer."""
    doc = load("m:\n  a: !!float 1\n")
    doc["m"] = {"a": 1.0}
    assert doc.to_yaml() == b"m:\n  a: 1.0\n"


def test_a_collection_keeps_no_text_that_was_another_value_under_its_tag() -> None:
    """`!!str 0x1F` is a string, so the integer 31 does not take its text."""
    doc = load("m:\n  a: !!str 0x1F\n")
    doc["m"] = {"a": 31}
    assert doc.to_yaml() == b"m:\n  a: 31\n"


# -- Any other value ------------------------------------------------------------


@pytest.mark.parametrize(
    ("text", "value", "written"),
    [
        ("0x1F", 32, "32"),
        ("1.50", 1.25, "1.25"),
        ("0x1", 1.0, "1.0"),
        ("0x1", True, "true"),
        ("+1.0", 1, "1"),
        ("True", 1, "1"),
        ("0.00", -0.0, "-0.0"),
        ("-0.00", 0.0, "0.0"),
        ("0x1F", "31", '"31"'),
        ("0x1F", "0x1F", '"0x1F"'),
        ("~", False, "false"),
        ('"0x1F"', 31, "31"),
        ("'~'", None, ""),
    ],
)
def test_another_value_gets_the_normal_spelling(
    text: str, value: Any, written: str
) -> None:
    """Equal in Python is not enough: the type and the sign have to match too."""
    doc = load(f"a: {text}\n")
    doc["a"] = value

    assert doc.to_yaml() == f"a: {written}".rstrip().encode() + b"\n"
    assert same(doc["a"], value)


def test_the_same_moment_in_another_zone_is_another_value() -> None:
    """Two datetimes Python calls equal are written with their own offset."""
    doc = load("a: 2001-1-2 3:04:05 Z\n", yamlrocks.OPT_TIMESTAMPS)
    zone = datetime.timezone(datetime.timedelta(hours=1))
    doc["a"] = datetime.datetime(2001, 1, 2, 4, 4, 5, tzinfo=zone)
    assert doc.to_yaml() == b"a: 2001-01-02T04:04:05+01:00\n"


def test_an_empty_value_follows_the_null_style() -> None:
    """An empty value has no text to keep, while a `~` does."""
    doc = load("a:\nb: ~\nc: 1\n", yamlrocks.OPT_NULL_AS_KEYWORD)
    doc["a"] = doc["b"] = doc["c"] = None
    assert doc.to_yaml() == b"a: null\nb: ~\nc: null\n"


@pytest.mark.parametrize("whole", [False, True])
def test_a_style_the_caller_chose_wins(whole: bool) -> None:
    """A `YAMLRocksScalar` with a style is written as it says."""
    scalar = yamlrocks.YAMLRocksScalar("31", style="plain")
    doc = load("m:\n  a: 0x1F\n")
    if whole:
        doc["m"] = {"a": scalar}
    else:
        doc["m"]["a"] = scalar
    assert doc.to_yaml() == b"m:\n  a: 31\n"


# -- A string over a quoted one -------------------------------------------------


@pytest.mark.parametrize("option", READINGS.values(), ids=list(READINGS))
@pytest.mark.parametrize(
    ("old", "value", "new"),
    [
        ('"x"', "z", '"z"'),
        ("'y'", "z", "'z'"),
        ('"x"', "", '""'),
        ("'y'", "", "''"),
        ('"x"', "true", '"true"'),
        ("'y'", "12", "'12'"),
        ('"x"', "it's", '"it\'s"'),
        ("'y'", "it's", "'it''s'"),
        ("'y'", 'say "hi"', "'say \"hi\"'"),
        ('"x"', "2001-01-02", '"2001-01-02"'),
        ("'y'", "<<", "'<<'"),
        pytest.param('"x"', "\x07", '"\\x07"', id="control-in-double"),
        pytest.param("'y'", "\x07", '"\\x07"', id="control-in-single"),
        pytest.param("'y'", "\u2028", '"\\L"', id="separator-in-single"),
    ],
)
@pytest.mark.parametrize("whole", [False, True], ids=["entry", "whole"])
def test_a_string_over_a_quoted_one_keeps_the_quotes(
    old: str, value: str, new: str, option: int, whole: bool
) -> None:
    """The quote character stays, unless it cannot hold the new text."""
    source = f"m:\n  a: {old}\n  l:\n  - {old}\n"
    doc = load(source, option)
    if whole:
        doc["m"] = {"a": value, "l": [value]}
    else:
        doc["m"]["a"] = value
        doc.node["m"]["l"][0].value = value

    assert reemit.emit_both_ways(doc) == source.replace(old, new).encode()


def test_quotes_stay_inside_a_flow_collection() -> None:
    """In a flow collection a quoted item is replaced by one in the same quotes."""
    doc = load("a: ['x', \"y\", {k: 'v'}, w]\n")
    doc["a"][0] = "1"
    doc["a"][1] = "2"
    doc["a"][2]["k"] = "a, b"
    doc["a"][3] = "a, b"
    assert doc.to_yaml() == b"a: ['1', \"2\", {k: 'a, b'}, \"a, b\"]\n"


def test_quotes_stay_in_a_document_of_a_stream() -> None:
    """A document that is one quoted string keeps its quotes."""
    doc = load("'x'\n---\n\"y\"\n")
    doc[0] = doc[1] = "z"
    assert doc.to_yaml() == b"'z'\n---\n\"z\"\n"


def test_the_quotes_there_win_over_the_quote_preference() -> None:
    """`OPT_SINGLE_QUOTES` is for strings that have no quotes to keep."""
    doc = load('a: "x"\nb: x\n', yamlrocks.OPT_SINGLE_QUOTES)
    doc["a"] = doc["b"] = "1"
    assert doc.to_yaml() == b"a: \"1\"\nb: '1'\n"


@pytest.mark.parametrize(
    ("old", "new"),
    [
        ('"Welcome"', "|\n  Hi\n  there"),
        ("'Welcome'", "|\n  Hi\n  there"),
        ('"one\\ntwo"', '"Hi\\nthere\\n"'),
        ("'one\n\n  two'", "|\n  Hi\n  there"),
    ],
)
@pytest.mark.parametrize("whole", [False, True], ids=["entry", "whole"])
def test_a_text_over_more_lines_is_a_block_unless_its_break_was_escaped(
    old: str, new: str, whole: bool
) -> None:
    """Double quotes that held a line break before hold the new one as well."""
    doc = load(f"motd: {old}\nz: 1\n")
    if whole:
        doc.node.value = {"motd": "Hi\nthere\n", "z": 1}
    else:
        doc["motd"] = "Hi\nthere\n"
    assert doc.to_yaml() == f"motd: {new}\nz: 1\n".encode()


@pytest.mark.parametrize(
    "text", ['"\\x41\\u00e9"', '"a\\\n   b"', "'a\n\n  b'", '!t "x"', "!!str '5'"]
)
def test_an_equal_string_keeps_its_escapes_and_lines(text: str) -> None:
    """A quoted string assigned its own value is not written again at all."""
    source = f"a: {text}  # note\nz: 1\n"
    doc = load(source)
    doc["a"] = doc["a"]
    assert doc.to_yaml() == source.encode()


@pytest.mark.parametrize(
    "text",
    [
        '"\\x41\\u00e9"',
        '"a\\\n     b"',
        "'a\n\n    b'",
        '"\u00e9\\t"',
        "'it''s'",
        '"a\tb"',
    ],
)
@pytest.mark.parametrize("newline", ["\n", "\r\n"], ids=["lf", "crlf"])
def test_an_equal_string_in_an_assigned_collection_keeps_its_escapes_and_lines(
    text: str, newline: str
) -> None:
    """Also where the mapping or list around it is written again."""
    source = f"m:\n  a: {text}\n  l:\n  - {text}\n  n: 1\n".replace("\n", newline)
    doc = load(source)
    changed = {**doc["m"].to_dict(), "n": 2}
    expected = source.replace("n: 1", "n: 2").encode()

    doc["m"] = changed
    assert doc.to_yaml() == expected

    # The text is still there for the next assignment.
    doc["m"] = changed
    assert doc.to_yaml() == expected


@pytest.mark.parametrize("text", ['"a\nb"', "'a\nb'"])
def test_a_line_break_that_folds_into_one_space_stays(text: str) -> None:
    """The text is as long as the value then, but it is not the same."""
    doc = load(f"[{text}, 1]\n")
    doc.node.value = yamlrocks.YAMLRocksSequence(["a b", 2], flow=True)
    assert doc.to_yaml() == f"[{text}, 2]\n".encode()


def test_an_equal_string_keeps_its_escapes_in_every_file(tmp_path: Any) -> None:
    """The text comes from the file or the document of the stream it is in."""
    (tmp_path / "part.yaml").write_text('m: ["\\x42", 1]\n')
    main = tmp_path / "main.yaml"
    main.write_text('m: ["\\x41", 1]\npart: !include part.yaml\n')
    doc = yamlrocks.load(main, option=RT | yamlrocks.OPT_INCLUDES)
    doc["m"] = ["A", 2]
    doc["part"]["m"] = ["B", 2]
    doc.save()
    assert main.read_text() == 'm:\n- "\\x41"\n- 2\npart: !include part.yaml\n'
    assert (tmp_path / "part.yaml").read_text() == 'm:\n- "\\x42"\n- 2\n'

    _, second = yamlrocks.loads_all(b'a: 1\n---\nm: ["\\x41"]\n', option=RT)
    second["m"] = ["A", 2]
    assert b'\nm:\n- "\\x41"\n- 2\n' in second.to_yaml()


def test_a_string_that_was_edited_has_no_escapes_to_keep() -> None:
    """The text in the file is not that of a value or a style set since."""
    doc = load('m:\n  a: "\\x41"\n  b: "\\x41"\n')
    doc["m"]["a"] = "B"
    doc.node["m"]["b"].style = "single"
    doc["m"] = {"a": "B", "b": "A"}
    assert doc.to_yaml() == b"m:\n  a: \"B\"\n  b: 'A'\n"

    doc = load('m:\n  a: "\\x41"\n')
    doc["m"] = {"a": "A"}
    doc["m"]["a"] = "C"
    assert doc.to_yaml() == b'm:\n  a: "C"\n'


@pytest.mark.parametrize(
    ("source", "value", "expected"),
    [
        ("a: x\n", "z", "a: z\n"),
        ("a: x\n", "1", 'a: "1"\n'),
        ('a: "1"\n', 1, "a: 1\n"),
        ("a: 'x'\n", True, "a: true\n"),
        ("a: 'x'\n", None, "a:\n"),
        ("a: 'x'\n", yamlrocks.YAMLRocksScalar("z"), "a: 'z'\n"),
        ("a: 'x'\n", yamlrocks.YAMLRocksScalar("z", style="plain"), "a: z\n"),
        ("a: 'x'\n", yamlrocks.YAMLRocksScalar("x", style="double"), 'a: "x"\n'),
    ],
)
def test_only_a_string_that_picks_no_style_takes_the_quotes(
    source: str, value: Any, expected: str
) -> None:
    """A plain scalar has no quotes to give, and a number or a set style takes none."""
    doc = load(source)
    doc["a"] = value
    assert doc.to_yaml() == expected.encode()

    # Inside a mapping assigned as a whole it goes the same way.
    doc = load(source)
    doc.node.value = {"a": value}
    assert doc.to_yaml() == expected.encode()


def test_a_style_set_after_the_assignment_wins() -> None:
    """`node.style` changes the quotes an assignment kept."""
    doc = load("a: 'x'\n")
    doc["a"] = "z"
    doc.node["a"].style = "auto"
    assert doc.to_yaml() == b"a: z\n"


# -- Files that read another way ------------------------------------------------


def test_an_upgraded_document_keeps_the_upgraded_spelling() -> None:
    """After an upgrade to 1.2, the text compared is the upgraded one."""
    doc = load("a: 010\nb: yes\nc: 0x1F\n", yamlrocks.OPT_UPGRADE_1_1)
    before = doc.to_yaml()
    for key in "abc":
        doc[key] = doc[key]
    assert doc.to_yaml() == before


def test_an_included_file_keeps_only_what_it_reads_the_same(tmp_path: Any) -> None:
    """`010` is 8 to a 1.1 document, and no 8 to the 1.2 file it is written in."""
    (tmp_path / "part.yaml").write_text("%YAML 1.2\n---\na: 010\nb: 0x1F\n")
    main = tmp_path / "main.yaml"
    main.write_text("part: !include part.yaml\n")
    doc = yamlrocks.load(
        main, option=RT | yamlrocks.OPT_YAML_1_1 | yamlrocks.OPT_INCLUDES
    )
    assert doc["part"]["a"] == 8

    doc["part"]["a"] = 8
    doc["part"]["b"] = 31
    doc.save()

    assert (tmp_path / "part.yaml").read_text() == "%YAML 1.2\n---\na: 8\nb: 0x1F\n"


# -- Every old text by every new value ------------------------------------------

OLD_TEXTS = [
    *SPELLINGS,
    *("1", "1.0", "true", "0", "0.0", "-0.0", "31", "x", "a b", "2001-01-02", ""),
    *('"1"', "'1'", '"x"', "'x'", "'it''s'", '"a\\tb"', "'~'", '"2001-01-02"', '""'),
]

NEW_VALUES: list[Any] = [
    *(None, True, False, 0, 1, 31, 8, -7, 10**22, 0x1FFFFFFFFFFFFFFFFFFFF),
    *(0.0, -0.0, 1.0, 1.5, 1e-7, math.inf, -math.inf, math.nan),
    *("", "x", "1", "31", "true", "yes", "~", "null", "it's", 'say "hi"', "a: b"),
    *("a, b", "[x]", "#x", " x ", "x #y", "a\tb", "a\\b", "2001-01-02", "1:30"),
    *("a\nb", "a\nb\n", "\n", "a\rb", "\x07", "\x85", "\u2028", "\u00e9", "<<", "="),
]

DATES: list[Any] = [
    datetime.date(2001, 1, 2),
    datetime.datetime(2001, 12, 14, 21, 59, 43, 100000),
]

#: Where the scalar is written, and the path to it.
PLACES: dict[str, tuple[Any, ...]] = {
    "k: {}\nz: 1\n": ("k",),
    "- 0\n- {} # note\n": (1,),
    "k: [{}, 2]\n": ("k", 0),
    "k: {{a: {}, b: 2}}\n": ("k", "a"),
    "k:\n  a: {}\n  b: 1\n": ("k", "a"),
}


@pytest.mark.parametrize(("name", "option"), READINGS.items(), ids=list(READINGS))
def test_every_assigned_value_reads_back(name: str, option: int) -> None:
    """Whatever it replaces and however it goes in, the value reads back as itself.

    The text of the old value stays when it reads as the new one, and is quoted
    or no string. A string on one line keeps the quotes that can hold it.
    """
    generator = random.Random(name)
    reads_dates = bool(
        option & (yamlrocks.OPT_TIMESTAMPS | yamlrocks.OPT_PYYAML_COMPAT)
    )
    values = NEW_VALUES + DATES if reads_dates else NEW_VALUES
    cases = [(text, value) for text in OLD_TEXTS for value in values]

    for text, value in cases:
        # An empty value cannot be an item of a flow list.
        places = [place for place in PLACES.items() if text or "[" not in place[0]]
        template, path = generator.choice(places)
        whole = generator.random() < 0.3
        source = template.format(text)
        doc = load(source, option)
        *parents, last = path
        container = doc
        for key in parents:
            container = container[key]
        old = container[last]

        if whole and parents:
            data = container.to_dict()
            data[last] = value
            doc[parents[0]] = data
        else:
            container[last] = value

        case = (name, source, value, whole)
        written = reemit.emit_both_ways(doc)
        for emitted in (doc, load(written.decode(), option)):
            node = emitted.node
            for key in path:
                node = node[key]
            assert same(node.value, value), (case, written)

        quoted = text[:1] in ("'", '"')
        if text and (quoted or not isinstance(value, str)) and same(old, value):
            assert text.encode() in written, (case, written)
        if quoted and isinstance(value, str) and value.isprintable():
            style = "single" if text[0] == "'" else "double"
            assert node.style == style, (case, written)
