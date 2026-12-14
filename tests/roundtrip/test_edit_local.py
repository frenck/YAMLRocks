"""An edit of a round-trip document changes what was edited, and nothing else.

The first half spells out what an edit should write, byte for byte. A layout an
edit still rewrites elsewhere in the document is a strict xfail, so whatever
fixes it has to take the mark off.

The second half is about the checks in `edits.py` that the real-world suite
runs on every file: each has to notice a change outside the edited entry.
"""

from __future__ import annotations

from typing import Any

import pytest

import edits

REWRITTEN = pytest.mark.xfail(
    strict=True, reason="an edit still rewrites the layout of the whole document"
)

#: Layouts with an entry `b: 2` to edit, which the edit must leave as they are.
LAYOUTS = [
    pytest.param(b"a: 1\n\n\nb: 2\nc: 3\n", id="blank-lines-between-entries"),
    pytest.param(b"# top\na: 1 # one\nb: 2\n# above c\nc: 3\n", id="comments"),
    pytest.param(b"a:     1\nb: 2\n", id="aligned-value"),
    pytest.param(b"a: [1,2]\nb: 2\n", id="tight-flow", marks=REWRITTEN),
    pytest.param(b"a: { x: 1 }\nb: 2\n", id="padded-flow", marks=REWRITTEN),
    pytest.param(b"a: [1,\n\n  2]\nb: 2\n", id="multi-line-flow", marks=REWRITTEN),
    pytest.param(b"#top\na: 1\nb: 2\n", id="tight-comment", marks=REWRITTEN),
    pytest.param(b"a: \n  x: 1\nb: 2\n", id="trailing-space", marks=REWRITTEN),
    pytest.param(b"a :  1\nb: 2\n", id="space-before-colon", marks=REWRITTEN),
    pytest.param(b"a:\n    x: 1\nb: 2\n", id="four-space-indent", marks=REWRITTEN),
    pytest.param(b"a:\n  1\nb: 2\n", id="value-below-its-key", marks=REWRITTEN),
    pytest.param(b"a:\n\n  x: 1\nb: 2\n", id="blank-below-a-key", marks=REWRITTEN),
    pytest.param(b"# top\n\na: 1\nb: 2\n", id="blank-below-a-comment", marks=REWRITTEN),
    pytest.param(b"---\n\na: 1\nb: 2\n", id="blank-below-the-start", marks=REWRITTEN),
    pytest.param(b"b: 2\na: 1\n\n\n", id="blank-lines-at-the-end", marks=REWRITTEN),
    pytest.param(b"b: 2\na: 1", id="no-final-line-break", marks=REWRITTEN),
    pytest.param(b"a: 1\r\nb: 2\r\nc: 3\r\n", id="crlf", marks=REWRITTEN),
]


@pytest.mark.parametrize("source", LAYOUTS)
def test_replacing_a_value_keeps_the_layout(source: bytes) -> None:
    """A replaced value is the only text that changes."""
    doc = edits.load(source)
    doc["b"] = 5
    assert doc.to_yaml() == source.replace(b"b: 2", b"b: 5")


@pytest.mark.parametrize("source", LAYOUTS)
def test_setting_a_comment_keeps_the_layout(source: bytes) -> None:
    """A new comment is the only text that changes."""
    doc = edits.load(source)
    doc.node["b"].comment = "new"
    assert doc.to_yaml() == source.replace(b"b: 2", b"b: 2 # new")


@pytest.mark.parametrize(
    ("source", "key", "expected"),
    [
        pytest.param(
            b"a: 1\n\n# about b\nb: 2\n\n# about c\nc: 3\n",
            "b",
            b"a: 1\n\n# about c\nc: 3\n",
            id="its-blank-lines-and-comments-go-along",
        ),
        pytest.param(
            b"a: [1,2]\nb: 2\nc:\n    x: 1\n",
            "b",
            b"a: [1,2]\nc:\n    x: 1\n",
            id="the-layout-around-it-stays",
            marks=REWRITTEN,
        ),
        pytest.param(
            b"a: 1\r\nb: 2\r\nc: 3\r\n",
            "b",
            b"a: 1\r\nc: 3\r\n",
            id="crlf",
            marks=REWRITTEN,
        ),
    ],
)
def test_deleting_an_entry_keeps_the_layout(
    source: bytes, key: str, expected: bytes
) -> None:
    """A deleted entry takes its own lines along, and no others change."""
    doc = edits.load(source)
    del doc[key]
    assert doc.to_yaml() == expected


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(
            b"a: 1\n\nb: 2\n# tail\n",
            [],
            b"a: 1\n\nb: 2\nnew: 5\n# tail\n",
            id="at-the-top-level",
        ),
        pytest.param(
            b"a:\n    x: 1\nb: [1,2]\n",
            ["a"],
            b"a:\n    x: 1\n    new: 5\nb: [1,2]\n",
            id="in-the-column-of-its-neighbours",
            marks=REWRITTEN,
        ),
        pytest.param(
            b"a: 1\r\n",
            [],
            b"a: 1\r\nnew: 5\r\n",
            id="crlf",
            marks=REWRITTEN,
        ),
    ],
)
def test_adding_a_key_keeps_the_layout(
    source: bytes, path: list[str], expected: bytes
) -> None:
    """A new key is one new line, laid out like the ones around it."""
    doc = edits.load(source)
    container: Any = doc
    for key in path:
        container = container[key]
    container["new"] = 5
    assert doc.to_yaml() == expected


@REWRITTEN
def test_replacing_a_block_scalar_keeps_its_header_comment() -> None:
    """The comment behind a block scalar's indicator stays when its value goes."""
    doc = edits.load(b"a: | # note\n  text\nb: 2\n")
    doc["a"] = 5
    assert doc.to_yaml() == b"a: 5 # note\nb: 2\n"


# -- The checks themselves -----------------------------------------------------

SOURCE = b"a: 1\n\n# about b\nb: 2\nc: 3\n"


def entry_at(source: bytes, key: str) -> edits.Entry:
    """The entry `key` of `source`."""
    found = edits.find_places(source).entries
    return next(entry for entry in found if entry.scalar.path == (key,))


def test_places_are_scalars_from_the_middle_on() -> None:
    """The middle scalar comes first, and the ones an edit cannot own are left out."""
    source = (
        b"a: &x 1\nb:\n  - 'q' # note\n  - r\nc: {d: 2}\ne: *x\nf: |\n  text\ng: 3\n"
    )
    places = edits.find_places(source)

    texts = {
        scalar.path: source[scalar.start : scalar.end] for scalar in places.scalars
    }
    assert places.scalars[0].path == ("c", "d")
    assert ("e",) not in texts
    assert texts[("b", 0)] == b"'q'"
    assert texts[("f",)] == b"|\n  text"

    entries = {entry.scalar.path: entry for entry in places.entries}
    assert set(entries) == {("a",), ("b", 0), ("b", 1), ("g",)}
    assert entries[("b", 0)].siblings == 2
    assert entries[("b", 0)].indent == b"  "


def test_an_entry_of_a_flow_collection_on_its_own_line_is_no_block_entry() -> None:
    """Deleting or adding a line there would leave the commas wrong."""
    places = edits.find_places(b"a: {\n  b: 1\n  }\n")
    assert [scalar.path for scalar in places.scalars] == [("a", "b")]
    assert places.entries == []


def test_a_merged_value_is_no_place_to_edit() -> None:
    """It is written in the mapping it was merged from, on that mapping's lines."""
    places = edits.find_places(b"a: &a\n  x: 1\nb:\n  <<: *a\n  y: 2\n")
    assert [scalar.path for scalar in places.scalars] == [("b", "y"), ("a", "x")]

    written_in_place = edits.find_places(b"b:\n  <<:\n    x: 1\n  y: 2\n")
    assert [entry.scalar.path for entry in written_in_place.entries] == [("b", "y")]


def test_a_duplicated_key_is_not_deleted() -> None:
    """Deleting it removes every line it is on, which is right but not local."""
    source = b"a: 1\nb: 2\na: 3\n"
    assert edits.delete_entry(source, edits.find_places(source)) is None


@pytest.mark.parametrize(
    ("source", "text"),
    [
        pytest.param(b"a: |\n  text\nb: 2\n", b"|\n  text", id="line-feed"),
        pytest.param(b"a: |\r\n  text\r\nb: 2\r\n", b"|\r\n  text", id="crlf"),
        pytest.param(b"a: |\r  text\rb: 2\r", b"|\r  text", id="carriage-return"),
        pytest.param(b"k:\n  a: |\n    text\n  b: 2\n", b"|\n    text", id="nested"),
        pytest.param(b"a: |\n  text  ", b"|\n  text  ", id="spaces-at-the-end"),
    ],
)
def test_the_range_of_a_block_scalar(source: bytes, text: bytes) -> None:
    """It ends before the line break of its last line, and holds that whole line."""
    places = edits.find_places(source)
    scalar = next(scalar for scalar in places.scalars if scalar.path[-1] == "a")
    assert source[scalar.start : scalar.end] == text


def test_integer_keys_are_mapping_entries() -> None:
    """A path step that is an int can be a key as well as a position."""
    places = edits.find_places(b"1: one\n2: two\n")
    assert [entry.scalar.path for entry in places.entries] == [(2,), (1,)]
    assert all(entry.in_mapping for entry in places.entries)


@pytest.mark.parametrize("empty", [b"{}", b"[]"])
def test_an_empty_collection_counts_as_a_sibling(empty: bytes) -> None:
    """An entry next to one can be deleted without emptying the mapping."""
    source = b"a: x\nb: " + empty + b"\n"
    places = edits.find_places(source)
    assert [entry.siblings for entry in places.entries] == [2]
    assert edits.delete_entry(source, places) is True


@pytest.mark.parametrize(
    ("output", "is_local"),
    [
        pytest.param(b"a: 1\nc: 3\n", True, id="with-its-comment"),
        pytest.param(b"a: 1\n\n# about b\nc: 3\n", True, id="its-line-only"),
        pytest.param(SOURCE, False, id="nothing-deleted"),
        pytest.param(b"a: 1\n\n# about b\nb: 2\n", False, id="another-entry"),
        pytest.param(b"a: 1\n", False, id="two-entries"),
        pytest.param(b"a:  1\nc: 3\n", False, id="another-line-changed"),
        pytest.param(b"a: 1\n# about b\nc: 3\n", False, id="lines-apart"),
    ],
)
@pytest.mark.parametrize("ending", [b"\n", b"\r\n", b"\r"])
def test_only_entry_removed(output: bytes, is_local: bool, ending: bytes) -> None:
    """A delete may take one run of lines: the entry and the trivia next to it."""
    source = SOURCE.replace(b"\n", ending)
    output = output.replace(b"\n", ending)
    entry = entry_at(source, "b")
    assert edits.only_entry_removed(source, output, entry) is is_local


@pytest.mark.parametrize(
    ("source", "output", "is_local"),
    [
        pytest.param(b"a: 1\n", b"a: 1\n+\n", True, id="new-last-line"),
        pytest.param(b"a: 1\n# t\n", b"a: 1\n+\n# t\n", True, id="above-a-comment"),
        pytest.param(b"a: 1", b"a: 1\n+\n", True, id="source-without-line-break"),
        pytest.param(b"a: 1", b"a: 1\n+", True, id="neither-has-a-line-break"),
        pytest.param(b"a: 1\r\n", b"a: 1\r\n+\r\n", True, id="crlf"),
        pytest.param(b"a: 1\r", b"a: 1\r+\r", True, id="carriage-return"),
        pytest.param(b"a: 1\r\n", b"a: 1\r\n+\n", False, id="other-line-break"),
        pytest.param(b"b: 1\r\na: 1", b"b: 1\r\na: 1\r\n+\r\n", True, id="crlf-above"),
        pytest.param(
            b"b: 1\r\na: 1", b"b: 1\r\na: 1\r\n+\n", False, id="not-the-crlf-above"
        ),
        pytest.param(b"a: 1\n", b"a: 1\n", False, id="nothing-added"),
        pytest.param(b"a: 1\n", b"+\na: 1\n", False, id="above-the-entry"),
        pytest.param(b"a: 1\n", b"a: 1\n  +\n", False, id="other-column"),
        pytest.param(b"a:  1\n", b"a: 1\n+\n", False, id="another-line-changed"),
    ],
)
def test_only_key_added(source: bytes, output: bytes, is_local: bool) -> None:
    """A new key may add one line, `+` here, in the column of its neighbours."""
    added = f"{edits.NEW_KEY}: {edits.NEW_VALUE}".encode()
    output = output.replace(b"+", added)
    entry = entry_at(source, "a")
    assert edits.only_key_added(source, output, entry) is is_local


@pytest.mark.parametrize(
    ("source", "output", "is_local"),
    [
        pytest.param(b"a: 1\nb: 2\n", b"a: 1 +\nb: 2\n", True, id="new"),
        pytest.param(b"a: 1 # x\nb: 2\n", b"a: 1 +\nb: 2\n", True, id="replaced"),
        pytest.param(b"a: 1\r\nb: 2\r\n", b"a: 1 +\r\nb: 2\r\n", True, id="crlf"),
        pytest.param(b"a: 1\rb: 2\r", b"a: 1 +\rb: 2\r", True, id="carriage-return"),
        pytest.param(b"a: 1", b"a: 1 +", True, id="no-line-break"),
        pytest.param(b"a: 1\r\nb: 2\r\n", b"a: 1 +\nb: 2\r\n", False, id="other-break"),
        pytest.param(b"a: 1\nb: 2\n", b"a: 1\nb: 2\n", False, id="nothing-set"),
        pytest.param(b"a: 1\nb: 2\n", b"a: 1+\nb: 2\n", False, id="no-space"),
        pytest.param(b"a: 1\nb:  2\n", b"a: 1 +\nb: 2\n", False, id="another-line"),
    ],
)
def test_only_comment_set(source: bytes, output: bytes, is_local: bool) -> None:
    """A comment, `+` here, may change what follows the value on its line."""
    output = output.replace(b"+", b"# " + edits.NEW_COMMENT.encode())
    entry = entry_at(source, "a")
    assert edits.only_comment_set(source, output, entry) is is_local
