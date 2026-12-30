"""A flow collection written over several lines keeps those lines on a rebuild."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

LAYOUTS = {
    "an item to a line": "a:\n  [\n    b,\n    c\n  ]\n",
    "a trailing comma": "a:\n  [\n    b,\n    c,\n  ]\n",
    "bracket behind the key": "a: [\n    b,\n    c\n  ]\nd: 1\n",
    "first item behind the bracket": "a: [ b,\n     c,\n     d]\n",
    "items per line": "a: [\n  0xF4, 0xF3,\n  0x0D, 0x00,\n  ]\n",
    "an uneven indentation": "a: [\n      1,\n  2,\n    3 ]\n",
    "a mapping": "a:\n  {\n    b: 1,\n    c: 2\n  }\n",
    "a mapping broken once": "a: {b: 1, c: 2,\n  d: 3}\n",
    "nested as JSON": (
        '{\n  "a": {\n    "b": 1\n  },\n  "c": [\n    1\n  ],\n  "d": []\n}\n'
    ),
    "a value below its key": '{\n  "a":\n    {\n      "b": 1\n    }\n}\n',
    "a break in front of a colon": "{a\n  : 1, b\n  : 2}\n",
    "a break in front of a comma": "[a\n  , b\n  , c]\n",
    "an item of a list": "- [a,\n   b]\n- {c: 1,\n   d: 2}\n",
    "a list below a key": "a:\n  - [b,\n     c]\n  - d\n",
    "a key behind a dash": "- a: [\n      b\n    ]\n  c: 1\n",
    "further below its key": "a:\n      [\n        b\n      ]\nc: 1\n",
    "further below its dash": "-\n     [\n       b\n     ]\n- c\n",
    "at the first column": "[\na,\nb\n]\n",
    "an explicit key": "? [a,\n   b]\n: 1\n",
    "an explicit key in a flow mapping": "{? [a,\n    b] : 1}\n",
    "a pair without braces": "[a:\n   1,\n b: 2]\n",
    "properties": "a: &x [\n    !t b,\n    &y c\n  ]\nd: *y\n",
    "a property alone": "[!t\n  , a, !t\n  ]\n",
    "empty": "a: [\n  ]\nb: {\n\n  }\n",
    "keys without a value": "{\n  a,\n  b:\n}\n",
    "blank lines": "a: [\n\n    b,\n  \n    c\n\n  ]\n",
    "blanks at the ends of the lines": "a: [ \n    b, \t\n    c \n  ]\n",
    "a tab behind the indentation": "a: [\n  \tb,\n  \tc ]\n",
    "a scalar over two lines": 'a: [\n    "b\n     c", d\n    e\n  ]\n',
    "several documents": "[\n  a\n]\n---\nb: [\n  c\n  ]\n",
}


@pytest.mark.parametrize("line_break", ["\n", "\r\n", "\r"], ids=["lf", "crlf", "cr"])
@pytest.mark.parametrize("layout", LAYOUTS.values(), ids=LAYOUTS)
def test_a_rebuild_keeps_the_lines(layout: str, line_break: str) -> None:
    """The tree writes every line of a flow collection as it was loaded."""
    source = layout.replace("\n", line_break).encode()
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_both_ways(doc) == source


LIST = b"a:\n  [\n    b,\n    c,\n    d\n  ]\ne: 1\n"
HANGING = b"a: [b,\n    c,\n    d]\n"
PER_LINE = b"a: [\n    b, c,\n    d, e,\n  ]\n"
NESTED = b"a: [\n    [1,\n     2], [3]\n  ]\n"


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            LIST,
            lambda a: a.__setitem__(1, "x"),
            b"a:\n  [\n    b,\n    x,\n    d\n  ]\ne: 1\n",
            id="set",
        ),
        pytest.param(
            LIST,
            lambda a: a.append("x"),
            b"a:\n  [\n    b,\n    c,\n    d,\n    x\n  ]\ne: 1\n",
            id="append",
        ),
        pytest.param(
            LIST,
            lambda a: a.insert(0, "x"),
            b"a:\n  [\n    x,\n    b,\n    c,\n    d\n  ]\ne: 1\n",
            id="insert-first",
        ),
        pytest.param(
            LIST,
            lambda a: a.insert(2, "x"),
            b"a:\n  [\n    b,\n    c,\n    x,\n    d\n  ]\ne: 1\n",
            id="insert-between",
        ),
        pytest.param(
            LIST,
            lambda a: a.__delitem__(0),
            b"a:\n  [\n    c,\n    d\n  ]\ne: 1\n",
            id="delete-first",
        ),
        pytest.param(
            LIST,
            lambda a: a.__delitem__(1),
            b"a:\n  [\n    b,\n    d\n  ]\ne: 1\n",
            id="delete-middle",
        ),
        pytest.param(
            LIST,
            lambda a: a.__delitem__(2),
            b"a:\n  [\n    b,\n    c\n  ]\ne: 1\n",
            id="delete-last",
        ),
        pytest.param(
            LIST, lambda a: (a.pop(), a.pop(), a.pop()), b"a:\n  []\ne: 1\n", id="clear"
        ),
        pytest.param(
            HANGING,
            lambda a: a.append("x"),
            b"a: [b,\n    c,\n    d,\n    x]\n",
            id="hanging-append",
        ),
        pytest.param(
            HANGING,
            lambda a: a.insert(0, "x"),
            b"a: [x,\n    b,\n    c,\n    d]\n",
            id="hanging-insert-first",
        ),
        pytest.param(
            HANGING,
            lambda a: a.__delitem__(0),
            b"a: [c,\n    d]\n",
            id="hanging-delete-first",
        ),
        pytest.param(
            PER_LINE,
            lambda a: a.append("x"),
            b"a: [\n    b, c,\n    d, e, x,\n  ]\n",
            id="per-line-append",
        ),
        pytest.param(
            PER_LINE,
            lambda a: a.__delitem__(2),
            b"a: [\n    b, c,\n    e,\n  ]\n",
            id="per-line-delete-first-on-its-line",
        ),
        pytest.param(
            b"a: [\n    b\n  ]\n",
            lambda a: a.append("x"),
            b"a: [\n    b,\n    x\n  ]\n",
            id="append-to-one-item",
        ),
        pytest.param(
            b"a: [\n    b, c\n  ]\n",
            lambda a: (a.pop(), a.pop(), a.append("x")),
            b"a: [\n    x\n  ]\n",
            id="only-new-items",
        ),
        pytest.param(
            b"a: [\n  ]\n", lambda a: a.append("x"), b"a: [x]\n", id="append-to-none"
        ),
        pytest.param(
            NESTED,
            lambda a: a.__setitem__(0, {"n": 1}),
            b"a: [\n    {n: 1}, [3]\n  ]\n",
            id="replace-a-nested-list",
        ),
        pytest.param(
            NESTED,
            lambda a: a[0].append(9),
            b"a: [\n    [1,\n     2,\n     9], [3]\n  ]\n",
            id="append-to-a-nested-list",
        ),
    ],
)
def test_an_edited_list_keeps_its_lines(
    source: bytes, edit: Callable[[Any], object], expected: bytes
) -> None:
    """Both ways to write an edited list leave its other lines alone."""
    doc = yamlrocks.loads(source, option=RT)
    edit(doc["a"])

    output = reemit.emit_both_ways(doc)
    assert output == expected
    assert yamlrocks.loads(output) == doc.to_dict()


MAPPING = b"a:\n  {\n    b: 1,\n    c: 2,\n    d: 3\n  }\n"


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda a: a.__setitem__("c", [1]),
            b"a:\n  {\n    b: 1,\n    c: [1],\n    d: 3\n  }\n",
            id="set",
        ),
        pytest.param(
            lambda a: a.__setitem__("x", 4),
            b"a:\n  {\n    b: 1,\n    c: 2,\n    d: 3,\n    x: 4\n  }\n",
            id="add",
        ),
        pytest.param(
            lambda a: a.__delitem__("b"),
            b"a:\n  {\n    c: 2,\n    d: 3\n  }\n",
            id="delete-first",
        ),
        pytest.param(
            lambda a: a.__delitem__("c"),
            b"a:\n  {\n    b: 1,\n    d: 3\n  }\n",
            id="delete-middle",
        ),
        pytest.param(
            lambda a: a.__delitem__("d"),
            b"a:\n  {\n    b: 1,\n    c: 2\n  }\n",
            id="delete-last",
        ),
    ],
)
def test_an_edited_mapping_keeps_its_lines(
    edit: Callable[[Any], object], expected: bytes
) -> None:
    """Both ways to write an edited mapping leave its other lines alone."""
    doc = yamlrocks.loads(MAPPING, option=RT)
    edit(doc["a"])

    output = reemit.emit_both_ways(doc)
    assert output == expected
    assert yamlrocks.loads(output) == doc.to_dict()


def test_an_edit_writes_new_lines_in_the_line_break_of_the_document() -> None:
    """The line an added entry gets ends the way the other lines do."""
    source = HANGING.replace(b"\n", b"\r\n")
    doc = yamlrocks.loads(source, option=RT)
    doc["a"].append("x")

    expected = b"a: [b,\r\n    c,\r\n    d,\r\n    x]\r\n"
    assert reemit.emit_both_ways(doc) == expected


@pytest.mark.parametrize(
    ("key", "renamed"),
    [
        pytest.param(b"on", b"true", id="longer"),
        pytest.param(b"0b11", b"3", id="shorter"),
    ],
)
def test_lines_stay_where_they_are_under_a_renamed_key(
    key: bytes, renamed: bytes
) -> None:
    """The indentation counts from the block, not from the bracket behind the key."""
    lines = b": [a,\n     b\n  ]\n"
    doc = yamlrocks.loads(key + lines, option=RT | yamlrocks.OPT_UPGRADE_1_1)

    assert reemit.emit_from_tree(doc).endswith(b"\n" + renamed + lines)


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(
            b"p:\n  q:\n    r: &x [\n      1,\n      2\n     ]\nk: *x\n",
            ["k"],
            b"k: [\n  1,\n  2\n ]\n",
            id="further-out",
        ),
        pytest.param(
            b"r: &x [\n  1,\n  2\n ]\np:\n  q:\n    k: *x\n",
            ["p", "q", "k"],
            b"    k: [\n      1,\n      2\n     ]\n",
            id="further-in",
        ),
    ],
)
def test_lines_move_along_with_their_collection(
    source: bytes, path: list[str], expected: bytes
) -> None:
    """A copy in another column has its lines as far from its key as the original."""
    doc = yamlrocks.loads(source, option=RT)
    node = doc.node
    for step in path:
        node = node[step]
    node.detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(expected)
    assert yamlrocks.loads(output) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b"{[a,\n  b]: 1}\n", b"{[a, b]: 1}\n", id="list"),
        pytest.param(
            b"{{a: 1,\n  b:\n  2}: [\n  1]}\n",
            b"{{a: 1, b: 2}: [\n  1]}\n",
            id="mapping",
        ),
    ],
)
def test_a_key_without_a_mark_stays_on_one_line(source: bytes, expected: bytes) -> None:
    """Other parsers take a key without a `?` on one line only."""
    doc = yamlrocks.loads(source, option=RT)

    output = reemit.emit_from_tree(doc)
    assert output == expected
    assert reemit.data_of(output) == reemit.data_of(source)


@pytest.mark.parametrize(
    "edit",
    [
        pytest.param(lambda doc: doc.__setitem__(0, "a"), id="set"),
        pytest.param(lambda doc: doc.insert(0, "a"), id="insert"),
        pytest.param(lambda doc: doc.append("a"), id="append"),
        pytest.param(
            lambda doc: (doc.pop(), doc.pop(), doc.pop(), doc.append("a")),
            id="only-new-items",
        ),
    ],
)
def test_a_new_scalar_behind_a_tab_still_reads(edit: Callable[[Any], object]) -> None:
    """A line that opens with a tab holds a bracket, but gets a space for a scalar."""
    doc = yamlrocks.loads(b"[\n\t[1],\n\t[2],\n\t[3]]\n", option=RT)
    edit(doc)

    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()
    assert yamlrocks.loads(reemit.emit_from_tree(doc)) == doc.to_dict()


def test_a_lenient_layout_is_rebuilt_in_one_that_reads_strictly() -> None:
    """A bracket in the column of its key, which PyYAML takes, moves in by one."""
    source = b"a: [\nb,\n  c\n]\n"
    doc = yamlrocks.loads(source, option=RT | yamlrocks.OPT_PYYAML_COMPAT)

    output = reemit.emit_from_tree(doc)
    assert output == b"a: [\n b,\n  c\n ]\n"
    assert yamlrocks.loads(output) == {"a": ["b", "c"]}


def test_a_comment_taken_off_leaves_the_lines() -> None:
    """A list that lost its only comment is written over the lines it had."""
    doc = yamlrocks.loads(b"a: [\n    b, # n\n    c]\n", option=RT)
    doc.node["a"][0].comment = None

    assert reemit.emit_both_ways(doc) == b"a: [\n    b,\n    c]\n"


@pytest.mark.parametrize(
    "source",
    [
        b"[\n\t[1],\n\t[2]]\n",
        b"[\n\t{a: 1},\n\t[2]\n]\n",
        b"[\n\t[\n\t\t[1]]]\n",
    ],
)
def test_a_tab_in_front_of_a_bracket_stays_as_it_is(source: bytes) -> None:
    """A line that opens with a tab and then a bracket is valid, and gets no space."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (b"[1 , 2 , ]\n", b"[1 , 2 , 3 , ]\n"),
        (b"a: [1 , 2 ,\n  ]\n", b"a: [1 , 2 , 3 ,\n  ]\n"),
        (b"a: [1, 2,]\n", b"a: [1, 2, 3,]\n"),
        (b"a: [\n  1 ,\n  2\n  ]\nz: 1\n", b"a: [\n  1 ,\n  2 ,\n  3\n  ]\nz: 1\n"),
        (b"a: [\n  1 ,\n  2 ,\n  ]\nz: 1\n", b"a: [\n  1 ,\n  2 ,\n  3 ,\n  ]\nz: 1\n"),
    ],
)
def test_an_appended_item_gets_the_blanks_before_the_trailing_comma(
    source: bytes, expected: bytes
) -> None:
    """A new last item has the blanks in front of its comma that the others have, on both paths."""
    doc = yamlrocks.loads(source, option=RT)
    target = doc if isinstance(doc.to_dict(), list) else doc["a"]

    target.append(3)

    assert reemit.emit_both_ways(doc) == expected


def pop_all(target: Any) -> None:
    """Remove every item of a list."""
    while len(target):
        target.pop()


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"[1, 2 , ]\n",
            lambda doc: doc.append(3),
            b"[1, 2, 3 , ]\n",
            id="append-behind-other-blanks",
        ),
        pytest.param(
            b"[1, 2 , ]\n",
            lambda doc: doc.pop(),
            b"[1 , ]\n",
            id="delete-the-last-item",
        ),
        pytest.param(
            b"[1 , 2 , ]\n",
            lambda doc: (pop_all(doc), doc.append(3)),
            b"[3 , ]\n",
            id="replace-every-item",
        ),
        pytest.param(
            b"{a: 1 , b: 2 , }\n",
            lambda doc: doc.__setitem__("x", 3),
            b"{a: 1 , b: 2 , x: 3 , }\n",
            id="add-a-key",
        ),
        pytest.param(
            b"{a: 1, b: 2 , }\n",
            lambda doc: doc.__delitem__("b"),
            b"{a: 1 , }\n",
            id="delete-the-last-key",
        ),
    ],
)
def test_the_blanks_before_a_trailing_comma_stay_in_their_place(
    source: bytes, edit: Callable[[Any], object], expected: bytes
) -> None:
    """The blanks in front of the comma behind the last entry are those of the place, on both paths."""
    doc = yamlrocks.loads(source, option=RT)

    edit(doc)

    assert reemit.emit_both_ways(doc) == expected


def test_a_deleted_item_takes_the_blank_line_above_it_along() -> None:
    """An item on a line of its own goes with the blank line above it, on both paths."""
    doc = yamlrocks.loads(b"a: [\n  b,\n\n  c,\n  d\n  ]\n", option=RT)

    del doc["a"][1]

    assert reemit.emit_both_ways(doc) == b"a: [\n  b,\n  d\n  ]\n"


def test_new_items_behind_a_tab_are_laid_out_the_same_on_both_paths() -> None:
    """A list whose items are all replaced, behind a tab that opens a line, is rebuilt."""
    doc = yamlrocks.loads(b"[\n\t[1],\n\t[2],\n\t[3]]\n", option=RT)

    pop_all(doc)
    doc.append([4])

    output = reemit.emit_both_ways(doc)
    # A new item can be a scalar, so the line gets a space in front of its tab.
    assert output == b"[\n \t[4]]\n"
    assert yamlrocks.loads(output) == [[4]]


@pytest.mark.parametrize(
    "source",
    [
        b"{\n\t[a, # c\n   b]: v}\n",
        b"{\n\t{a: 1, # c\n   b: 2}: v}\n",
        b"{x: 1,\n\t[a, # c\n   b]: v}\n",
    ],
)
def test_a_key_behind_a_tab_that_gets_a_mark_still_reads(source: bytes) -> None:
    """A key written with a `?` for its comments does not stand right behind a tab that opens a line."""
    doc = yamlrocks.loads(source, option=RT)

    output = reemit.emit_from_tree(doc)

    assert yamlrocks.loads(output, option=RT).to_dict() == doc.to_dict()
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output
