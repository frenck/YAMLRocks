"""An edit of a round-trip document changes what was edited, and nothing else.

The first half spells out what an edit should write, byte for byte. A layout an
edit still rewrites elsewhere in the document is a strict xfail, so whatever
fixes it has to take the mark off.

The second half is about the checks in `edits.py` that the real-world suite
runs on every file: each has to notice a change outside the edited entry.
"""

from __future__ import annotations

import subprocess
import sys
from collections.abc import Callable
from pathlib import Path
from typing import Any

import pytest

import edits
import reemit
import yamlrocks

#: Layouts with an entry `b: 2` to edit, which the edit must leave as they are.
LAYOUTS = [
    pytest.param(b"a: 1\n\n\nb: 2\nc: 3\n", id="blank-lines-between-entries"),
    pytest.param(b"# top\na: 1 # one\nb: 2\n# above c\nc: 3\n", id="comments"),
    pytest.param(b"a:     1\nb: 2\n", id="aligned-value"),
]

#: The same, in a layout the tree does not hold, which the edit leaves alone
#: as well.
UNUSUAL_LAYOUTS = [
    pytest.param(b"a: [1,2]\nb: 2\n", id="tight-flow"),
    pytest.param(b"a: { x: 1 }\nb: 2\n", id="padded-flow"),
    pytest.param(b"a: [1,\n\n  2]\nb: 2\n", id="multi-line-flow"),
    pytest.param(b"#top\na: 1\nb: 2\n", id="tight-comment"),
    pytest.param(b"a: \n  x: 1\nb: 2\n", id="trailing-space"),
    pytest.param(b"a: {?  x: 1}\nb: 2\n", id="blanks-behind-a-question-mark"),
    pytest.param(b"a:\n    x: 1\nb: 2\n", id="four-space-indent"),
    pytest.param(b"a:\n  1\nb: 2\n", id="value-below-its-key"),
    pytest.param(b"a:\n\n  x: 1\nb: 2\n", id="blank-below-a-key"),
    pytest.param(b"# top\n\na: 1\nb: 2\n", id="blank-below-a-comment"),
    pytest.param(b"---\n\na: 1\nb: 2\n", id="blank-below-the-start"),
    pytest.param(b"b: 2\na: 1\n\n\n", id="blank-lines-at-the-end"),
    pytest.param(b"b: 2\na: 1", id="no-final-line-break"),
    pytest.param(b"a: 1\r\nb: 2\r\nc: 3\r\n", id="crlf"),
]


@pytest.mark.parametrize("source", [*LAYOUTS, *UNUSUAL_LAYOUTS])
def test_replacing_a_value_keeps_the_layout(source: bytes) -> None:
    """A replaced value is the only text that changes."""
    doc = edits.load(source)
    doc["b"] = 5
    assert doc.to_yaml() == source.replace(b"b: 2", b"b: 5")


@pytest.mark.parametrize("source", [*LAYOUTS, *UNUSUAL_LAYOUTS])
def test_setting_a_comment_keeps_the_layout(source: bytes) -> None:
    """A new comment is the only text that changes."""
    doc = edits.load(source)
    doc.node["b"].comment = "new"
    assert doc.to_yaml() == source.replace(b"b: 2", b"b: 2 # new")


@pytest.mark.parametrize(
    ("source", "comment", "expected"),
    [
        pytest.param(
            b"a: 1\nb: 2    # old\nc: 3\n",
            "new",
            b"a: 1\nb: 2 # new\nc: 3\n",
            id="replaced",
        ),
        pytest.param(
            b"a: 1\nb: 2    # old\nc: 3\n", None, b"a: 1\nb: 2\nc: 3\n", id="removed"
        ),
        pytest.param(
            b"b: 2  \nc: 3\n", "new", b"b: 2 # new\nc: 3\n", id="over-trailing-blanks"
        ),
        pytest.param(b"b: 2\nc: 3\n", "", b"b: 2 #\nc: 3\n", id="empty"),
        pytest.param(b"b: 'x' # old\n", "new", b"b: 'x' # new\n", id="quoted"),
        pytest.param(
            b"a: &a 0\nb: *a # old\n", "new", b"a: &a 0\nb: *a # new\n", id="alias"
        ),
        pytest.param(b"b: ~\n", "new", b"b: ~ # new\n", id="null"),
        pytest.param(
            b"b: | # old\n  x\n", "new", b"b: | # new\n  x\n", id="block-text"
        ),
        pytest.param(
            b"b: >2- # old\n   x\n", "new", b"b: >2- # new\n   x\n", id="indicators"
        ),
        pytest.param(
            b"- 1\n- b # old\n- 3\n", "new", b"- 1\n- b # new\n- 3\n", id="item"
        ),
        pytest.param(b"b: 2\r\nc: 3\r\n", "new", b"b: 2 # new\r\nc: 3\r\n", id="crlf"),
        pytest.param(
            b"a: 1\nb: 2 # old", "new", b"a: 1\nb: 2 # new", id="no-final-line-break"
        ),
    ],
)
def test_a_comment_is_written_behind_its_value(
    source: bytes, comment: str | None, expected: bytes
) -> None:
    """Only the comment behind the value changes, with the blanks in front of it."""
    doc = edits.load(source)
    node = doc.node[1] if source.startswith(b"-") else doc.node["b"]
    node.comment = comment
    assert doc.to_yaml() == expected


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b"1\r\n", b"1 # new\r\n", id="crlf"),
        pytest.param(
            b"--- 1 # old\n...\n", b"--- 1 # new\n...\n", id="on-the-start-line"
        ),
    ],
)
def test_a_comment_behind_a_root_value(source: bytes, expected: bytes) -> None:
    """A value that is the whole document gets its comment as any other."""
    doc = edits.load(source)
    doc.node.comment = "new"
    assert doc.to_yaml() == expected


@pytest.mark.parametrize(
    ("source", "path", "comment", "expected"),
    [
        pytest.param(
            b"a: {?  x: 1}\ns:  # old\n  x: 1\n",
            ["s"],
            "new",
            b"a: {?  x: 1}\ns: # new\n  x: 1\n",
            id="replaced",
        ),
        pytest.param(
            b"a: {?  x: 1}\ns:\n  x: 1\n",
            ["s"],
            "new",
            b"a: {?  x: 1}\ns: # new\n  x: 1\n",
            id="new",
        ),
        pytest.param(
            b"a: {?  x: 1}\ns: # old\n  x: 1\n",
            ["s"],
            None,
            b"a: {?  x: 1}\ns:\n  x: 1\n",
            id="removed",
        ),
        pytest.param(
            b"a: {?  x: 1}\ns: &a !t # old\n  x: 1\n",
            ["s"],
            "new",
            b"a: {?  x: 1}\ns: &a !t # new\n  x: 1\n",
            id="behind-its-properties",
        ),
        pytest.param(
            b"- # old\n  x: {?  x: 1}\n- 3\n",
            [0],
            "new",
            b"- # new\n  x: {?  x: 1}\n- 3\n",
            id="behind-a-dash",
        ),
        pytest.param(
            b"a: {?  x: 1}\nk: # old\n  value\n",
            ["k"],
            "new",
            b"a: {?  x: 1}\nk: # new\n  value\n",
            id="above-its-value",
        ),
    ],
)
def test_a_comment_on_the_line_above_a_value(
    source: bytes, path: list[Any], comment: str | None, expected: bytes
) -> None:
    """A block collection, or a value below its key, has its comment behind that key."""
    doc = edits.load(source)
    node = doc.node
    for step in path:
        node = node[step]
    node.comment = comment
    assert doc.to_yaml() == expected


@pytest.mark.parametrize(
    ("source", "path", "comment", "expected"),
    [
        pytest.param(
            b"a: {?  x: 1}\n\n# about b\n\nb: 2\n",
            ["b"],
            "x\ny",
            b"a: {?  x: 1}\n\n# x\n# y\n\nb: 2\n",
            id="replaced",
        ),
        pytest.param(
            b"a: {?  x: 1}\n# one\n\n# two\nb: 2\n",
            ["b"],
            None,
            b"a: {?  x: 1}\nb: 2\n",
            id="removed",
        ),
        pytest.param(
            b"a: {?  x: 1}\nb: 2\n",
            ["b"],
            "new",
            b"a: {?  x: 1}\n# new\nb: 2\n",
            id="new",
        ),
        pytest.param(
            b"# top\n\na: 1\nb: {?  y: 2}\n",
            ["a"],
            "new",
            b"# new\n\na: 1\nb: {?  y: 2}\n",
            id="first-key",
        ),
        pytest.param(
            b"s:\n  # old\n  x: 1\nb: {?  y: 2}\n",
            ["s", "x"],
            "new",
            b"s:\n  # new\n  x: 1\nb: {?  y: 2}\n",
            id="nested",
        ),
        pytest.param(
            b"- a: {?  x: 1}\n# old\n- b\n",
            [1],
            "new",
            b"- a: {?  x: 1}\n# new\n- b\n",
            id="item",
        ),
        pytest.param(
            b"a: {?  x: 1}\r\nb: 2\r\n",
            ["b"],
            "new",
            b"a: {?  x: 1}\r\n# new\r\nb: 2\r\n",
            id="crlf",
        ),
    ],
)
def test_comment_lines_above_an_entry(
    source: bytes, path: list[Any], comment: str | None, expected: bytes
) -> None:
    """Only the comment lines right above the entry change; blank lines stay."""
    doc = edits.load(source)
    node = doc.node
    for step in path:
        node = node[step]
    node.comment_before = comment
    assert doc.to_yaml() == expected


@pytest.mark.parametrize(
    ("source", "path", "comment", "expected"),
    [
        pytest.param(b"a: {?  x: 1}\n", [], "end", b"a: {?  x: 1}\n# end\n", id="new"),
        pytest.param(
            b"a: {?  x: 1}", [], "end", b"a: {?  x: 1}\n# end", id="no-final-line-break"
        ),
        pytest.param(
            b"a: {?  x: 1}\n\n# old\n",
            [],
            "new",
            b"a: {?  x: 1}\n\n# new\n",
            id="replaced",
        ),
        pytest.param(
            b"a: {?  x: 1}\n# old\n", [], None, b"a: {?  x: 1}\n", id="removed"
        ),
        pytest.param(
            b"a: {?  x: 1}\n# old",
            [],
            "new",
            b"a: {?  x: 1}\n# new",
            id="replaced-without-a-final-line-break",
        ),
        pytest.param(
            b"a : [1,2]\n \n",
            [],
            "end",
            b"a : [1,2]\n# end\n \n",
            id="above-a-line-of-blanks-without-a-block-scalar",
        ),
        pytest.param(
            b"s:\n  x: {?  x: 1}\nz: 3\n",
            ["s"],
            "end",
            b"s:\n  x: {?  x: 1}\n  # end\nz: 3\n",
            id="nested",
        ),
    ],
)
def test_comment_lines_at_the_end(
    source: bytes, path: list[Any], comment: str | None, expected: bytes
) -> None:
    """The comment that ends a collection or the document goes below its last line."""
    doc = edits.load(source)
    node = doc.node
    for step in path:
        node = node[step]
    node.comment_after = comment
    assert doc.to_yaml() == expected


@pytest.mark.parametrize(
    ("source", "path", "attribute", "text"),
    [
        pytest.param(
            b"a: |\n  # x\nb: 1\n",
            ["b"],
            "comment_before",
            "new",
            id="below-a-text-like-a-comment",
        ),
        pytest.param(
            b"--- |\nx\n", [], "comment_after", "new", id="below-a-text-in-column-zero"
        ),
        pytest.param(
            b"a: |+\n  x\n\n", [], "comment_after", "new", id="below-a-kept-text"
        ),
        pytest.param(
            b"a: |\n  x\n  \n", [], "comment_after", "new", id="below-a-line-of-blanks"
        ),
        pytest.param(
            b"a: 1\n...\n# c\n", [], "comment_after", "new", id="above-a-document-end"
        ),
        pytest.param(
            b"a: [1,\n  2]\n",
            ["a"],
            "comment",
            "new",
            id="behind-a-collection-over-lines",
        ),
        pytest.param(
            b"a: |+\n  x\n# old\n\nb: 2\n",
            ["b"],
            "comment_before",
            None,
            id="blank-lines-below-to-a-kept-text",
        ),
        pytest.param(
            b"-\n  # old\n  a: 1\n",
            [0],
            "comment",
            "new",
            id="above-comment-lines-of-an-item",
        ),
        pytest.param(
            b"- # x\n  # old\n  a: 1\n",
            [0],
            "comment",
            None,
            id="off-comment-lines-of-an-item",
        ),
        pytest.param(
            b"- 0\n-\n  &a\n  # old\n  k: 1\n",
            [1],
            "comment",
            "new",
            id="above-comment-lines-below-properties",
        ),
        pytest.param(
            b"- 0\n-\n  &a # old\n  k: 1\n",
            [1],
            "comment",
            "new",
            id="above-a-comment-behind-properties",
        ),
        pytest.param(
            b"- 0\n-\n# old\n  k: 1\n",
            [1],
            "comment",
            "new",
            id="above-comment-lines-in-column-zero",
        ),
        pytest.param(
            b"k: # intro\n  value # old\n",
            ["k"],
            "comment",
            "new",
            id="above-a-value-with-a-comment-of-its-own",
        ),
        pytest.param(
            b"k: # old\n  value # old\n",
            ["k"],
            "comment",
            "new",
            id="above-a-value-with-a-comment-of-the-same-text",
        ),
        pytest.param(
            b"- # old\n  value # old\n",
            [0],
            "comment",
            "new",
            id="on-a-dash-above-a-comment-of-the-same-text",
        ),
        pytest.param(
            b"# old\n-\n  # old\n  a: 1\n",
            [0],
            "comment_before",
            "new",
            id="above-a-dash-with-comment-lines-below",
        ),
    ],
)
def test_comment_lines_the_source_has_no_place_for(
    source: bytes, path: list[Any], attribute: str, text: str | None
) -> None:
    """The document is written from its tree then, so what it holds reads the same."""
    doc = edits.load(source)
    node = doc.node
    for step in path:
        node = node[step]
    setattr(node, attribute, text)
    output = doc.to_yaml()
    assert output == reemit.emit_from_tree(doc)
    assert yamlrocks.loads(output) == yamlrocks.loads(source)


def test_an_edited_entry_deleted_from_a_commented_collection() -> None:
    """An entry an edit touched before its delete is gone from the output too."""
    doc = edits.load(b"- 1\n- 2\n- 3\n")
    doc.node.comment_after = "end"
    doc.node[1].anchor = "two"
    del edits.container_at(doc, ())[1]
    assert yamlrocks.loads(doc.to_yaml()) == [1, 3]


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"a: x\n  y\nb: 2\n", id="a-text-over-lines"),
        pytest.param(b"a: [x, y]\nb: 2\n", id="in-a-flow-collection"),
    ],
)
def test_a_comment_the_source_has_no_place_for(source: bytes) -> None:
    """The document is written from its tree then, and the comment reads back."""
    doc = edits.load(source)
    node = doc.node["a"]
    if source.startswith(b"a: ["):
        node = node[1]
    node.comment = "new"
    output = doc.to_yaml()
    assert output == reemit.emit_from_tree(doc)
    assert yamlrocks.loads(output) == yamlrocks.loads(source)


@pytest.mark.parametrize("source", [*LAYOUTS, *UNUSUAL_LAYOUTS])
def test_setting_an_anchor_keeps_the_layout(source: bytes) -> None:
    """A new anchor is the only text that changes."""
    doc = edits.load(source)
    doc.node["b"].anchor = "new"
    assert doc.to_yaml() == source.replace(b"b: 2", b"b: &new 2")


@pytest.mark.parametrize(
    ("source", "path", "anchor", "expected"),
    [
        pytest.param(b"a: 1\nb: 2\n", ("b",), "new", b"a: 1\nb: &new 2\n", id="set"),
        pytest.param(
            b"b: &old 2\nc: 3\n", ("b",), "new", b"b: &new 2\nc: 3\n", id="renamed"
        ),
        pytest.param(b"b: &old 2\nc: 3\n", ("b",), None, b"b: 2\nc: 3\n", id="removed"),
        pytest.param(
            b"b:   &old   2\n", ("b",), None, b"b:   2\n", id="removed-with-its-blanks"
        ),
        pytest.param(b"b: !t 2\n", ("b",), "new", b"b: !t &new 2\n", id="behind-a-tag"),
        pytest.param(
            b"b: &old !t 2\n", ("b",), None, b"b: !t 2\n", id="removed-before-a-tag"
        ),
        pytest.param(
            b"b: !t &old 2 # c\n",
            ("b",),
            None,
            b"b: !t 2 # c\n",
            id="removed-behind-a-tag",
        ),
        pytest.param(
            b"b:\n  x: 1\nc: 3\n",
            ("b",),
            "new",
            b"b: &new\n  x: 1\nc: 3\n",
            id="block-mapping",
        ),
        pytest.param(
            b"b:\n- x\n", ("b",), "new", b"b: &new\n- x\n", id="block-sequence"
        ),
        pytest.param(
            b"b: !t # c\n  x: 1\n",
            ("b",),
            "new",
            b"b: !t &new # c\n  x: 1\n",
            id="block-mapping-behind-a-tag-and-before-a-comment",
        ),
        pytest.param(
            b"b: &old # c\n  x: 1\n",
            ("b",),
            None,
            b"b: # c\n  x: 1\n",
            id="removed-before-a-comment",
        ),
        pytest.param(
            b"b: &old\n  x: 1\n",
            ("b",),
            None,
            b"b:\n  x: 1\n",
            id="removed-at-line-end",
        ),
        pytest.param(
            b"b: &old\n  # c\n  2\n",
            ("b",),
            "new",
            b"b: &new\n  # c\n  2\n",
            id="renamed-above-a-comment-line",
        ),
        pytest.param(b"- 1\n- 2\n", (1,), "new", b"- 1\n- &new 2\n", id="item"),
        pytest.param(
            b"- &old\n  x: 1\n", (0,), "new", b"- &new\n  x: 1\n", id="item-mapping"
        ),
        pytest.param(b"b: [1, 2]\n", ("b", 1), "new", b"b: [1, &new 2]\n", id="flow"),
        pytest.param(
            b"b: |\n  x\n", ("b",), "new", b"b: &new |\n  x\n", id="block-text"
        ),
        pytest.param(b"b: x\n  y\n", ("b",), "new", b"b: &new x\n  y\n", id="lines"),
        pytest.param(
            b"b: &old\nc: 3\n", ("b",), "new", b"b: &new\nc: 3\n", id="empty-value"
        ),
        pytest.param(
            b"b: &old\nc: 3\n", ("b",), None, b"b:\nc: 3\n", id="removed-from-empty"
        ),
        pytest.param(
            b"b:\n  |\n   x\n", ("b",), "new", b"b:\n  &new |\n   x\n", id="value-below"
        ),
        pytest.param(
            b"b: {a:[]}\n",
            ("b", "a"),
            "new",
            b"b: {a: &new []}\n",
            id="right-behind-a-colon",
        ),
        pytest.param(
            b"b: [a:[]]\n",
            ("b", 0, "a"),
            "new",
            b"b: [a: &new []]\n",
            id="right-behind-the-colon-of-a-pair",
        ),
        pytest.param(
            b'b: {"a":[]}\n',
            ("b", "a"),
            "new",
            b'b: {"a": &new []}\n',
            id="right-behind-the-colon-of-a-quoted-key",
        ),
        pytest.param(
            b"b: {a:  []}\n",
            ("b", "a"),
            "new",
            b"b: {a:  &new []}\n",
            id="behind-a-colon-and-blanks",
        ),
        pytest.param(
            b"b: [\n 1,  2\n ]\nc:  3\n",
            ("b", 0),
            "new",
            b"b: [\n &new 1,  2\n ]\nc:  3\n",
            id="flow-item-on-a-line-below",
        ),
        pytest.param(b"2\n", (), "new", b"&new 2\n", id="root"),
        pytest.param(
            b"b: 2\r\nc: 3\r\n", ("b",), "new", b"b: &new 2\r\nc: 3\r\n", id="crlf"
        ),
        pytest.param(
            b"a: 1\nb: 2", ("b",), "new", b"a: 1\nb: &new 2", id="no-final-break"
        ),
    ],
)
def test_an_anchor_in_the_source(
    source: bytes, path: tuple[Any, ...], anchor: str | None, expected: bytes
) -> None:
    """Only the anchor changes: over the old one, or in front of the value."""
    doc = edits.load(source)
    edits.node_at(doc, path).anchor = anchor
    assert doc.to_yaml() == expected


@pytest.mark.parametrize(
    ("source", "path", "anchor"),
    [
        pytest.param(b"- k: v\n", (0,), "new", id="mapping-on-the-dash-line"),
        pytest.param(b"- - x\n", (0,), "new", id="sequence-on-the-dash-line"),
        pytest.param(b"&old\nx: 1\n", (), None, id="root-collection"),
        pytest.param(b"b:\nc: 3\n", ("b",), "new", id="empty-value"),
        pytest.param(b"b: [&old 1]\n", ("b", 0), None, id="in-a-flow-collection"),
        pytest.param(b"b:\n  &old\n  x: 1\n", ("b",), None, id="alone-on-its-line"),
        pytest.param(b"? b\n: &old 1\n", ("b",), "new", id="explicit-key"),
        pytest.param(b"&old b: 1\n", ("b",), "new", id="anchored-key-of-a-mapping"),
        pytest.param(b"b: [k: v]\n", ("b", 0), "new", id="pair-in-a-flow-sequence"),
        pytest.param(b"b: [[k]: v]\n", ("b", 0), "new", id="pair-with-a-sequence-key"),
        pytest.param(
            b"b: [{k: 1}: v]\n", ("b", 0), "new", id="pair-with-a-mapping-key"
        ),
        pytest.param(
            b"b:\n|\n x\nc: 1\n", ("b",), "new", id="value-in-the-column-of-its-key"
        ),
        pytest.param(
            b"- b:\n  |\n   x\n",
            (0, "b"),
            "new",
            id="value-in-the-column-of-its-key-in-an-item",
        ),
    ],
)
def test_an_anchor_the_source_has_no_place_for(
    source: bytes, path: tuple[Any, ...], anchor: str | None
) -> None:
    """The document is written from its tree then, with the new anchor."""
    doc = edits.load(source)
    edits.node_at(doc, path).anchor = anchor
    output = doc.to_yaml()
    assert output == reemit.emit_from_tree(doc)
    reloaded = edits.load(output)
    assert edits.node_at(reloaded, path).anchor == anchor
    assert yamlrocks.loads(output) == yamlrocks.loads(source)


def test_an_anchor_on_a_pair_in_a_later_document() -> None:
    """A pair with a collection key rebuilds in a later document of a stream too."""
    doc = yamlrocks.loads_all(
        b"a: 1\n---\nb: [[k]: v]\n", option=yamlrocks.OPT_ROUND_TRIP
    )[1]
    doc.node["b"][0].anchor = "new"
    output = doc.to_yaml()
    assert output == reemit.emit_from_tree(doc)
    assert edits.load(output).node["b"][0].anchor == "new"


def test_an_anchor_and_comments_on_one_node() -> None:
    """Each goes in its place, in the order of the source."""
    doc = edits.load(b"a: 1\n# old\nb: !t # c\n  x: 1\n")
    node = doc.node["b"]
    node.anchor = "new"
    node.comment = "on"
    node.comment_after = "end"
    assert doc.to_yaml() == b"a: 1\n# old\nb: !t &new # on\n  x: 1\n  # end\n"


def test_an_anchor_and_comment_lines_on_an_item() -> None:
    """The comment lines go above the dash, the anchor behind it."""
    doc = edits.load(b"- 1\n- &old\n  x: 1\n")
    item = doc.node[1]
    item.comment_before = "above"
    item.anchor = "new"
    assert doc.to_yaml() == b"- 1\n# above\n- &new\n  x: 1\n"


def test_anchors_on_a_collection_and_in_it() -> None:
    """The outer anchor is written first, as it comes first."""
    doc = edits.load(b"b:\n  x: 1\n  y: 2\n")
    doc.node["b"]["y"].anchor = "inner"
    doc.node["b"].anchor = "outer"
    assert doc.to_yaml() == b"b: &outer\n  x: 1\n  y: &inner 2\n"


def test_an_anchor_set_and_taken_away_again() -> None:
    """The source is written as it was."""
    source = b"a: 1\nb: &old 2\n"
    doc = edits.load(source)
    doc.node["b"].anchor = "new"
    doc.node["b"].anchor = None
    doc.node["b"].anchor = "old"
    assert doc.to_yaml() == source


def test_an_anchored_value_replaced_afterwards() -> None:
    """The new value is written from the tree, with the anchor it took over."""
    doc = edits.load(b"a: 1\nb: 2\n")
    doc.node["b"].anchor = "new"
    doc["b"] = 5
    output = doc.to_yaml()
    assert yamlrocks.loads(output) == {"a": 1, "b": 5}


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(
            b"a: 1\n\n# about b\nb: 2\n\n# about c\nc: 3\n",
            ["b"],
            b"a: 1\n\n# about c\nc: 3\n",
            id="its-blank-lines-and-comments-go-along",
        ),
        pytest.param(
            b"a: [1,2]\nb: 2\nc:\n    x: 1\n",
            ["b"],
            b"a: [1,2]\nc:\n    x: 1\n",
            id="the-layout-around-it-stays",
        ),
        pytest.param(
            b"a: 1\r\nb: 2\r\nc: 3\r\n",
            ["b"],
            b"a: 1\r\nc: 3\r\n",
            id="crlf",
        ),
        pytest.param(
            b"# top\n\na: 1\n\n\nb:  2\n",
            ["a"],
            b"# top\n\nb:  2\n",
            id="first-the-blank-lines-below-go",
        ),
        pytest.param(
            b"a:  1\nb: # note\n  - 1\n  - 2\nc: {x: 1}\n",
            ["b"],
            b"a:  1\nc: {x: 1}\n",
            id="with-a-collection",
        ),
        pytest.param(
            b"x:\n    a: 1\n    b: [1,2]\n    c: 3\ny:  1\n",
            ["x", "b"],
            b"x:\n    a: 1\n    c: 3\ny:  1\n",
            id="nested",
        ),
        pytest.param(
            b"- a\n-  b\n# about c\n- c\n",
            [1],
            b"- a\n# about c\n- c\n",
            id="from-a-list",
        ),
        pytest.param(
            b"a: |\n  x\n\nb: 2\nc:  3\n",
            ["b"],
            b"a: |\n  x\nc:  3\n",
            id="below-a-block-scalar",
        ),
        pytest.param(
            b"a: 1\nb: 2\nc:  3\nd: 4\n",
            ["c"],
            b"a: 1\nb: 2\nd: 4\n",
            id="the-last-but-one",
        ),
    ],
)
def test_deleting_an_entry_keeps_the_layout(
    source: bytes, path: list[Any], expected: bytes
) -> None:
    """A deleted entry takes its own lines along, and no others change."""
    doc = edits.load(source)
    del edits.container_at(doc, tuple(path[:-1]))[path[-1]]
    assert doc.to_yaml() == expected


def test_deleting_entries_next_to_each_other() -> None:
    """Each takes its own lines along, from wherever the other left off."""
    doc = edits.load(b"a: 1\n\nb: 2\n\nc:  3\nd: 4\n")
    del doc["b"]
    del doc["a"]
    del doc["d"]
    assert doc.to_yaml() == b"\nc:  3\n"


def test_deleting_from_one_document_of_a_stream() -> None:
    """The others are copied as they are, around it."""
    doc = edits.load(b"a: {?  x: 1}\n---\nb: 2\nc:\t3\nd: 4\n")
    del doc[1]["c"]
    assert doc.to_yaml() == b"a: {?  x: 1}\n---\nb: 2\nd: 4\n"


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"a: |\n  x\nb: 2\nc: 3\n    ",
            {"a": "x\n"},
            id="block-text-above-blanks-the-file-ends-in",
        ),
        pytest.param(
            b"a: |\n  x\nb: 2\nc: 3\n    \nd: 4\n",
            {"a": "x\n", "d": 4},
            id="block-text-above-a-line-of-blanks",
        ),
    ],
)
def test_deleting_entries_below_a_block_text(
    source: bytes, expected: dict[str, Any]
) -> None:
    """The text keeps its value, whichever of the entries below it goes first."""
    for first, second in (("b", "c"), ("c", "b")):
        doc = edits.load(source)
        del doc[first]
        del doc[second]
        output = doc.to_yaml()
        assert yamlrocks.loads(output) == expected, output


@pytest.mark.parametrize("comment", [b"    y # gone\n", b"    y\n    # gone\n"])
def test_deleting_a_replaced_value_takes_the_comments_in_its_text(
    comment: bytes,
) -> None:
    """A comment in the text it replaced belongs to that text, not to the entry below."""
    doc = edits.load(b"a: [x\n" + comment + b"  ]\nb: 2\n")
    doc["a"] = 1
    del doc["a"]
    assert doc.to_yaml() == reemit.emit_from_tree(doc) == b"b: 2\n"


def test_deleting_and_replacing() -> None:
    """Both edits are written into the source."""
    doc = edits.load(b"a: {?  x: 1}\nb: 2\nc:\t3\nd:\n  x: 1\n  y: 2\n")
    del doc["b"]
    doc["c"] = 5
    del doc["d"]["x"]
    assert doc.to_yaml() == b"a: {?  x: 1}\nc:\t5\nd:\n  y: 2\n"


# Each level deletes the entry that holds the level below, after that one lost
# an entry of its own, so every collection keeps the one below in its deleted
# entries, 990 deep. The alias makes every delete copy the document first.
_DELETED_INSIDE_OUT = """
import threading, yamlrocks
depth = 990
lines = ["a: &a 1", "b: *a", "r:"]
for level in range(1, depth + 1):
    lines += ["  " * level + "x: 1", "  " * level + "k:"]
lines += ["  " * (depth + 1) + "x: 1", "  " * (depth + 1) + "y: 2"]
source = "\\n".join(lines) + "\\n"
# An exception in a thread does not fail the process, so the worker reports
# that it got to the end, and only then is the run OK.
finished = []
def work():
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    views = [doc["r"]]
    for _ in range(depth):
        views.append(views[-1]["k"])
    del views[-1]["y"]
    for view in reversed(views[:-1]):
        del view["k"]
    assert doc.to_yaml() == b"a: &a 1\\nb: *a\\nr:\\n  x: 1\\n"
    finished.append(True)
threading.stack_size(256 * 1024)
thread = threading.Thread(target=work)
thread.start()
thread.join()
print("OK" if finished else "FAILED")
"""


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX thread stack sizing")
def test_deleting_inside_out_on_a_small_stack() -> None:
    """Deleted entries that hold deleted entries copy and free on a 256 KB stack."""
    proc = subprocess.run(
        [sys.executable, "-c", _DELETED_INSIDE_OUT], capture_output=True, timeout=60
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    assert proc.stdout.strip() == b"OK"


# A value of about a megabyte, added and deleted again and again. Kept as a
# deleted entry each time, it would take hundreds of megabytes.
_ADDED_AND_DELETED = """
import resource, yamlrocks
doc = yamlrocks.loads(b"a: {?  x: 1}\\nb: 2\\n", option=yamlrocks.OPT_ROUND_TRIP)
def peak():
    return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
doc["tmp"] = list(range(20000))
del doc["tmp"]
before = peak()
for _ in range(200):
    doc["tmp"] = list(range(20000))
    del doc["tmp"]
print(peak() - before)
"""


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX resource usage")
def test_an_added_entry_is_not_kept_once_deleted() -> None:
    """It has no lines in the source to take out, so nothing holds on to it."""
    proc = subprocess.run(
        [sys.executable, "-c", _ADDED_AND_DELETED], capture_output=True, timeout=60
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    # ru_maxrss counts kilobytes on Linux and bytes on macOS.
    grown = int(proc.stdout) // (1024 if sys.platform == "darwin" else 1)
    assert grown < 50_000, f"grew {grown} KB"


def test_deleting_an_added_entry() -> None:
    """A key added and deleted again leaves no trace: the other edits stay in place."""
    doc = edits.load(b"a: {?  x: 1}\nb: 2\nc: 3\n")
    del doc["c"]
    doc["t"] = 1
    del doc["t"]
    assert doc.to_yaml() == b"a: {?  x: 1}\nb: 2\n"


@pytest.mark.parametrize(
    ("source", "key", "expected"),
    [
        pytest.param(
            b"a: |+\n  x\n\nb: 2\nc: 3\n",
            "b",
            {"a": "x\n\n", "c": 3},
            id="after-a-kept-text",
        ),
        pytest.param(
            b"a: |\n  x\n\n     \nb: 2\nc: 3\n",
            "b",
            {"a": "x\n\n   \n", "c": 3},
            id="after-a-line-of-blanks",
        ),
        pytest.param(
            b'a: |\n  x\nb: "2"\n    ',
            "b",
            {"a": "x\n"},
            id="after-blanks-the-file-ends-in",
        ),
        pytest.param(
            b"? a\nb: 2\n: 3\n",
            "b",
            {"a": None, None: 3},
            id="between-a-key-and-its-value",
        ),
        pytest.param(
            b"a: x\n  y # about b\nb: 2\n",
            "a",
            {"b": 2},
            id="a-comment-that-is-not-its-own",
        ),
        pytest.param(
            b"a: |\n \t\nb: 1\n\n      # c\n",
            "b",
            {"a": "\t\n"},
            id="an-indented-comment-below-a-text",
        ),
    ],
)
def test_deleting_where_the_lines_around_would_change(
    source: bytes, key: str, expected: dict[Any, Any]
) -> None:
    """The document is written from its tree then, so what is left reads the same."""
    doc = edits.load(source)
    del doc[key]
    output = doc.to_yaml()
    assert output == reemit.emit_from_tree(doc)
    assert yamlrocks.loads(output) == expected


def test_deleting_below_a_text_keeps_a_comment_in_the_column_of_the_keys() -> None:
    """A comment no further indented than the keys ends the text above it."""
    doc = edits.load(b"a: |\n  x\nb: 1\n\n# about c\nc: 2\n")
    del doc["b"]
    assert doc.to_yaml() == b"a: |\n  x\n\n# about c\nc: 2\n"


@pytest.mark.parametrize("source", [*LAYOUTS, *UNUSUAL_LAYOUTS])
def test_adding_a_key_to_any_layout(source: bytes) -> None:
    """The new key is one new line, and every other line stays as it was."""
    doc = edits.load(source)
    doc["new"] = 5
    output = doc.to_yaml()

    line_break = b"\r\n" if b"\r\n" in source else b"\n"
    if not source.endswith(line_break):
        assert output == source + line_break + b"new: 5"
        return
    added = b"new: 5" + line_break
    assert (line_break + output).count(line_break + added) == 1
    assert output.replace(added, b"", 1) == source


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"a:\n    x: 1\nb:\n    - 1\n",
            b"n:\n    k:\n        - 1\n        - z: 2\n",
            id="four-spaces-and-indented-lists",
        ),
        pytest.param(
            b"a:\n  x: 1\nb:\n- 1\n",
            b"n:\n  k:\n  - 1\n  - z: 2\n",
            id="dashes-in-the-column-of-their-key",
        ),
        pytest.param(
            b"a:\n   x: 1\nb:\n - 1\n",
            b"n:\n   k:\n    - 1\n    - z: 2\n",
            id="odd-steps",
        ),
        pytest.param(
            b"a: 1\nb: [1]\n",
            b"n:\n  k:\n  - 1\n  - z: 2\n",
            id="nothing-to-go-by",
        ),
        pytest.param(
            b"a:\n    nested:\n        - 1\nb:\n- 2\n",
            b"n:\n    k:\n        - 1\n        - z: 2\n",
            id="the-first-in-source-order",
        ),
        pytest.param(
            b"&a k:\n    x: 1\nb:\n    - 1\n",
            b"n:\n    k:\n        - 1\n        - z: 2\n",
            id="past-an-anchored-key",
        ),
        pytest.param(
            b"a: !t\n    - 1\nb:\n    c:\n            - 2\n",
            b"n:\n    k:\n        - 1\n        - z: 2\n",
            id="the-first-ones-count",
        ),
    ],
)
def test_a_new_collection_is_laid_out_like_the_file(
    source: bytes, expected: bytes
) -> None:
    """Its indentation and the column of its dashes follow the first ones in the file."""
    doc = edits.load(source)
    doc["n"] = {"k": [1, {"z": 2}]}
    assert doc.to_yaml() == source + expected
    # Rebuilt from the tree, it is laid out the same way.
    assert reemit.emit_from_tree(doc).endswith(expected)


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"s: &s |+\n  x\n\nz: 0", id="no-final-line-break"),
        pytest.param(b"s: &s |+\n  x\n\nz: 0\n\n# tail\n", id="blank-line-below"),
        pytest.param(b"s: &s |+\n  x\n\nz: 0\n\n", id="blank-line-at-the-end"),
    ],
)
def test_adding_a_kept_text(source: bytes) -> None:
    """A new text that keeps its line breaks gets none more, and loses none."""
    doc = edits.load(source)
    doc["new"] = 0
    doc.node["new"].make_alias("s")
    doc.node["new"].detach()
    assert yamlrocks.loads(doc.to_yaml()) == {"s": "x\n\n", "z": 0, "new": "x\n\n"}


@pytest.mark.parametrize("item", [b"k: ", b"- "])
@pytest.mark.parametrize("second", [False, True])
def test_adding_a_kept_text_with_crlf(item: bytes, second: bool) -> None:
    """A `\\r\\n` text copied from the source keeps its own line breaks, no more."""
    doc = edits.load(b"s: &s\r\n  " + item + b"|+\r\n    x\r\n\r\nz: 0\r\n")
    doc["n"] = 0
    doc.node["n"].make_alias("s")
    doc.node["n"].detach()
    if second:
        doc["m"] = 1
    output = doc.to_yaml()
    assert reemit.data_of(output) == reemit.data_of(reemit.emit_from_tree(doc))
    assert b"\r\r" not in output


@pytest.mark.parametrize(
    "line_break", [b"\n", b"\r\n", b"\r"], ids=["lf", "crlf", "cr"]
)
def test_adding_a_kept_text_is_written_into_the_source(line_break: bytes) -> None:
    """A copied `|+` text is added in any line ending, without rebuilding the rest."""
    source = b"s: &s\n  k: |+\n    x\n\nz: [1,2]\n".replace(b"\n", line_break)
    doc = edits.load(source)
    doc["n"] = 0
    doc.node["n"].make_alias("s")
    doc.node["n"].detach()
    added = b"n:\n  k: |+\n    x\n\n".replace(b"\n", line_break)
    assert doc.to_yaml() == source + added


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"s: &s |\n  x\nz: 0\n    # note\n", id="comment-below"),
        pytest.param(b"s: &s\n  k: |\n    x\nz: 0\n      # note\n", id="nested"),
    ],
)
def test_adding_a_block_text_above_a_comment(source: bytes) -> None:
    """An indented comment below the new text stays a comment."""
    doc = edits.load(source)
    doc["n"] = 0
    doc.node["n"].make_alias("s")
    doc.node["n"].detach()
    output = doc.to_yaml()
    assert yamlrocks.loads(output)["n"] == yamlrocks.loads(source)["s"]


def test_adding_below_a_kept_text_without_its_line_break() -> None:
    """A copy of a `|+` text that ended its file gets no line break added."""
    doc = edits.load(b"a: 1\ns: &s\n  k: |+\n    x")
    doc["n"] = 0
    doc.node["n"].make_alias("s")
    doc.node["n"].detach()
    del doc["s"]
    doc["m"] = 1
    assert yamlrocks.loads(doc.to_yaml()) == {"a": 1, "n": {"k": "x"}, "m": 1}


def test_adding_next_to_other_edits() -> None:
    """Each edit is written into the source, around the others."""
    doc = edits.load(b"a:\t1\nb: 2\nc:\t3\nd: 4\n")
    doc["a"] = 5
    del doc["d"]
    doc["n"] = 1
    doc["m"] = [1, 2]
    assert doc.to_yaml() == b"a:\t5\nb: 2\nc:\t3\nn: 1\nm:\n- 1\n- 2\n"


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
        ),
        pytest.param(
            b"a: 1\r\n",
            [],
            b"a: 1\r\nnew: 5\r\n",
            id="crlf",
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


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b"b: |\n  x\n\nc:  1\n", b"b: 5\n\nc:  1\n", id="clip"),
        pytest.param(b"b: >-\n  x\n\n\nc:  1\n", b"b: 5\n\n\nc:  1\n", id="strip"),
        pytest.param(b"b: |+\n  x\n\nc:  1\n", b"b: 5\nc:  1\n", id="keep"),
        pytest.param(
            b"b: | # note\n  x\nc:  1\n", b"b: 5 # note\nc:  1\n", id="comment"
        ),
        pytest.param(b"b: | \n  x\nc:  1\n", b"b: 5\nc:  1\n", id="trailing-space"),
        pytest.param(b"b: |-\n  x \n\nc: 1\n", b"b: 5\n\nc: 1\n", id="space-in-text"),
        pytest.param(b"b: |\r\n  x\r\nc:  1\r\n", b"b: 5\r\nc:  1\r\n", id="crlf"),
        pytest.param(b"c:  1\nb: |\n  x", b"c:  1\nb: 5", id="no-final-line-break"),
        pytest.param(b"b:\n|\n x\nc:  1\n", b"b:\n  5\nc:  1\n", id="below-its-key"),
    ],
)
def test_replacing_a_block_scalar_takes_its_lines(
    source: bytes, expected: bytes
) -> None:
    """Its text goes; the comment on its first line and blank lines below it stay."""
    doc = edits.load(source)
    doc["b"] = 5
    assert doc.to_yaml() == expected


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(b"b:\nc:  1\n", ["b"], b"b: 5\nc:  1\n", id="key"),
        pytest.param(b"b: \nc:  1\n", ["b"], b"b: 5\nc:  1\n", id="trailing-space"),
        pytest.param(b"b:  # n\nc:  1\n", ["b"], b"b: 5  # n\nc:  1\n", id="comment"),
        pytest.param(b"b: !t\nc:  1\n", ["b"], b"b: !t 5\nc:  1\n", id="tag"),
        pytest.param(b"-\n-  1\n", [0], b"- 5\n-  1\n", id="item"),
        pytest.param(b"- &a\n-  1\n", [0], b"- &a 5\n-  1\n", id="anchored-item"),
        pytest.param(b"{b: , c:  1}\n", ["b"], b"{b: 5, c:  1}\n", id="flow"),
        pytest.param(b"{b: !t , c:  1}", ["b"], b"{b: !t 5, c:  1}", id="tag-in-flow"),
        pytest.param(b"b:\r\nc:  1\r\n", ["b"], b"b: 5\r\nc:  1\r\n", id="crlf"),
    ],
)
def test_giving_an_empty_entry_a_value(
    source: bytes, path: list[str | int], expected: bytes
) -> None:
    """A value goes where one was left out, ahead of a comment there."""
    doc = edits.load(source)
    edits.node_at(doc, tuple(path)).value = 5
    assert doc.to_yaml() == expected


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(b"b: 2\nc:  1\n", ["b"], b"b:\nc:  1\n", id="key"),
        pytest.param(b"b: !t 2 # n\nc:  1", ["b"], b"b: !t # n\nc:  1", id="tag"),
        pytest.param(b"-  2\n-  1\n", [0], b"-\n-  1\n", id="item"),
        pytest.param(b"{b: 2,c:  1}\n", ["b"], b"{b: null,c:  1}\n", id="flow"),
        pytest.param(b"[!t 2, 1]\n", [0], b"[!t , 1]\n", id="tag-in-flow"),
        pytest.param(b"b: |\n  x\nc:  1\n", ["b"], b"b:\nc:  1\n", id="block-scalar"),
        pytest.param(b"b:\n    x: 1\nc:  1\n", ["b"], b"b:\nc:  1\n", id="mapping"),
    ],
)
def test_emptying_an_entry(
    source: bytes, path: list[str | int], expected: bytes
) -> None:
    """`None` is written as nothing, and leaves no blanks behind."""
    doc = edits.load(source)
    edits.node_at(doc, tuple(path)).value = None
    assert doc.to_yaml() == expected


@pytest.mark.parametrize(
    ("source", "path", "value", "expected"),
    [
        pytest.param(
            b"c:  1\nb: 2 # n\nd:  1\n",
            ["b"],
            {"x": [1]},
            b"c:  1\nb: # n\n  x:\n  - 1\nd:  1\n",
            id="scalar-to-mapping",
        ),
        pytest.param(
            b"b:\n    x: 1\n    y: 2 # gone\n\n# about c\nc:  1\n",
            ["b"],
            5,
            b"b: 5\n\n# about c\nc:  1\n",
            id="mapping-to-scalar",
        ),
        pytest.param(
            b"b:\n  - 1\n  - |\n    x\n\nc:  1\n",
            ["b"],
            [7],
            b"b:\n- 7\n\nc:  1\n",
            id="sequence-to-sequence",
        ),
        pytest.param(
            b"b: | # n\n  x\nc:  1\n",
            ["b"],
            [7],
            b"b: # n\n- 7\nc:  1\n",
            id="block-scalar-to-sequence",
        ),
        pytest.param(
            b"b: [1, # one\n  2] # n\nc:  1\n",
            ["b"],
            [7],
            b"b: # n\n- 7\nc:  1\n",
            id="flow-with-comments-to-sequence",
        ),
        pytest.param(
            b"b: {x: [1,2],y:  1}\n",
            ["b", "x"],
            [7, {"k": 8}],
            b"b: {x: [7, {k: 8}],y:  1}\n",
            id="inside-a-flow-collection",
        ),
        pytest.param(
            b"[b]: # n\n  - 1\nc:  1\n",
            [("b",)],
            [7],
            b"[b]: # n\n- 7\nc:  1\n",
            id="comment-behind-a-collection-key",
        ),
        pytest.param(
            b"b: &a#b 1 # n\nc:  1\n",
            ["b"],
            [7],
            b"b: &a#b # n\n- 7\nc:  1\n",
            id="number-sign-in-an-anchor",
        ),
        pytest.param(
            b"-  1\n- - 2\n  -  3\n",
            [1, 0],
            {"x": 1, "y": 2},
            b"-  1\n- - x: 1\n    y: 2\n  -  3\n",
            id="item-of-a-nested-sequence",
        ),
        pytest.param(
            b"k:\n   - &a\n     x: 1\n   -  2\n",
            ["k", 0],
            [7],
            b"k:\n   - &a\n     - 7\n   -  2\n",
            id="anchored-item",
        ),
        pytest.param(
            b"\xef\xbb\xbf- 1\r\n-  2\r\n",
            [0],
            {"x": 1, "y": 2},
            b"\xef\xbb\xbf- x: 1\r\n  y: 2\r\n-  2\r\n",
            id="crlf-below-a-byte-order-mark",
        ),
        pytest.param(
            b"c:  1\nb: 2", ["b"], [1, 2], b"c:  1\nb:\n- 1\n- 2", id="no-line-break"
        ),
    ],
)
def test_replacing_a_collection_or_by_one(
    source: bytes, path: list[Any], value: Any, expected: bytes
) -> None:
    """The entry is laid out anew, over the lines of the old value only."""
    doc = edits.load(source)
    edits.node_at(doc, tuple(path)).value = value
    assert doc.to_yaml() == expected


@pytest.mark.parametrize(
    ("source", "value", "expected"),
    [
        (b"{a:[],b:  1}\n", 5, b"{a: 5,b:  1}\n"),
        (b"{a:{x: 1},b:  1}\n", "x", b"{a: x,b:  1}\n"),
        (b"{a:[],b:  1}\n", None, b"{a: null,b:  1}\n"),
        (b"{a:[],b:  1}\n", [5], b"{a:[5],b:  1}\n"),
        (b'{"a":[],b:  1}\n', 5, b'{"a":5,b:  1}\n'),
        (b'{"a":"x",b:  1}\n', 5, b'{"a":5,b:  1}\n'),
    ],
)
def test_a_value_right_behind_its_key(
    source: bytes, value: Any, expected: bytes
) -> None:
    """A scalar gets a space where it would otherwise become part of the key."""
    doc = edits.load(source)
    doc["a"] = value
    assert doc.to_yaml() == expected


@pytest.mark.parametrize(
    ("source", "key", "value", "expected"),
    [
        pytest.param(
            b"a:\n  # n\n  x: 1\nb:  2\n",
            "a",
            3,
            b"a:\n  # n\n  3\nb:  2\n",
            id="scalar-for-a-mapping",
        ),
        pytest.param(
            b"a:\n# n\n- 1 # o\nb:  2\n",
            "a",
            3,
            b"a:\n# n\n  3\nb:  2\n",
            id="scalar-for-a-list-below-its-key",
        ),
        pytest.param(
            b"a:\n  # n\n  x: 1\nb:  2\n",
            "a",
            None,
            b"a:\n  # n\nb:  2\n",
            id="nothing-for-a-mapping",
        ),
        pytest.param(
            b"a:\n  # n\n  x\nb:  2\n",
            "a",
            None,
            b"a:\n  # n\nb:  2\n",
            id="nothing-for-a-scalar",
        ),
        pytest.param(
            b"a:\r  # n\r  x: 1\rb:  2\r",
            "a",
            3,
            b"a:\r  # n\r  3\rb:  2\r",
            id="lone-carriage-returns",
        ),
        pytest.param(
            b"-\n  # n\n  x: 1\n-  2\n",
            0,
            3,
            b"-\n  # n\n  3\n-  2\n",
            id="in-a-list",
        ),
        pytest.param(
            b"a:  # n\n\n    # o\n  x: 1\nb:  2\n",
            "a",
            {"y": 3},
            b"a:  # n\n\n    # o\n  y: 3\nb:  2\n",
            id="mapping-for-a-mapping",
        ),
    ],
)
def test_lines_between_a_key_and_its_value_stay(
    source: bytes, key: str | int, value: Any, expected: bytes
) -> None:
    """Comments and blank lines ahead of the old value are not part of it."""
    doc = edits.load(source)
    doc[key] = value
    assert doc.to_yaml() == expected


def test_replacing_a_pair_whose_key_has_a_tag() -> None:
    """The tag goes with the key, and does not end up on the new value."""
    doc = edits.load(b"[!!str k: v, a]\n")
    doc[0] = 2
    assert doc.to_yaml() == b"[2, a]\n"


def test_a_header_comment_keeps_the_blanks_behind_it() -> None:
    """Text behind the comment of a block scalar is outside the value."""
    doc = edits.load(b"a: | # n  \n  x\nb:  2\n")
    doc["a"] = 3
    assert doc.to_yaml() == b"a: 3 # n  \nb:  2\n"


def test_the_line_break_behind_the_old_value_stays() -> None:
    """Also in a file that mixes the two kinds."""
    doc = edits.load(b"a: 1\nb: 2\r\n")
    doc["b"] = {"k": 3}
    assert doc.to_yaml() == b"a: 1\nb:\n  k: 3\r\n"


def test_a_kept_text_takes_its_blank_lines_along() -> None:
    """Also when it was deleted from the old value first."""
    doc = edits.load(b"b:\n  i:\n    k: |+\n      x\n\nc:  1\n")
    del doc["b"]["i"]["k"]
    doc["b"] = 5
    assert doc.to_yaml() == b"b: 5\nc:  1\n"


@pytest.mark.parametrize(
    "source",
    [
        b"a: &s |+\n  x\n\nb: 1",
        b"a: &s |+\n  x\n\nb: 1\n\n\nc: 1\n",
        b"a: &s |\n  x\nb: 1",
    ],
)
def test_a_copied_text_keeps_its_line_breaks(source: bytes) -> None:
    """A text at the end of the new value does not read on into the source."""
    doc = edits.load(source)
    doc["b"] = {"k": 0}
    doc.node["b"]["k"].make_alias("s")
    doc.node["b"]["k"].detach()

    text = doc["a"]
    assert yamlrocks.loads(doc.to_yaml())["b"] == {"k": text}


def test_a_copied_text_keeps_its_carriage_returns() -> None:
    """Its lines already end the way those of the source do."""
    doc = edits.load(b"a: &s {q: 'x\r\n  y'}\r\nb: 1\r\n")
    doc["b"] = [0]
    doc.node["b"][0].make_alias("s")
    doc.node["b"][0].detach()
    assert doc.to_yaml() == (b"a: &s {q: 'x\r\n  y'}\r\nb:\r\n- {q: 'x\r\n  y'}\r\n")


def test_several_values_replaced() -> None:
    """Each goes in its own place, and one replaced twice is written once."""
    doc = edits.load(b"a:\t1\n---\nb: {x: 1,y: 2}\nc:\n    - 1\n")
    doc[1]["c"] = {"k": 1}
    doc[1]["c"] = 5
    doc[1]["b"]["y"] = [1]
    doc[0]["a"] = "x"
    assert doc.to_yaml() == b"a:\tx\n---\nb: {x: 1,y: [1]}\nc: 5\n"


@pytest.mark.parametrize("lead", [b"", b"\xef\xbb\xbf"])
def test_a_document_of_a_stream_on_its_own(lead: bytes) -> None:
    """Each document `loads_all` gives holds its own part of the source."""
    source = lead + b"a:\t1\n---\nb:\nc : [1,2]  # n\nd: |\n  x\n---\n-  - 1\n"
    docs = yamlrocks.loads_all(source, option=yamlrocks.OPT_ROUND_TRIP)
    docs[0]["a"] = 5
    docs[1]["b"] = 5
    docs[1]["c"][1] = 5
    docs[1]["d"] = [5]
    docs[2][0][0] = {"k": 5}

    assert docs[0].to_yaml() == lead + b"a:\t5\n"
    assert docs[1].to_yaml() == b"---\nb: 5\nc : [1,5]  # n\nd:\n- 5\n"
    assert docs[2].to_yaml() == b"---\n-  - k: 5\n"


def test_an_indented_document_of_a_stream_on_its_own() -> None:
    """It keeps the indentation of its first line, with and without an edit."""
    source = b"a: 1\n...\n  b: 1\n  c: 2\n"
    first, second = yamlrocks.loads_all(source, option=yamlrocks.OPT_ROUND_TRIP)
    assert first.to_yaml() + second.to_yaml() == source
    assert second.to_yaml() == b"  b: 1\n  c: 2\n"

    second["b"] = 5
    assert second.to_yaml() == b"  b: 5\n  c: 2\n"


def test_replacing_a_value_around_a_replaced_one() -> None:
    """The text taken over is the source's, whatever was replaced inside it before."""
    doc = edits.load(b"b:\n- |+\n  x\n\n\nc:  1\n")
    doc["b"][0] = 9
    doc["b"] = 5
    assert doc.to_yaml() == b"b: 5\nc:  1\n"


def test_editing_a_new_value() -> None:
    """Keys added to a value that took the place of another are written with it."""
    doc = edits.load(b"a: {?  x: 1}\nb: 2\nc: {?  x: 1}\n")
    doc["b"] = {}
    doc["b"]["x"] = 1
    doc["b"]["x"] = 2
    assert doc.to_yaml() == b"a: {?  x: 1}\nb:\n  x: 2\nc: {?  x: 1}\n"


@pytest.mark.parametrize("replace_first", [True, False])
def test_a_comment_next_to_a_replaced_value(replace_first: bool) -> None:
    """The whole document is written from its tree then, with both edits."""
    doc = edits.load(b"a: {?  x: 1}\nb: 2\nc: 3\n")
    if replace_first:
        doc["a"] = 5
    doc.node["a"].comment = "n"
    doc["a"] = 5
    doc["b"] = 6

    expected = edits.load(b"a: 5\nb: 6\nc: 3\n")
    expected.node["a"].comment = "n"
    assert doc.to_yaml() == expected.to_yaml()


@pytest.mark.parametrize("replace_first", [True, False])
def test_an_anchor_next_to_a_replaced_value(replace_first: bool) -> None:
    """The replaced value knows the anchor the source holds, so the anchor is written in."""
    doc = edits.load(b"a:\t1\nb: 2\nc: 3\n")
    if replace_first:
        doc["a"] = 5
    doc.node["a"].anchor = "n"
    doc["a"] = 5
    doc["b"] = 6
    assert doc.to_yaml() == b"a:\t&n 5\nb: 6\nc: 3\n"


# -- Items added to a block sequence --------------------------------------------
#
# Every source ends in `k: {?  x: 1}`, which a rebuild from the tree writes with
# one space behind its `?`: the line still being there shows the item went into
# the source.

ITEMS = b"s:\n  - a   # one\n\n  # about b\n  - b\nk: {?  x: 1}\n"


def _sequence_at(doc: Any, path: tuple[Any, ...]) -> Any:
    for step in path:
        doc = doc[step]
    return doc


@pytest.mark.parametrize(
    ("source", "path", "edit", "expected"),
    [
        pytest.param(
            ITEMS,
            ("s",),
            lambda seq: seq.append("c"),
            b"s:\n  - a   # one\n\n  # about b\n  - b\n  - c\nk: {?  x: 1}\n",
            id="appended-to-an-indented-list",
        ),
        pytest.param(
            b"s:\n- a\n- b   # bee\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.append("c"),
            b"s:\n- a\n- b   # bee\n- c\nk: {?  x: 1}\n",
            id="appended-to-a-list-in-the-column-of-its-key",
        ),
        pytest.param(
            ITEMS,
            ("s",),
            lambda seq: seq.insert(1, "c"),
            b"s:\n  - a   # one\n  - c\n\n  # about b\n  - b\nk: {?  x: 1}\n",
            id="inserted-above-the-comment-and-blank-line-of-the-next",
        ),
        pytest.param(
            ITEMS,
            ("s",),
            lambda seq: seq.insert(0, "c"),
            b"s:\n  - c\n  - a   # one\n\n  # about b\n  - b\nk: {?  x: 1}\n",
            id="inserted-first",
        ),
        pytest.param(
            b"# top\ns:\n\n  # about a\n  - a\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.insert(0, "c"),
            b"# top\ns:\n\n  # about a\n  - c\n  - a\nk: {?  x: 1}\n",
            id="inserted-first-below-the-lines-above-the-old-first",
        ),
        pytest.param(
            ITEMS,
            ("s",),
            lambda seq: seq.insert(-1, "c"),
            b"s:\n  - a   # one\n  - c\n\n  # about b\n  - b\nk: {?  x: 1}\n",
            id="inserted-at-a-negative-index",
        ),
        pytest.param(
            ITEMS,
            ("s",),
            lambda seq: seq.extend(["c", {"d": 1, "e": [1, 2]}]),
            b"s:\n  - a   # one\n\n  # about b\n  - b\n  - c\n  - d: 1\n"
            b"    e:\n      - 1\n      - 2\nk: {?  x: 1}\n",
            id="extended-with-a-collection-laid-out-like-the-list",
        ),
        pytest.param(
            b"s:\n  - |\n    text\n  - b\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.insert(1, "c"),
            b"s:\n  - |\n    text\n  - c\n  - b\nk: {?  x: 1}\n",
            id="below-a-block-text",
        ),
        pytest.param(
            b"s:\n  - a\n  # end of s\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.append("c"),
            b"s:\n  - a\n  - c\n  # end of s\nk: {?  x: 1}\n",
            id="above-a-comment-at-the-end",
        ),
        pytest.param(
            b"s:\n  - name: x\n    list:\n      - 1\n  - name: y\nk: {?  x: 1}\n",
            ("s", 0, "list"),
            lambda seq: seq.append(2),
            b"s:\n  - name: x\n    list:\n      - 1\n      - 2\n  - name: y\nk: {?  x: 1}\n",
            id="in-the-mapping-of-an-item",
        ),
        pytest.param(
            b"s:\n- - a\n- b\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.insert(1, "c"),
            b"s:\n- - a\n- c\n- b\nk: {?  x: 1}\n",
            id="below-a-list-on-the-line-of-its-dash",
        ),
        pytest.param(
            b"s:\n- - a\n- b\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.insert(0, "c"),
            b"s:\n- c\n- - a\n- b\nk: {?  x: 1}\n",
            id="above-a-list-on-the-line-of-its-dash",
        ),
        pytest.param(
            b"k: {?  x: 1}\ns:\n  - a",
            ("s",),
            lambda seq: seq.append("c"),
            b"k: {?  x: 1}\ns:\n  - a\n  - c",
            id="no-final-line-break",
        ),
        pytest.param(
            b"s:\n  - a\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: (seq.pop(), seq.append("c")),
            b"s:\n  - c\nk: {?  x: 1}\n",
            id="appended-to-an-emptied-list",
        ),
        pytest.param(
            ITEMS,
            ("s",),
            lambda seq: seq.pop(),
            b"s:\n  - a   # one\nk: {?  x: 1}\n",
            id="last-popped",
        ),
        pytest.param(
            ITEMS,
            ("s",),
            lambda seq: seq.pop(0),
            b"s:\n  # about b\n  - b\nk: {?  x: 1}\n",
            id="first-popped",
        ),
    ],
)
def test_an_item_is_written_into_the_list(
    source: bytes,
    path: tuple[Any, ...],
    edit: Callable[[Any], Any],
    expected: bytes,
) -> None:
    """A new item is a new line in the column of the dashes; the rest stays."""
    doc = edits.load(source)
    edit(_sequence_at(doc, path))
    output = doc.to_yaml()
    assert output == expected
    assert reemit.data_of(output) == reemit.data_of(reemit.emit_from_tree(doc))


@pytest.mark.parametrize(
    "line_break", [b"\n", b"\r\n", b"\r"], ids=["lf", "crlf", "cr"]
)
@pytest.mark.parametrize("index", [0, 1, 2])
def test_an_item_is_written_in_the_line_ending_of_the_file(
    line_break: bytes, index: int
) -> None:
    """The new line ends like the lines of the file, wherever it goes."""
    source = b"s:\n  - a\n  - b\nk: {?  x: 1}\n".replace(b"\n", line_break)
    doc = edits.load(source)
    doc["s"].insert(index, {"c": [1]})

    lines = [b"s:", b"  - a", b"  - b", b"k: {?  x: 1}", b""]
    lines[1 + index : 1 + index] = [b"  - c:", b"      - 1"]
    assert doc.to_yaml() == line_break.join(lines)


def test_a_document_that_is_a_list() -> None:
    """Items go into a document whose root is the list, above or below the others."""
    doc = edits.load(b"# head\n\n- a   # one\n- b\n")
    doc.insert(0, "first")
    doc.append("last")
    assert doc.to_yaml() == b"# head\n\n- first\n- a   # one\n- b\n- last\n"
    assert doc.pop(1) == "a"
    assert doc.to_yaml() == b"# head\n\n- first\n- b\n- last\n"


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda seq: (seq.append("c"), seq.pop()),
            ITEMS,
            id="appended-and-popped",
        ),
        pytest.param(
            lambda seq: (seq.insert(1, "c"), seq.__delitem__(1)),
            ITEMS,
            id="inserted-and-deleted",
        ),
        pytest.param(
            lambda seq: (seq.append("c"), seq.append("d")),
            b"s:\n  - a   # one\n\n  # about b\n  - b\n  - c\n  - d\nk: {?  x: 1}\n",
            id="appended-twice",
        ),
        pytest.param(
            lambda seq: (seq.insert(0, "c"), seq.insert(0, "d")),
            b"s:\n  - d\n  - c\n  - a   # one\n\n  # about b\n  - b\nk: {?  x: 1}\n",
            id="inserted-first-twice",
        ),
        pytest.param(
            lambda seq: (seq.insert(1, "c"), seq.__setitem__(1, {"x": 1})),
            b"s:\n  - a   # one\n  - x: 1\n\n  # about b\n  - b\nk: {?  x: 1}\n",
            id="inserted-and-replaced",
        ),
        pytest.param(
            lambda seq: (seq.__delitem__(1), seq.insert(1, "c")),
            b"s:\n  - a   # one\n  - c\nk: {?  x: 1}\n",
            id="deleted-and-inserted-in-its-place",
        ),
        pytest.param(
            lambda seq: (seq.__delitem__(0), seq.insert(0, "c")),
            b"s:\n  - c\n\n  # about b\n  - b\nk: {?  x: 1}\n",
            id="first-deleted-and-inserted-in-its-place",
        ),
        pytest.param(
            lambda seq: (seq.insert(0, "c"), seq.pop(1)),
            b"s:\n  - c\n\n  # about b\n  - b\nk: {?  x: 1}\n",
            id="inserted-first-and-the-old-first-popped",
        ),
        pytest.param(
            lambda seq: (seq.pop(), seq.append("c")),
            b"s:\n  - a   # one\n  - c\nk: {?  x: 1}\n",
            id="appended-after-popping-the-last",
        ),
        pytest.param(
            lambda seq: (seq.append({"x": 1}), seq[2].__setitem__("y", 2)),
            b"s:\n  - a   # one\n\n  # about b\n  - b\n  - x: 1\n    y: 2\nk: {?  x: 1}\n",
            id="key-added-to-a-new-item",
        ),
        pytest.param(
            lambda seq: (seq.append([1]), seq[2].append(2)),
            b"s:\n  - a   # one\n\n  # about b\n  - b\n  -\n    - 1\n    - 2\nk: {?  x: 1}\n",
            id="appended-to-a-new-item",
        ),
    ],
)
def test_items_added_next_to_other_edits(
    edit: Callable[[Any], Any], expected: bytes
) -> None:
    """Edits around and on a new item are all written into the source."""
    doc = edits.load(ITEMS)
    edit(doc["s"])
    output = doc.to_yaml()
    assert output == expected
    assert reemit.data_of(output) == reemit.data_of(reemit.emit_from_tree(doc))


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda node: setattr(node, "comment", "new"),
            b"  - c # new\n",
            id="comment",
        ),
        pytest.param(
            lambda node: setattr(node, "comment_before", "new"),
            b"  # new\n  - c\n",
            id="comment-above",
        ),
        pytest.param(
            lambda node: setattr(node, "anchor", "an"), b"  - &an c\n", id="anchor"
        ),
    ],
)
def test_a_new_item_given_a_comment_or_anchor(
    edit: Callable[[Any], Any], expected: bytes
) -> None:
    """What is set on a new item is written with it, into the source."""
    doc = edits.load(ITEMS)
    doc["s"].append("c")
    edit(doc.node["s"][2])
    assert doc.to_yaml() == ITEMS.replace(b"k:", expected + b"k:")


ALIASED = b"base: &x {v: 1}\ns:\n  - a   # one\n  - b\nk: {?  x: 1}\n"


@pytest.mark.parametrize(
    ("detach", "expected"),
    [
        pytest.param(False, b"  - *x\n", id="alias"),
        pytest.param(True, b"  - {v: 1}\n", id="detached-copy"),
    ],
)
def test_a_new_item_made_an_alias(detach: bool, expected: bytes) -> None:
    """A new item turned into an alias, or its copy, is written into the source."""
    doc = edits.load(ALIASED)
    doc["s"].append(0)
    doc.node["s"][2].make_alias("x")
    if detach:
        doc.node["s"][2].detach()
    assert doc.to_yaml() == ALIASED.replace(b"k:", expected + b"k:")

    # Popped again, the source is back as it was.
    doc["s"].pop()
    assert doc.to_yaml() == ALIASED


@pytest.mark.parametrize("header", ["|", "|+", "|-", ">", ">+", ">-"])
@pytest.mark.parametrize(
    "gap",
    [b"\n", b"  \n", b"      # c\n", b"\n      # c\n", b""],
    ids=["blank", "spaces", "indented-comment", "blank-and-comment", "none"],
)
@pytest.mark.parametrize(
    ("edit", "at"),
    [
        pytest.param(lambda seq: seq.insert(1, 0), 1, id="below-an-item"),
        pytest.param(lambda seq: seq.insert(0, 0), 0, id="first"),
        pytest.param(
            lambda seq: (seq.pop(0), seq.insert(0, 0)), 0, id="in-a-deleted-place"
        ),
        pytest.param(lambda seq: seq.append(0), 2, id="last"),
    ],
)
def test_a_new_block_text_keeps_the_lines_below_it_out(
    header: str, gap: bytes, edit: Callable[[Any], Any], at: int
) -> None:
    """A new item ending in a block text reads back as itself, whatever lines follow."""
    source = b"base: &x " + header.encode() + b"\n  v\n\ns:\n  - a\n" + gap + b"  - b\n"
    for detach in (False, True):
        doc = edits.load(source)
        edit(doc["s"])
        doc.node["s"][at].make_alias("x")
        if detach:
            doc.node["s"][at].detach()
        assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize("gap", [b"\n", b"      # c\n"], ids=["blank", "comment"])
def test_a_new_text_over_lines_reads_back_as_itself(gap: bytes) -> None:
    """A new string over several lines, in any place, reads back as the string it is."""
    source = b"s:\n  - a\n" + gap + b"  - b\n"
    for edit in (
        lambda seq: seq.insert(1, "x\ny\n\n"),
        lambda seq: seq.insert(0, "x\ny\n\n"),
        lambda seq: (seq.pop(0), seq.insert(0, "x\ny\n\n")),
        lambda seq: seq.append("x\ny\n\n"),
    ):
        doc = edits.load(source)
        edit(doc["s"])
        assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "edit"),
    [
        pytest.param(
            b"s: [a, # about a\n  b]\nk: {?  x: 1}\n",
            lambda seq: seq.pop(),
            id="flow-list-item-next-to-a-comment-of-another",
        ),
        pytest.param(
            b"s:\n  - |+\n    x\n\n  - b\nk: {?  x: 1}\n",
            lambda seq: seq.insert(1, "c"),
            id="below-a-kept-text",
        ),
        pytest.param(
            b"s:\n  - b\n  - |+\n    x\n\nk: {?  x: 1}\n",
            lambda seq: seq.append("c"),
            id="below-a-kept-text-at-the-end",
        ),
    ],
)
def test_an_item_the_source_has_no_place_for(
    source: bytes, edit: Callable[[Any], Any]
) -> None:
    """Without a place in the source the document is written from its tree."""
    doc = edits.load(source)
    edit(doc["s"])
    output = doc.to_yaml()
    assert output == reemit.emit_from_tree(doc)
    assert b"k: {?  x: 1}" not in output
    assert yamlrocks.loads(output) == doc.to_dict()


# -- Keys inserted into a block mapping ----------------------------------------
#
# Every source ends in `k: {?  x: 1}` again: still there, the key went into the
# source.

PAIRS = b"m:\n  a: 1   # one\n\n  # about b\n  b: 2\nk: {?  x: 1}\n"


@pytest.mark.parametrize(
    ("source", "path", "edit", "expected"),
    [
        pytest.param(
            PAIRS,
            ("m",),
            lambda m: m.insert("n", 9, after="a"),
            b"m:\n  a: 1   # one\n  n: 9\n\n  # about b\n  b: 2\nk: {?  x: 1}\n",
            id="after-a-key",
        ),
        pytest.param(
            PAIRS,
            ("m",),
            lambda m: m.insert("n", 9, before="b"),
            b"m:\n  a: 1   # one\n  n: 9\n\n  # about b\n  b: 2\nk: {?  x: 1}\n",
            id="before-a-key-is-after-the-one-above",
        ),
        pytest.param(
            PAIRS,
            ("m",),
            lambda m: m.insert("n", 9, after="b"),
            b"m:\n  a: 1   # one\n\n  # about b\n  b: 2\n  n: 9\nk: {?  x: 1}\n",
            id="after-the-last",
        ),
        pytest.param(
            PAIRS,
            ("m",),
            lambda m: m.insert("n", 9, before="a"),
            b"m:\n  n: 9\n  a: 1   # one\n\n  # about b\n  b: 2\nk: {?  x: 1}\n",
            id="before-the-first",
        ),
        pytest.param(
            b"# top\nm:\n\n  # about a\n  a: 1\nk: {?  x: 1}\n",
            ("m",),
            lambda m: m.insert("n", 9, before="a"),
            b"# top\nm:\n\n  # about a\n  n: 9\n  a: 1\nk: {?  x: 1}\n",
            id="before-the-first-below-the-lines-above-it",
        ),
        pytest.param(
            PAIRS,
            ("m",),
            lambda m: m.insert("n", {"x": [1, 2]}, after="a"),
            b"m:\n  a: 1   # one\n  n:\n    x:\n    - 1\n    - 2\n\n  # about b\n"
            b"  b: 2\nk: {?  x: 1}\n",
            id="a-collection",
        ),
        pytest.param(
            b"s:\n  - a: 1\n    b: 2\nk: {?  x: 1}\n",
            ("s", 0),
            lambda m: m.insert("n", 9, before="a"),
            b"s:\n  - n: 9\n    a: 1\n    b: 2\nk: {?  x: 1}\n",
            id="first-takes-the-dash-line",
        ),
        pytest.param(
            b"s:\n  - &x a: 1\n    b: 2\nk: {?  x: 1}\n",
            ("s", 0),
            lambda m: m.insert("n", 9, before="a"),
            b"s:\n  - n: 9\n    &x a: 1\n    b: 2\nk: {?  x: 1}\n",
            id="first-takes-the-dash-line-from-an-anchored-key",
        ),
        pytest.param(
            b"s:\n- - a: 1\nk: {?  x: 1}\n",
            ("s", 0, 0),
            lambda m: m.insert("n", 9, before="a"),
            b"s:\n- - n: 9\n    a: 1\nk: {?  x: 1}\n",
            id="first-takes-a-line-of-two-dashes",
        ),
        pytest.param(
            b"s:\n  - a: 1\n    b: 2\nk: {?  x: 1}\n",
            ("s", 0),
            lambda m: m.insert("n", 9, after="a"),
            b"s:\n  - a: 1\n    n: 9\n    b: 2\nk: {?  x: 1}\n",
            id="below-the-dash-line",
        ),
        pytest.param(
            b"m:\n  a: |\n    text\n      # not a comment\n    # comment\n  b: 2\nk: {?  x: 1}\n",
            ("m",),
            lambda m: m.insert("n", 9, after="a"),
            b"m:\n  a: |\n    text\n      # not a comment\n    # comment\n  n: 9\n"
            b"  b: 2\nk: {?  x: 1}\n",
            id="below-a-block-text-and-the-deeper-lines-under-it",
        ),
        pytest.param(
            b"m:\n  a: one\n    two\n  b: 2\nk: {?  x: 1}\n",
            ("m",),
            lambda m: m.insert("n", 9, after="a"),
            b"m:\n  a: one\n    two\n  n: 9\n  b: 2\nk: {?  x: 1}\n",
            id="below-a-plain-text-over-lines",
        ),
        pytest.param(
            b"m:\n  a:\n  b: 2\nk: {?  x: 1}\n",
            ("m",),
            lambda m: m.insert("n", 9, after="a"),
            b"m:\n  a:\n  n: 9\n  b: 2\nk: {?  x: 1}\n",
            id="below-an-empty-value",
        ),
        pytest.param(
            b"m:\n  a: 1\n  b: |+\n    x\n\nk: {?  x: 1}\n",
            ("m",),
            lambda m: m.insert("n", 9, after="a"),
            b"m:\n  a: 1\n  n: 9\n  b: |+\n    x\n\nk: {?  x: 1}\n",
            id="above-a-kept-text",
        ),
        pytest.param(
            b"m:\n  a: 1\n  # end of m\nk: {?  x: 1}\n",
            ("m",),
            lambda m: m.insert("n", 9, after="a"),
            b"m:\n  a: 1\n  n: 9\n  # end of m\nk: {?  x: 1}\n",
            id="above-a-comment-at-the-end",
        ),
        pytest.param(
            b"k: {?  x: 1}\nm:\n  a: 1",
            ("m",),
            lambda m: m.insert("n", 9, after="a"),
            b"k: {?  x: 1}\nm:\n  a: 1\n  n: 9",
            id="no-final-line-break",
        ),
        pytest.param(
            b"# head\n\na: 1\nk: {?  x: 1}\n",
            (),
            lambda m: m.insert("n", 9, before="a"),
            b"# head\n\nn: 9\na: 1\nk: {?  x: 1}\n",
            id="first-of-a-document",
        ),
        pytest.param(
            b"--- # c\na: 1\nk: {?  x: 1}\n",
            (),
            lambda m: m.insert("n", 9, before="a"),
            b"--- # c\nn: 9\na: 1\nk: {?  x: 1}\n",
            id="first-below-the-document-start",
        ),
        pytest.param(
            b"a: 1\nk: {?  x: 1}\n...\n",
            (),
            lambda m: m.insert("n", 9, after="k"),
            b"a: 1\nk: {?  x: 1}\nn: 9\n...\n",
            id="last-above-the-document-end",
        ),
        pytest.param(
            PAIRS,
            ("m",),
            lambda m: m.insert(None, 9, after="a"),
            b"m:\n  a: 1   # one\n  null: 9\n\n  # about b\n  b: 2\nk: {?  x: 1}\n",
            id="the-null-key",
        ),
        pytest.param(
            PAIRS,
            ("m",),
            lambda m: m.insert("- x: y", "# z", after="a"),
            b'm:\n  a: 1   # one\n  "- x: y": "# z"\n\n  # about b\n  b: 2\nk: {?  x: 1}\n',
            id="a-key-and-value-that-look-like-indicators",
        ),
        pytest.param(
            b"base: &b {x: 1}\nm:\n  <<: *b\n  a: 1\nk: {?  x: 1}\n",
            ("m",),
            lambda m: m.insert("n", 9, before="<<"),
            b"base: &b {x: 1}\nm:\n  n: 9\n  <<: *b\n  a: 1\nk: {?  x: 1}\n",
            id="before-the-merge-key",
        ),
        pytest.param(
            b"m:\n  a: 1\nk: {?  x: 1}\n",
            ("m",),
            lambda m: m.insert("<<", 9, after="a"),
            b'm:\n  a: 1\n  "<<": 9\nk: {?  x: 1}\n',
            id="a-merge-key-string",
        ),
    ],
)
def test_a_key_is_written_into_the_mapping(
    source: bytes,
    path: tuple[Any, ...],
    edit: Callable[[Any], Any],
    expected: bytes,
) -> None:
    """A new key is a new line in the column of the keys; the rest stays."""
    doc = edits.load(source)
    edit(_sequence_at(doc, path))
    output = doc.to_yaml()
    assert output == expected
    assert reemit.data_of(output) == reemit.data_of(reemit.emit_from_tree(doc))


def test_a_key_into_each_document_of_a_stream() -> None:
    """A key goes into its own document, around the markers between them."""
    source = b"a: 1\nk: {?  x: 1}\n...\n---\nb: 2\n"
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    doc[0].insert("n", 9, after="k")
    doc[1].insert("c", 3, before="b")
    assert doc.to_yaml() == b"a: 1\nk: {?  x: 1}\nn: 9\n...\n---\nc: 3\nb: 2\n"


@pytest.mark.parametrize(
    "line_break", [b"\n", b"\r\n", b"\r"], ids=["lf", "crlf", "cr"]
)
@pytest.mark.parametrize("position", [0, 1, 2])
def test_a_key_is_written_in_the_line_ending_of_the_file(
    line_break: bytes, position: int
) -> None:
    """The new lines end like the lines of the file, wherever they go."""
    source = b"m:\n  a: 1\n  b: 2\nk: {?  x: 1}\n".replace(b"\n", line_break)
    doc = edits.load(source)
    neighbour = {"before": "a"} if position == 0 else {"after": "ab"[position - 1]}
    doc["m"].insert("n", {"x": [1]}, **neighbour)

    lines = [b"m:", b"  a: 1", b"  b: 2", b"k: {?  x: 1}", b""]
    lines[1 + position : 1 + position] = [b"  n:", b"    x:", b"    - 1"]
    assert doc.to_yaml() == line_break.join(lines)


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda m: (m.insert("n", 9, after="a"), m.__delitem__("n")),
            PAIRS,
            id="inserted-and-deleted",
        ),
        pytest.param(
            lambda m: (m.insert("n", 9, before="a"), m.__delitem__("n")),
            PAIRS,
            id="inserted-first-and-deleted",
        ),
        pytest.param(
            lambda m: (
                m.insert("n", 9, after="a"),
                m.__setitem__("n", [1]),
                m.__delitem__("n"),
            ),
            PAIRS,
            id="inserted-replaced-and-deleted",
        ),
        pytest.param(
            lambda m: (m.__setitem__("n", 9), m.__delitem__("n")),
            PAIRS,
            id="assigned-and-deleted",
        ),
        pytest.param(
            lambda m: (m.__delitem__("b"), m.insert("n", 9, after="a")),
            b"m:\n  a: 1   # one\n  n: 9\nk: {?  x: 1}\n",
            id="deleted-and-inserted-in-its-place",
        ),
        pytest.param(
            lambda m: (m.__delitem__("a"), m.insert("n", 9, before="b")),
            b"m:\n  n: 9\n\n  # about b\n  b: 2\nk: {?  x: 1}\n",
            id="first-deleted-and-inserted-in-its-place",
        ),
        pytest.param(
            lambda m: (m.insert("n", 9, before="a"), m.__delitem__("a")),
            b"m:\n  n: 9\n\n  # about b\n  b: 2\nk: {?  x: 1}\n",
            id="inserted-first-and-the-old-first-deleted",
        ),
        pytest.param(
            lambda m: (m.insert("n", 9, before="a"), m.insert("o", 8, before="n")),
            b"m:\n  o: 8\n  n: 9\n  a: 1   # one\n\n  # about b\n  b: 2\nk: {?  x: 1}\n",
            id="inserted-first-twice",
        ),
        pytest.param(
            lambda m: (m.insert("n", 9, after="a"), m.insert("o", 8, after="n")),
            b"m:\n  a: 1   # one\n  n: 9\n  o: 8\n\n  # about b\n  b: 2\nk: {?  x: 1}\n",
            id="inserted-next-to-a-new-key",
        ),
        pytest.param(
            lambda m: (
                m.insert("n", {"x": 1}, after="a"),
                m["n"].insert("y", 2, after="x"),
            ),
            b"m:\n  a: 1   # one\n  n:\n    x: 1\n    y: 2\n\n  # about b\n"
            b"  b: 2\nk: {?  x: 1}\n",
            id="inserted-into-a-new-value",
        ),
        pytest.param(
            lambda m: (
                m.insert("n", 9, after="b"),
                m.__delitem__("a"),
                m.__delitem__("b"),
            ),
            b"m:\n  n: 9\nk: {?  x: 1}\n",
            id="every-loaded-key-deleted",
        ),
    ],
)
def test_keys_inserted_next_to_other_edits(
    edit: Callable[[Any], Any], expected: bytes
) -> None:
    """Edits around and on a new key are all written into the source."""
    doc = edits.load(PAIRS)
    edit(doc["m"])
    output = doc.to_yaml()
    assert output == expected
    assert reemit.data_of(output) == reemit.data_of(reemit.emit_from_tree(doc))


ALIASED_PAIRS = b"base: &x {v: 1}\nm:\n  a: 1\n  b: 2\nk: {?  x: 1}\n"


@pytest.mark.parametrize(
    ("detach", "expected"),
    [
        pytest.param(False, b"  n: *x\n", id="alias"),
        pytest.param(True, b"  n: {v: 1}\n", id="detached-copy"),
    ],
)
def test_a_new_key_made_an_alias(detach: bool, expected: bytes) -> None:
    """The value of a new key turned into an alias, or its copy, is written in place."""
    doc = edits.load(ALIASED_PAIRS)
    doc["m"].insert("n", 0, after="a")
    doc.node["m"]["n"].make_alias("x")
    if detach:
        doc.node["m"]["n"].detach()
    assert doc.to_yaml() == ALIASED_PAIRS.replace(b"  b:", expected + b"  b:")

    # Deleted again, the source is back as it was.
    del doc["m"]["n"]
    assert doc.to_yaml() == ALIASED_PAIRS


@pytest.mark.parametrize(
    ("source", "path", "edit"),
    [
        pytest.param(
            b"m: {a: 1, b: 2}\nk: {?  x: 1}\n",
            ("m",),
            lambda m: m.insert("n", 9, after="a"),
            id="flow-mapping",
        ),
        pytest.param(
            b"m:\n  a: |+\n    x\n\n  b: 2\nk: {?  x: 1}\n",
            ("m",),
            lambda m: m.insert("n", 9, after="a"),
            id="below-a-kept-text",
        ),
        pytest.param(
            b"? a\n: 1\nk: {?  x: 1}\n",
            (),
            lambda m: m.insert("n", 9, after="a"),
            id="next-to-an-explicit-key",
        ),
        pytest.param(
            b"s:\n  - a: 1\n    b: 2\nk: {?  x: 1}\n",
            ("s", 0),
            lambda m: (m.insert("n", 9, before="a"), m.__delitem__("a")),
            id="first-of-a-dash-line-and-the-old-first-deleted",
        ),
    ],
)
def test_a_key_the_source_has_no_place_for(
    source: bytes, path: tuple[Any, ...], edit: Callable[[Any], Any]
) -> None:
    """Without a place in the source the document is written from its tree."""
    doc = edits.load(source)
    edit(_sequence_at(doc, path))
    output = doc.to_yaml()
    assert output == reemit.emit_from_tree(doc)
    assert b"k: {?  x: 1}" not in output
    assert yamlrocks.loads(output) == doc.to_dict()
    assert list(yamlrocks.loads(output)) == list(doc.to_dict())


# -- Items added to and removed from a flow sequence ---------------------------
#
# Every source ends in `k: {?  x: 1}` again, which a rebuild writes with one space
# behind its `?`.

#: A flow list laid out an item to a line, with comments around its items.
FLOW_LINES = (
    b"s: [\n    a,   # one\n\n    # about b\n    b\n  ]   # behind\nk: {?  x: 1}\n"
)


@pytest.mark.parametrize(
    ("source", "path", "edit", "expected"),
    [
        pytest.param(
            b"s: [a, b]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.append("c"),
            b"s: [a, b, c]\nk: {?  x: 1}\n",
            id="appended",
        ),
        pytest.param(
            b"s: [a,b]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.append("c"),
            b"s: [a,b,c]\nk: {?  x: 1}\n",
            id="appended-to-a-tight-list",
        ),
        pytest.param(
            b"s: [ a , b ]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.append("c"),
            b"s: [ a , b , c ]\nk: {?  x: 1}\n",
            id="appended-to-a-padded-list",
        ),
        pytest.param(
            b"s: [a,b,  c]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.append("d"),
            b"s: [a,b,  c, d]\nk: {?  x: 1}\n",
            id="appended-to-a-list-of-mixed-separators",
        ),
        pytest.param(
            b"s: [a, b]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.insert(0, "c"),
            b"s: [c, a, b]\nk: {?  x: 1}\n",
            id="inserted-first",
        ),
        pytest.param(
            b"s: [ a, b ]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.insert(1, "c"),
            b"s: [ a, c, b ]\nk: {?  x: 1}\n",
            id="inserted-in-the-middle",
        ),
        pytest.param(
            b"s: [a, b,]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.append("c"),
            b"s: [a, b, c,]\nk: {?  x: 1}\n",
            id="appended-before-a-trailing-comma",
        ),
        pytest.param(
            b"s: []\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.extend(["a", "b"]),
            b"s: [a, b]\nk: {?  x: 1}\n",
            id="extended-an-empty-list",
        ),
        pytest.param(
            b"s: [  # note\n  ]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.append("a"),
            b"s: [a  # note\n  ]\nk: {?  x: 1}\n",
            id="appended-to-an-empty-list-holding-a-comment",
        ),
        pytest.param(
            b"s: [a, b, c]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.pop(1),
            b"s: [a, c]\nk: {?  x: 1}\n",
            id="popped-from-the-middle",
        ),
        pytest.param(
            b"s: [a, b, c]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.pop(0),
            b"s: [b, c]\nk: {?  x: 1}\n",
            id="first-popped",
        ),
        pytest.param(
            b"s: [a, b, c]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.pop(),
            b"s: [a, b]\nk: {?  x: 1}\n",
            id="last-popped",
        ),
        pytest.param(
            b"s: [ a ]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.pop(),
            b"s: [ ]\nk: {?  x: 1}\n",
            id="only-item-popped",
        ),
        pytest.param(
            b"s: [a, b,]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.pop(),
            b"s: [a,]\nk: {?  x: 1}\n",
            id="popped-before-a-trailing-comma",
        ),
        pytest.param(
            b"s: [a,  b]   # c\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.pop(0),
            b"s: [b]   # c\nk: {?  x: 1}\n",
            id="comment-behind-the-list-stays",
        ),
        pytest.param(
            b"s: [a, b]   # c\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: (seq.pop(), seq.pop(), seq.append("x")),
            b"s: [x]   # c\nk: {?  x: 1}\n",
            id="emptied-and-appended-to",
        ),
        pytest.param(
            FLOW_LINES,
            ("s",),
            lambda seq: seq.append("c"),
            b"s: [\n    a,   # one\n\n    # about b\n    b,\n    c\n  ]   # behind\nk: {?  x: 1}\n",
            id="appended-on-a-line-of-its-own",
        ),
        pytest.param(
            FLOW_LINES,
            ("s",),
            lambda seq: seq.insert(0, "c"),
            b"s: [\n    c,\n    a,   # one\n\n    # about b\n    b\n  ]   # behind\nk: {?  x: 1}\n",
            id="inserted-first-on-a-line-of-its-own",
        ),
        pytest.param(
            FLOW_LINES,
            ("s",),
            lambda seq: seq.insert(1, "c"),
            b"s: [\n    a,   # one\n    c,\n\n    # about b\n    b\n  ]   # behind\nk: {?  x: 1}\n",
            id="inserted-above-the-comment-of-the-next",
        ),
        pytest.param(
            FLOW_LINES,
            ("s",),
            lambda seq: seq.pop(),
            b"s: [\n    a   # one\n  ]   # behind\nk: {?  x: 1}\n",
            id="last-popped-with-its-lines-and-the-comma-before",
        ),
        pytest.param(
            FLOW_LINES,
            ("s",),
            lambda seq: seq.pop(0),
            b"s: [\n\n    # about b\n    b\n  ]   # behind\nk: {?  x: 1}\n",
            id="first-popped-with-its-line",
        ),
        pytest.param(
            b"s: [\n    a,\n    b,\n  ]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: (seq.pop(), seq.append("c")),
            b"s: [\n    a,\n    c,\n  ]\nk: {?  x: 1}\n",
            id="lines-with-a-trailing-comma",
        ),
        pytest.param(
            b"s: [\n    a\n    # end\n  ]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.pop(),
            b"s: [\n    # end\n  ]\nk: {?  x: 1}\n",
            id="emptied-keeping-a-comment-of-its-own",
        ),
        pytest.param(
            b"t: |\n  x\n\ns: [\n    a\n  ]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: (seq.insert(0, "b"), seq.append("c")),
            b"t: |\n  x\n\ns: [\n    b,\n    a,\n    c\n  ]\nk: {?  x: 1}\n",
            id="lines-below-a-block-text",
        ),
        pytest.param(
            b"s: [a, b,\n    c]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.append("d"),
            b"s: [a, b,\n    c, d]\nk: {?  x: 1}\n",
            id="appended-to-a-wrapped-list",
        ),
        pytest.param(
            b"s: [[a, b], [c]]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: (seq[0].append("x"), seq[1].pop(), seq.append(["y"])),
            b"s: [[a, b, x], [], [y]]\nk: {?  x: 1}\n",
            id="nested-lists",
        ),
        pytest.param(
            b"s: {x: [a, b]}\nk: {?  x: 1}\n",
            ("s", "x"),
            lambda seq: seq.insert(1, "c"),
            b"s: {x: [a, c, b]}\nk: {?  x: 1}\n",
            id="in-a-flow-mapping",
        ),
        pytest.param(
            b"s:\n  - [a, b]\n  - c\nk: {?  x: 1}\n",
            ("s", 0),
            lambda seq: seq.append({"d": 1}),
            b"s:\n  - [a, b, {d: 1}]\n  - c\nk: {?  x: 1}\n",
            id="an-item-of-a-block-list",
        ),
        pytest.param(
            b"s: &list [&x a, *x]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: (seq.insert(0, "c"), seq.append("d")),
            b"s: &list [c, &x a, *x, d]\nk: {?  x: 1}\n",
            id="anchors-and-aliases",
        ),
        pytest.param(
            b"s: [!t a, !!str 1]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.pop(0),
            b"s: [!!str 1]\nk: {?  x: 1}\n",
            id="tagged-item-popped",
        ),
        pytest.param(
            b"s: ['a, b', \"c ] # d\", e]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: (seq.pop(0), seq.append("f, ]#")),
            b's: ["c ] # d", e, "f, ]#"]\nk: {?  x: 1}\n',
            id="quoted-items",
        ),
        pytest.param(
            b"s: [a: 1, {b: 2}]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: (seq.pop(0), seq.append({"c": [3]})),
            b"s: [{b: 2}, {c: [3]}]\nk: {?  x: 1}\n",
            id="pairs-and-mappings",
        ),
        pytest.param(
            b"s: [a]\nk: {?  x: 1}\n",
            ("s",),
            lambda seq: seq.append("two\nlines"),
            b's: [a, "two\\nlines"]\nk: {?  x: 1}\n',
            id="text-over-lines-written-in-quotes",
        ),
    ],
)
def test_a_flow_list_item_is_written_between_the_commas(
    source: bytes,
    path: tuple[Any, ...],
    edit: Callable[[Any], Any],
    expected: bytes,
) -> None:
    """A new item goes between the commas of a flow list; the rest stays."""
    doc = edits.load(source)
    edit(_sequence_at(doc, path))
    output = doc.to_yaml()
    assert output == expected
    assert yamlrocks.loads(output) == doc.to_dict()
    assert reemit.data_of(output) == reemit.data_of(reemit.emit_from_tree(doc))


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"? k\n# c1\n: v # c2\nz: {?  x: 1}\n",
            lambda doc: doc.__setitem__("k", "w"),
            b"? k\n# c1\n: w # c2\nz: {?  x: 1}\n",
            id="above-the-colon-of-an-explicit-key",
        ),
        pytest.param(
            b"l:\n# c1\n- &a v # c2\nz: {?  x: 1}\n",
            lambda doc: doc["l"].__setitem__(0, [1]),
            b"l:\n# c1\n- &a # c2\n  - 1\nz: {?  x: 1}\n",
            id="above-the-dash-of-an-item",
        ),
        pytest.param(
            b"s: [1, # c1\n  2,\n  # gone\n  3] # c2\nz: {?  x: 1}\n",
            lambda doc: doc["s"].pop(2),
            b"s: [1, # c1\n  2] # c2\nz: {?  x: 1}\n",
            id="last-flow-item-with-the-comment-above-it",
        ),
        pytest.param(
            b"s: [1, 2] # c1\nz: {?  x: 1}\n",
            lambda doc: (
                setattr(doc.node["s"][0], "comment_before", "new"),
                doc["s"].pop(0),
            ),
            b"s: [2] # c1\nz: {?  x: 1}\n",
            id="flow-item-with-a-comment-the-file-never-had",
        ),
    ],
)
def test_an_edit_next_to_comments_that_stay_is_local(
    source: bytes, edit: Callable[[Any], Any], expected: bytes
) -> None:
    """Comments that stay where they are do not make an edit rewrite the file."""
    doc = edits.load(source)
    edit(doc)
    output = doc.to_yaml()
    assert output == expected
    assert yamlrocks.loads(output) == doc.to_dict()
    assert "c1" not in repr(doc.to_dict())

    rebuilt = reemit.emit_from_tree(doc)
    for comment in (b"# c1", b"# c2"):
        assert output.count(comment) == rebuilt.count(comment) == source.count(comment)


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"k: [ # c1\n  # c2\n  1,\n  # c3\n  2\n  ]\n",
            lambda doc: doc["k"].pop(0),
            b"k: [ # c1\n  # c2\n  # c3\n  2\n  ]\n",
            id="an-item-to-a-line",
        ),
        pytest.param(
            b"k: [ # c1\n  1, 2]\n",
            lambda doc: doc["k"].pop(0),
            b"k: [ # c1\n  2]\n",
            id="items-that-share-a-line",
        ),
        pytest.param(
            b"k: [ # c1\n  1, 2, 3 # gone\n  ]\n",
            lambda doc: (doc["k"].pop(2), doc["k"].pop(0)),
            b"k: [ # c1\n  2\n  ]\n",
            id="with-the-last-item-and-its-comment-gone",
        ),
    ],
)
def test_the_comments_that_open_a_flow_list_stay(
    source: bytes, edit: Callable[[Any], Any], expected: bytes
) -> None:
    """Deleting the first item leaves the comments that open the list in place."""
    doc = edits.load(source)
    edit(doc)
    output = doc.to_yaml()
    assert output == expected
    assert yamlrocks.loads(output) == doc.to_dict() == {"k": [2]}


@pytest.mark.parametrize(
    ("source", "deleted", "expected"),
    [
        pytest.param(
            b"k: [1, 2,\n  # gone\n  3, 4]\n",
            (2,),
            b"k: [1, 2,\n  4]\n",
            id="the-item-alone",
        ),
        pytest.param(
            b"k: [ # c1\n  1, 2,\n  # gone\n  3, 4]\n",
            (2, 0),
            b"k: [ # c1\n  2,\n  4]\n",
            id="with-the-first-item",
        ),
        pytest.param(
            b"k: [1, 2,\n  # gone\n\n  # more\n  3,\n  4]\n",
            (2,),
            b"k: [1, 2,\n  4]\n",
            id="several-lines",
        ),
        pytest.param(
            b"k: [1, 2,\r\n  # gone\r\n  3, 4]\r\n",
            (2,),
            b"k: [1, 2,\r\n  4]\r\n",
            id="crlf",
        ),
    ],
)
def test_the_comment_lines_above_a_deleted_flow_item_go_with_it(
    source: bytes, deleted: tuple[int, ...], expected: bytes
) -> None:
    """Deleting a flow item takes its comment lines along, and no other comment."""
    doc = edits.load(source)
    for index in deleted:
        doc["k"].pop(index)
    output = doc.to_yaml()
    assert output == expected
    assert yamlrocks.loads(output) == doc.to_dict()


def test_a_copied_header_comment_is_kept_next_to_one_that_ends_alike() -> None:
    """A copied block scalar keeps the comment behind its header next to another."""
    doc = edits.load(
        b"k: # source\n  | # note\n  t\nq:\n-\n  # before\n  2 # long note\n- 3\n"
    )
    doc["q"][0] = doc.node["k"]
    output = doc.to_yaml()
    assert output.count(b"note") == 3
    assert yamlrocks.loads(output) == doc.to_dict() == {"k": "t\n", "q": ["t\n", 3]}


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b"[a, b]\n", b"[c, a, b, d]\n", id="on-one-line"),
        pytest.param(b"[\na,\nb\n]\n", b'[\n"---",\na,\nb,\nd\n]\n', id="on-lines"),
    ],
)
def test_a_document_that_is_a_flow_list(source: bytes, expected: bytes) -> None:
    """Items go into a document that is a flow list, quoted where column 0 needs it."""
    doc = edits.load(source)
    doc.insert(0, "c" if source.startswith(b"[a") else "---")
    doc.append("d")
    assert doc.to_yaml() == expected
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    "value",
    [
        "a, b",
        "]",
        "#x",
        "x # y",
        "- x",
        "a: b",
        "",
        None,
        True,
        1.5,
        "two\nlines\n",
        [],
        {},
        {"k": [1, {"j": None}]},
    ],
)
@pytest.mark.parametrize(
    "source",
    [
        b"s: [a,b]\nk: {?  x: 1}\n",
        b"s: [\n    a\n  ]\nk: {?  x: 1}\n",
        b"s: []\nk: {?  x: 1}\n",
    ],
    ids=["one-line", "lines", "empty"],
)
def test_a_new_flow_list_item_reads_back_as_itself(source: bytes, value: Any) -> None:
    """Whatever the value, its text between the commas reads back as that value."""
    for index in (0, -1):
        doc = edits.load(source)
        doc["s"].insert(index, value)
        output = doc.to_yaml()
        assert b"k: {?  x: 1}" in output
        assert yamlrocks.loads(output) == doc.to_dict()


def _inserted_and_deleted(seq: Any, index: int) -> None:
    """Insert an item at `index` of `seq`, and delete it again."""
    seq.insert(index, "c")
    del seq[index]


@pytest.mark.parametrize(
    "source",
    [
        b"s: [a,  b]   # c\nk: {?  x: 1}\n",
        b"s: [ a ]\nk: {?  x: 1}\n",
        b"s: []\nk: {?  x: 1}\n",
        b"s: [a, b,]\nk: {?  x: 1}\n",
        FLOW_LINES,
        b"s: [\n    a,\n    b,\n  ]\nk: {?  x: 1}\n",
        b"s: [a, # about a\n  b]\nk: {?  x: 1}\n",
    ],
)
@pytest.mark.parametrize(
    "edit",
    [
        lambda seq: (seq.append("c"), seq.pop()),
        lambda seq: (seq.insert(0, "c"), seq.pop(0)),
        lambda seq: _inserted_and_deleted(seq, len(seq) // 2),
        lambda seq: (seq.extend(["c", "d"]), seq.pop(), seq.pop()),
    ],
    ids=["appended", "inserted-first", "inserted-in-the-middle", "extended"],
)
def test_a_flow_list_item_added_and_taken_out_again(
    source: bytes, edit: Callable[[Any], Any]
) -> None:
    """Adding an item to a flow list and popping it again gives back the source."""
    doc = edits.load(source)
    edit(doc["s"])
    assert doc.to_yaml() == source


@pytest.mark.parametrize(
    "line_break", [b"\n", b"\r\n", b"\r"], ids=["lf", "crlf", "cr"]
)
@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"s: [a, b]  # c\nk: {?  x: 1}\n",
            lambda seq: (seq.pop(0), seq.append("d")),
            b"s: [b, d]  # c\nk: {?  x: 1}\n",
            id="one-line",
        ),
        pytest.param(
            b"s: [\n    a,  # one\n    b\n  ]\nk: {?  x: 1}\n",
            lambda seq: (seq.insert(1, "c"), seq.append("d")),
            b"s: [\n    a,  # one\n    c,\n    b,\n    d\n  ]\nk: {?  x: 1}\n",
            id="lines",
        ),
        pytest.param(
            b"s: [\n    a,  # one\n    b\n  ]\nk: {?  x: 1}\n",
            lambda seq: seq.pop(),
            b"s: [\n    a  # one\n  ]\nk: {?  x: 1}\n",
            id="lines-popped",
        ),
    ],
)
def test_a_flow_list_edit_is_written_in_the_line_ending_of_the_file(
    line_break: bytes,
    source: bytes,
    edit: Callable[[Any], Any],
    expected: bytes,
) -> None:
    """New lines in a flow list end like the lines of the file."""
    doc = edits.load(source.replace(b"\n", line_break))
    edit(doc["s"])
    assert doc.to_yaml() == expected.replace(b"\n", line_break)


@pytest.mark.parametrize(
    ("anchored", "detached"),
    [
        pytest.param(b"{v: 1}", b"{v: 1}", id="mapping"),
        pytest.param(b"|\n  v\n", b'"v\\n"', id="block-text"),
    ],
)
def test_a_new_flow_list_item_made_an_alias(anchored: bytes, detached: bytes) -> None:
    """A new item turned into an alias, or its copy, is written between the commas."""
    source = b"base: &x " + anchored + b"\ns: [a, b]\nk: {?  x: 1}\n"
    doc = edits.load(source)
    doc["s"].append(0)
    doc.node["s"][2].make_alias("x")
    assert doc.to_yaml() == source.replace(b"b]", b"b, *x]")
    doc.node["s"][2].detach()
    assert doc.to_yaml() == source.replace(b"b]", b"b, " + detached + b"]")
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()

    # Popped again, the source is back as it was.
    doc["s"].pop()
    assert doc.to_yaml() == source


def test_a_new_flow_list_item_given_a_comment() -> None:
    """A comment needs a line of its own: the document is written from its tree."""
    doc = edits.load(b"s: [a,  b]\nk: {?  x: 1}\n")
    doc["s"].append("c")
    doc.node["s"][2].comment = "new"
    output = doc.to_yaml()
    assert output == reemit.emit_from_tree(doc)
    assert b"# new" in output
    assert yamlrocks.loads(output) == doc.to_dict()


def test_a_refused_delete_from_a_flow_list_changes_nothing() -> None:
    """An anchor an alias still uses stays, and so does the text of the document."""
    source = b"s: [&x a,  b]\nt: *x\nk: {?  x: 1}\n"
    doc = edits.load(source)
    with pytest.raises(ValueError, match="alias"):
        doc["s"].pop(0)
    assert doc.to_yaml() == source


def test_many_items_popped_from_a_flow_list() -> None:
    """A long run of removals is written in one pass, and nothing else changes."""
    source = (
        b"s: [" + b", ".join(b"%d" % i for i in range(20_000)) + b"]\nk: {?  x: 1}\n"
    )
    doc = edits.load(source)
    for _ in range(19_999):
        doc["s"].pop(0)
    assert doc.to_yaml() == b"s: [19999]\nk: {?  x: 1}\n"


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


@pytest.mark.parametrize(
    ("source", "output", "is_local"),
    [
        pytest.param(b"a: 1\nb: 2\n", b"a: 1\n+\nb: 2\n", True, id="new"),
        pytest.param(b"a: 1\n# x\nb: 2\n", b"a: 1\n+\nb: 2\n", True, id="replaced"),
        pytest.param(
            b"a: 1\n# x\n\n# y\nb: 2\n",
            b"a: 1\n+\nb: 2\n",
            True,
            id="replaced-over-a-blank",
        ),
        pytest.param(
            b"a: 1\n\n# x\nb: 2\n", b"a: 1\n\n+\nb: 2\n", True, id="blank-line-kept"
        ),
        pytest.param(
            b"a: 1\n# x\nb: 2\n", b"a: 1\n# x\n+\nb: 2\n", False, id="old-line-kept"
        ),
        pytest.param(
            b"a: 1\n# x\n# y\nb: 2\n",
            b"a: 1\n# x\n+\nb: 2\n",
            False,
            id="one-of-two-lines",
        ),
        pytest.param(b"a: 1\nb: 2\n", b"a: 1\nb: 2\n", False, id="nothing-set"),
    ],
)
def test_only_comment_above_set(source: bytes, output: bytes, is_local: bool) -> None:
    """A comment, `+` here, takes the place of every comment line right above the entry."""
    output = output.replace(b"+", b"# " + edits.NEW_COMMENT.encode())
    entry = entry_at(source, "b")
    loaded = edits.load(source).node["b"].comment_before
    assert edits.only_comment_above_set(source, output, entry, loaded) is is_local


def test_comment_lines_above_an_item_and_on_its_dash() -> None:
    """Both are written in the order of the source: above the dash, then on it."""
    doc = edits.load(b"-\n  x: {?  x: 1}\n")
    item = doc.node[0]
    item.comment_before = "above"
    item.comment = "on"
    assert doc.to_yaml() == b"# above\n- # on\n  x: {?  x: 1}\n"


@pytest.mark.parametrize("ending", [b"\n", b"\r\n", b"\r"])
def test_only_comment_above_set_above_a_dash(ending: bytes) -> None:
    """The comment of an item's first key goes above its dash, whatever the line break."""
    source = b"-" + ending + b"  b: 1" + ending
    written = b"# " + edits.NEW_COMMENT.encode() + ending
    (entry,) = edits.find_places(source).entries
    assert edits.only_comment_above_set(source, written + source, entry, None)


@pytest.mark.parametrize(
    ("source", "output", "is_local"),
    [
        pytest.param(b"a: 1\nb: 2\n", b"a: + 1\nb: 2\n", True, id="new"),
        pytest.param(b"a: &x 1\nb: 2\n", b"a: + 1\nb: 2\n", True, id="renamed"),
        pytest.param(
            b"a: &x   1\nb: 2\n", b"a: +   1\nb: 2\n", True, id="renamed-blanks-kept"
        ),
        pytest.param(
            b"a: &x: 1\nb: 2\n", b"a: + 1\nb: 2\n", True, id="renamed-with-a-colon"
        ),
        pytest.param(
            b"a: &x !t: 1\nb: 2\n", b"a: + !t: 1\nb: 2\n", True, id="tag-with-a-colon"
        ),
        pytest.param(b"a: !t 1\nb: 2\n", b"a: !t + 1\nb: 2\n", True, id="behind-a-tag"),
        pytest.param(b"&k a: 1\nb: 2\n", b"&k a: + 1\nb: 2\n", True, id="anchored-key"),
        pytest.param(b"&k a: 1\nb: 2\n", b"+ a: 1\nb: 2\n", False, id="on-the-key"),
        pytest.param(
            b"a: !t 1\nb: 2\n", b"a: + !t 1\nb: 2\n", False, id="before-a-tag"
        ),
        pytest.param(b"a: 1\nb: 2\n", b"a: + 1\nb:  2\n", False, id="another-line"),
        pytest.param(b"a: 1\nb: 2\n", b"a: 1\nb: 2\n", False, id="nothing-set"),
    ],
)
def test_only_anchor_set(source: bytes, output: bytes, is_local: bool) -> None:
    """An anchor, `+` here, takes the place of the value's own, or goes in front of it."""
    output = output.replace(b"+", f"&{edits.NEW_ANCHOR}".encode())
    entry = entry_at(source, "a")
    assert edits.only_anchor_set(source, output, entry) is is_local


@pytest.mark.parametrize(
    ("source", "output", "is_local"),
    [
        pytest.param(b"a: &x 1\nb: 2\n", b"a: 1\nb: 2\n", True, id="removed"),
        pytest.param(
            b"a: !t &x 1\nb: 2\n", b"a: !t 1\nb: 2\n", True, id="behind-a-tag"
        ),
        pytest.param(
            b"&k a: &x 1\nb: 2\n", b"&k a: 1\nb: 2\n", True, id="anchored-key"
        ),
        pytest.param(b"&k a: &x 1\nb: 2\n", b"a: &x 1\nb: 2\n", False, id="the-key's"),
        pytest.param(b"a: &x 1\nb: 2\n", b"a:  1\nb: 2\n", False, id="blank-kept"),
        pytest.param(b"a: &x: 1\nb: 2\n", b"a: 1\nb: 2\n", True, id="with-a-colon"),
        pytest.param(b"a: 1\nb: 2\n", b"a: 1\nb: 2\n", False, id="none-there"),
    ],
)
def test_only_anchor_cleared(source: bytes, output: bytes, is_local: bool) -> None:
    """Only the value's own anchor may go, with the blanks behind it."""
    entry = entry_at(source, "a")
    assert edits.only_anchor_cleared(source, output, entry) is is_local


def test_only_anchor_of_a_value_behind_a_key_that_holds_one() -> None:
    """A quoted key can hold the text of the value's anchor: the value's is the last."""
    source = b'"a: &x ": &x 1\nb: 2\n'
    entry = entry_at(source, "a: &x ")
    new = f"&{edits.NEW_ANCHOR}".encode()
    assert edits.only_anchor_set(source, b'"a: &x ": ' + new + b" 1\nb: 2\n", entry)
    assert edits.only_anchor_cleared(source, b'"a: &x ": 1\nb: 2\n', entry)


@pytest.mark.parametrize(
    ("source", "value", "output"),
    [
        pytest.param(b'{&k "a": 1}', "b", b'{&k "b": 1}', id="spaced"),
        pytest.param(b'{&k "a":1}', '"b"', b'{&k "\\"b\\"":1}', id="quoted"),
        pytest.param(b'{&k "a":1}', "b", b'{&k "b":1}', id="touching"),
        pytest.param(b"{&k 'a':1}", "x'", b"{&k 'x''':1}", id="ends-in-a-quote"),
        pytest.param(b'{&k "a" :1}', "b", b'{&k "b" :1}', id="blank-before-colon"),
        pytest.param(b"? &k |\n  a\n: 1\n", "b", b"&k b: 1\n", id="block-scalar"),
    ],
)
def test_a_new_key_text_keeps_apart_from_its_colon(
    source: bytes, value: str, output: bytes
) -> None:
    """A key given a new text is written in place, or rebuilt when it would run into its `:`."""
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)

    doc.anchors["k"][0].value = value

    assert doc.to_yaml() == output
    assert list(yamlrocks.loads(output)) == [value]


@pytest.mark.parametrize(
    ("source", "index"),
    [
        pytest.param(b"[\na, ---\n]\n", 0, id="moved-to-column-0"),
        pytest.param(b"[\n---, a\n]\n", 1, id="comma-taken"),
        pytest.param(b"[a,\n..., b\n]\n", 2, id="document-end"),
    ],
)
def test_a_flow_item_removed_next_to_a_document_marker(
    source: bytes, index: int
) -> None:
    """A plain `---` or `...` that stays is not left to read as a document marker."""
    doc = edits.load(source)
    doc.pop(index)
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


def test_a_flow_item_removed_below_the_anchor_of_a_document_marker() -> None:
    """A `---` on the line below its anchor is not left without its comma."""
    doc = edits.load(b"[\n&x\n---, a\n]\n")
    doc.pop(1)
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


def test_a_new_flow_item_that_opens_with_a_document_marker() -> None:
    """A new item reading `--- word` is quoted where a cut moved it to column 0."""
    doc = edits.load(b"[\n  &x --- word,\na, b\n]\n")
    doc.pop(1)
    doc.insert(1, 0)
    doc.node[1].make_alias("x")
    doc.node[1].detach()
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


def test_a_flow_item_removed_next_to_text_that_only_starts_like_a_marker() -> None:
    """`---x` is no document marker, so a removal next to it stays in place."""
    doc = edits.load(b"k: {?  x: 1}\ns: [---x, a, ...y]\n")
    doc["s"].pop(1)
    assert doc.to_yaml() == b"k: {?  x: 1}\ns: [---x, ...y]\n"
    assert yamlrocks.loads(doc.to_yaml()) == {
        "k": {"x": 1},
        "s": ["---x", "...y"],
    }


def test_a_flow_item_added_behind_a_document_marker() -> None:
    """A separator that starts with a blank does not turn `---` into a marker."""
    doc = edits.load(b"[null ,  &m\n---]\n")
    doc.append(1.5)
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "edit"),
    [
        pytest.param(b"[ ? ]\n", lambda doc: doc.append("a"), id="explicit-key"),
        pytest.param(b"[null, a\n ?]\n", lambda doc: doc.append(1), id="last-line"),
        pytest.param(b"s: ['x', ?]\n", lambda doc: doc["s"].pop(0), id="cut-before"),
        pytest.param(b"[a, k:]\n", lambda doc: doc.append(1), id="colon"),
        pytest.param(b"[b, a\n -]\n", lambda doc: doc.append(1), id="dash"),
    ],
)
def test_a_flow_list_with_an_indicator_at_the_edge_of_an_item(
    source: bytes, edit: Callable[[Any], None]
) -> None:
    """An item that reads by what stands next to it still reloads after an edit."""
    doc = edits.load(source)
    edit(doc)
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


def test_a_flow_list_of_pairs_is_edited_in_place() -> None:
    """A `key: value` item is no reason to rebuild: the source stays around the edit."""
    doc = edits.load(b"k: {?  x: 1}\ns: [a: 1, {b: 2}]\n")
    doc["s"].append(9)
    doc["s"].pop(1)
    assert doc.to_yaml() == b"k: {?  x: 1}\ns: [a: 1, 9]\n"


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"a: 1",
            lambda doc: (doc.insert("n", 9, before="a"), doc.__delitem__("a")),
            b"n: 9",
            id="key-in-front-of-the-deleted-last",
        ),
        pytest.param(
            b"- a",
            lambda doc: (doc.insert(0, "x"), doc.pop(1)),
            b"- x",
            id="item-in-front-of-the-popped-last",
        ),
        pytest.param(
            b"m:\r\n  a: 1",
            lambda doc: (
                doc["m"].insert("n", 9, before="a"),
                doc["m"].__delitem__("a"),
            ),
            b"m:\r\n  n: 9",
            id="crlf-key",
        ),
        pytest.param(
            b"s:\r\n  - a",
            lambda doc: (doc["s"].insert(0, "x"), doc["s"].pop(1)),
            b"s:\r\n  - x",
            id="crlf-item",
        ),
        pytest.param(
            b"k: {?  x: 1}\nm:\n  a: 1",
            lambda doc: (
                doc["m"].insert("n", 9, after="a"),
                doc["m"].insert("o", 8, after="n"),
            ),
            b"k: {?  x: 1}\nm:\n  a: 1\n  n: 9\n  o: 8",
            id="keys-in-a-row",
        ),
        pytest.param(
            b"k: {?  x: 1}\ns:\n  - a",
            lambda doc: (doc["s"].append(1), doc["s"].append(2)),
            b"k: {?  x: 1}\ns:\n  - a\n  - 1\n  - 2",
            id="items-in-a-row",
        ),
    ],
)
def test_a_file_without_a_last_line_break_keeps_going_without_one(
    source: bytes, edit: Callable[[Any], Any], expected: bytes
) -> None:
    """What is added at the end of a file without a last line break ends without one."""
    doc = edits.load(source)
    edit(doc)
    assert doc.to_yaml() == expected


@pytest.mark.parametrize("kind", ["mapping", "list"])
def test_a_kept_text_copied_into_the_place_of_the_last_entry(kind: str) -> None:
    """A copied `|+` text in the place of the last entry, ahead of blanks, reloads."""
    if kind == "mapping":
        doc = edits.load(b"k: {?  x: 1}\nm:\n  b: &x |+\n    kept\n\n  ")
        doc["m"].insert("n", 0, after="b")
        new_value = doc.node["m"]["n"]
    else:
        doc = edits.load(b"k: {?  x: 1}\ns:\n  - &x |+\n    kept\n\n  ")
        doc["s"].append(0)
        new_value = doc.node["s"][1]
    new_value.make_alias("x")
    new_value.detach()

    # With the entry it copies gone, the new one is written where that one was.
    if kind == "mapping":
        del doc["m"]["b"]
    else:
        doc["s"].pop(0)

    output = doc.to_yaml()
    assert yamlrocks.loads(output) == doc.to_dict()


BYTE_ORDER_MARK = b"\xef\xbb\xbf"


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"a: 1\nk: {?  x: 1}\n",
            lambda doc: doc.insert("n", 9, before="a"),
            b"n: 9\na: 1\nk: {?  x: 1}\n",
            id="new-first-key",
        ),
        pytest.param(
            b"- a\n- k: {?  x: 1}\n",
            lambda doc: doc.insert(0, "x"),
            b"- x\n- a\n- k: {?  x: 1}\n",
            id="new-first-item",
        ),
        pytest.param(
            b"# c\n\na: 1\nk: {?  x: 1}\n",
            lambda doc: doc.insert("n", 9, before="a"),
            b"# c\n\nn: 9\na: 1\nk: {?  x: 1}\n",
            id="behind-comment-lines",
        ),
        pytest.param(
            b"a: 1\nk: {?  x: 1}\n",
            lambda doc: (doc.insert("n", 9, before="a"), doc.__delitem__("a")),
            b"n: 9\nk: {?  x: 1}\n",
            id="new-first-key-and-the-old-one-deleted",
        ),
        pytest.param(
            b"a: 1\nk: {?  x: 1}\n",
            lambda doc: doc.__delitem__("a"),
            b"k: {?  x: 1}\n",
            id="first-key-deleted",
        ),
    ],
)
def test_a_byte_order_mark_stays_first_through_an_edit_up_front(
    source: bytes, edit: Callable[[Any], Any], expected: bytes
) -> None:
    """An edit at the first entry writes into the source and keeps the mark at the start."""
    doc = edits.load(BYTE_ORDER_MARK + source)
    assert doc.to_yaml() == BYTE_ORDER_MARK + source

    edit(doc)
    assert doc.to_yaml() == BYTE_ORDER_MARK + expected


@pytest.mark.parametrize(
    ("source", "path"),
    [
        pytest.param(b"s:\n  - &x-y a: 1\n    k: {?  x: 1}\n", ("s", 0), id="anchor"),
        pytest.param(b"s:\n  - !t-u a: 1\n    k: {?  x: 1}\n", ("s", 0), id="tag"),
        pytest.param(
            b"s:\n  - - &a-b a: 1\n      k: {?  x: 1}\n", ("s", 0, 0), id="nested-dash"
        ),
        pytest.param(
            b"s:\n  - !t-u &x a: 1\n    k: {?  x: 1}\n", ("s", 0), id="tag-and-anchor"
        ),
        pytest.param(
            b"s:\n  - 'x - y': 1\n    k: {?  x: 1}\n", ("s", 0), id="quoted-key"
        ),
        pytest.param(b"s:\n  - x - y: 1\n    k: {?  x: 1}\n", ("s", 0), id="plain-key"),
    ],
)
def test_a_new_first_key_on_a_dash_line_with_a_dash_further_in(
    source: bytes, path: tuple[Any, ...]
) -> None:
    """A `-` inside the first key or its properties is no dash: the key goes in place."""
    doc = edits.load(source)
    mapping = _sequence_at(doc, path)
    mapping.insert("n", 9, before=next(iter(mapping)))
    output = doc.to_yaml()
    assert b"k: {?  x: 1}" in output
    assert b"- n: 9\n" in output
    assert yamlrocks.loads(output) == doc.to_dict()


def _kept_text_copied_into(node: Any) -> None:
    """Make `node` a copy of the `|+` text anchored as `kept`."""
    node.make_alias("kept")
    node.detach()


@pytest.mark.parametrize(
    ("source", "edit"),
    [
        pytest.param(
            b"m:\n  a: x\nb: y\n\nk: {?  x: 1}\n",
            lambda doc: (
                doc["m"].__setitem__("n", 0),
                _kept_text_copied_into(doc.node["m"]["n"]),
                doc.__delitem__("b"),
            ),
            id="added-pair",
        ),
        pytest.param(
            b"m:\n  a: x\nb: y\n\nk: {?  x: 1}\n",
            lambda doc: (
                doc["m"].insert("n", {"z": 0}, after="a"),
                _kept_text_copied_into(doc.node["m"]["n"]["z"]),
                doc.__delitem__("b"),
            ),
            id="inserted-pair-nested",
        ),
        pytest.param(
            b"s:\n  - x\nb: y\n\nk: {?  x: 1}\n",
            lambda doc: (
                doc["s"].append(0),
                _kept_text_copied_into(doc.node["s"][1]),
                doc.__delitem__("b"),
            ),
            id="added-item",
        ),
        pytest.param(
            b"s:\n  - - x\n  - y\n\n  - k: {?  x: 1}\n",
            lambda doc: (
                doc["s"][0].append(0),
                _kept_text_copied_into(doc.node["s"][0][1]),
                doc["s"].pop(1),
            ),
            id="added-item-in-a-list",
        ),
    ],
)
def test_an_entry_deleted_below_an_added_kept_text(
    source: bytes, edit: Callable[[Any], Any]
) -> None:
    """The blank lines below a deleted entry do not run into a `|+` text added above it."""
    doc = edits.load(b"base: &kept |+\n  kept\n\n" + source)
    edit(doc)
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"\xef\xbb\xbfa: 1",
            lambda doc: (doc.insert("n", 9, before="a"), doc.__delitem__("a")),
            b"\xef\xbb\xbfn: 9",
            id="key",
        ),
        pytest.param(
            b"\xef\xbb\xbf- a",
            lambda doc: (doc.insert(0, "x"), doc.pop(1)),
            b"\xef\xbb\xbf- x",
            id="item",
        ),
    ],
)
def test_a_new_only_entry_behind_a_byte_order_mark(
    source: bytes, edit: Callable[[Any], Any], expected: bytes
) -> None:
    """A new entry that replaces the only one starts right behind the BOM."""
    doc = edits.load(source)
    edit(doc)
    assert doc.to_yaml() == expected


# -- Tags and styles set on a node ------------------------------------------------
#
# Every source ends in `k: {?  x: 1}`, which a rebuild from the tree writes with
# one space behind its `?`: the line still being there shows the edit went into
# the source.

KEPT = b"k: {?  x: 1}\n"


def _set_on_node(path: tuple[Any, ...], name: str, value: Any) -> Callable[[Any], None]:
    """An edit that sets `name` of the node at `path` to `value`."""

    def edit(doc: Any) -> None:
        setattr(edits.node_at(doc, path), name, value)

    return edit


@pytest.mark.parametrize(
    ("source", "path", "tag", "expected"),
    [
        pytest.param(b"a: 5\n", ("a",), "!!str", b"a: !!str 5\n", id="core-tag"),
        pytest.param(b"a: !!str 5\n", ("a",), None, b"a: 5\n", id="removed"),
        pytest.param(b"a: !t 5\n", ("a",), "!u", b"a: !u 5\n", id="replaced"),
        pytest.param(
            b"a: &x 5\n", ("a",), "!t", b"a: !t &x 5\n", id="before-an-anchor"
        ),
        pytest.param(
            b"a: !t &x 5\n", ("a",), None, b"a: &x 5\n", id="removed-before-an-anchor"
        ),
        pytest.param(
            b"a: &x !t 5\n", ("a",), None, b"a: &x 5\n", id="removed-behind-an-anchor"
        ),
        pytest.param(
            b"a: &x !t 5\n",
            ("a",),
            "!u",
            b"a: &x !u 5\n",
            id="replaced-behind-an-anchor",
        ),
        pytest.param(
            b"a: 5  # note\n", ("a",), "!t", b"a: !t 5  # note\n", id="before-a-comment"
        ),
        pytest.param(
            b"a: !t\n", ("a",), None, b"a:\n", id="removed-from-an-empty-value"
        ),
        pytest.param(b"a:\n", ("a",), "!t", b"a: !t\n", id="on-an-empty-value"),
        pytest.param(b"a: \n", ("a",), "!t", b"a: !t\n", id="into-trailing-blanks"),
        pytest.param(
            b"a:  # note\n",
            ("a",),
            "!t",
            b"a: !t  # note\n",
            id="empty-value-before-a-comment",
        ),
        pytest.param(
            b"a:\n  b: 1\n", ("a",), "!t", b"a: !t\n  b: 1\n", id="on-a-block-mapping"
        ),
        pytest.param(
            b"a:\n- 1\n", ("a",), "!t", b"a: !t\n- 1\n", id="on-a-block-sequence"
        ),
        pytest.param(
            b"a: !t\n  b: 1\n",
            ("a",),
            None,
            b"a:\n  b: 1\n",
            id="removed-from-a-block-mapping",
        ),
        pytest.param(
            b"a:\n  !t\n  b: 1\n",
            ("a",),
            None,
            b"a:\n  b: 1\n",
            id="removed-alone-on-its-line",
        ),
        pytest.param(b"a: [1, 2]\n", ("a", 1), "!t", b"a: [1, !t 2]\n", id="flow-item"),
        pytest.param(
            b"a: [!t 1, 2]\n",
            ("a", 0),
            None,
            b"a: [1, 2]\n",
            id="removed-from-a-flow-item",
        ),
        pytest.param(
            b"a: {b: 1}\n", ("a", "b"), "!t", b"a: {b: !t 1}\n", id="flow-value"
        ),
        pytest.param(
            b"a: [1]\n", ("a",), "!t", b"a: !t [1]\n", id="on-a-flow-sequence"
        ),
        pytest.param(
            b"a: |\n  x\n", ("a",), "!t", b"a: !t |\n  x\n", id="on-a-block-scalar"
        ),
        pytest.param(
            b"a: !t |\n  x\n",
            ("a",),
            None,
            b"a: |\n  x\n",
            id="removed-from-a-block-scalar",
        ),
        pytest.param(
            b"s:\n- 1\n- 2\n", ("s", 0), "!t", b"s:\n- !t 1\n- 2\n", id="block-item"
        ),
        pytest.param(b"a: 1\n", (), "!t", b"!t\na: 1\n", id="on-the-root"),
        pytest.param(b"!t\na: 1\n", (), None, b"a: 1\n", id="removed-from-the-root"),
        pytest.param(b"a: 1\n", ("a",), "!<tag:x>", b"a: !<tag:x> 1\n", id="verbatim"),
        pytest.param(b"a: 1\n", ("a",), "!", b"a: ! 1\n", id="non-specific"),
        pytest.param(
            b"%TAG !e! tag:example.com,2000:\n---\na: 1\n",
            ("a",),
            "!e!x",
            b"%TAG !e! tag:example.com,2000:\n---\na: !e!x 1\n",
            id="named-handle",
        ),
    ],
)
def test_a_tag_set_on_a_node(
    source: bytes, path: tuple[Any, ...], tag: str | None, expected: bytes
) -> None:
    """Setting a tag writes only the tag, next to the value's anchor and comment."""
    doc = edits.load(source + KEPT)
    _set_on_node(path, "tag", tag)(doc)
    assert doc.to_yaml() == expected + KEPT
    assert edits.node_at(doc, path).tag == tag
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"a: 5\r\nk: {?  x: 1}\r\n", b"a: !!str 5\r\nk: {?  x: 1}\r\n", id="crlf"
        ),
        pytest.param(b"a: 5\rk: {?  x: 1}\r", b"a: !!str 5\rk: {?  x: 1}\r", id="cr"),
        pytest.param(
            b"a: 5\nk: {?  x: 1}", b"a: !!str 5\nk: {?  x: 1}", id="no-final-line-break"
        ),
    ],
)
def test_a_tag_set_keeps_the_line_breaks(source: bytes, expected: bytes) -> None:
    """A tag set in a file with other line breaks keeps them."""
    doc = edits.load(source)
    doc.node["a"].tag = "!!str"
    assert doc.to_yaml() == expected


def test_a_tag_removed_from_the_root_behind_a_byte_order_mark() -> None:
    """The root's tag goes with its line, and the BOM stays first."""
    doc = edits.load(b"\xef\xbb\xbf!t\na: 1\n" + KEPT)
    doc.node.tag = None
    assert doc.to_yaml() == b"\xef\xbb\xbfa: 1\n" + KEPT


def test_a_tag_set_on_the_root_of_the_first_document_of_a_stream() -> None:
    """The other documents of the stream stay as they were."""
    doc = edits.load(b"a: 1\n" + KEPT + b"---\nb: 2\n")
    doc.node.tag = "!t"
    assert doc.to_yaml() == b"!t\na: 1\n" + KEPT + b"---\nb: 2\n"


@pytest.mark.parametrize(
    ("source", "path", "style", "expected"),
    [
        pytest.param(b"a: x\n", ("a",), "double", b'a: "x"\n', id="double"),
        pytest.param(b"a: x\n", ("a",), "single", b"a: 'x'\n", id="single"),
        pytest.param(b"a: x\n", ("a",), "literal", b"a: |-\n  x\n", id="literal"),
        pytest.param(b"a: x\n", ("a",), "folded", b"a: >-\n  x\n", id="folded"),
        pytest.param(b"a: 'x'\n", ("a",), "plain", b"a: x\n", id="plain"),
        pytest.param(b"a: 'x'\n", ("a",), "auto", b"a: x\n", id="auto"),
        pytest.param(
            b"a: '5'\n", ("a",), "auto", b'a: "5"\n', id="auto-keeps-a-string"
        ),
        pytest.param(
            b"a: |\n  x\n  y\n",
            ("a",),
            "double",
            b'a: "x\\ny\\n"\n',
            id="block-to-double",
        ),
        pytest.param(
            b'a: "x\\ny"\n',
            ("a",),
            "literal",
            b"a: |-\n  x\n  y\n",
            id="double-to-literal",
        ),
        pytest.param(
            b"a: |-\n  x\n", ("a",), "folded", b"a: >-\n  x\n", id="literal-to-folded"
        ),
        pytest.param(b"a: [x]\n", ("a", 0), "double", b'a: ["x"]\n', id="flow-item"),
        pytest.param(
            b"a: &x x  # c\n",
            ("a",),
            "double",
            b'a: &x "x"  # c\n',
            id="keeps-anchor-and-comment",
        ),
        pytest.param(
            b"a: !t x\n", ("a",), "single", b"a: !t 'x'\n", id="keeps-the-tag"
        ),
    ],
)
def test_a_style_set_on_a_scalar(
    source: bytes, path: tuple[Any, ...], style: str, expected: bytes
) -> None:
    """Setting a style rewrites only the scalar's text."""
    doc = edits.load(source + KEPT)
    _set_on_node(path, "style", style)(doc)
    assert doc.to_yaml() == expected + KEPT
    if style != "auto":
        assert edits.node_at(doc, path).style == style
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


def test_a_block_style_set_without_a_final_line_break() -> None:
    """A text written as a block scalar at the end of the file adds no line break."""
    doc = edits.load(b"a: x")
    doc.node["a"].style = "literal"
    assert doc.to_yaml() == b"a: |-\n  x"
    assert yamlrocks.loads(doc.to_yaml()) == {"a": "x"}


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"a: |\n  x\n   \n\n", id="deeper-blank-line"),
        pytest.param(b"a: |+\n  x\n\n", id="kept-line-breaks"),
    ],
)
def test_a_block_scalar_set_above_blank_lines_reads_as_it_did(source: bytes) -> None:
    """Blank lines below a restyled block scalar do not run into its text."""
    doc = edits.load(source + KEPT)
    before = doc.to_dict()
    doc.node["a"].style = "folded"
    assert yamlrocks.loads(doc.to_yaml()) == before == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "path", "name", "value"),
    [
        pytest.param(b"a:   5   # c\n", ("a",), "tag", "!!str", id="tag"),
        pytest.param(b"a: &x !t 5\n", ("a",), "tag", None, id="tag-removed"),
        pytest.param(
            b"a:\n  !t\n  b: 1\n", ("a",), "tag", None, id="tag-alone-on-its-line"
        ),
        pytest.param(b"!t\na: 1\n", (), "tag", None, id="root-tag"),
        pytest.param(b"a: 'x'   # c\n", ("a",), "style", "double", id="style"),
        pytest.param(
            b"a: |\n   x\n    y\n", ("a",), "style", "double", id="block-style"
        ),
        pytest.param(
            b"a: >-\n  x\n\n  y\n", ("a",), "style", "literal", id="folded-style"
        ),
    ],
)
def test_set_back_restores_the_bytes(
    source: bytes, path: tuple[Any, ...], name: str, value: Any
) -> None:
    """Setting a tag or style and then setting it back writes the source again."""
    doc = edits.load(source + KEPT)
    node = edits.node_at(doc, path)
    original = getattr(node, name)
    setattr(node, name, value)
    assert doc.to_yaml() != source + KEPT
    setattr(edits.node_at(doc, path), name, original)
    assert doc.to_yaml() == source + KEPT


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        pytest.param(
            lambda: yamlrocks.YAMLRocksScalar("x", style="double"),
            b'a: "x"\n',
            id="scalar",
        ),
        pytest.param(
            lambda: yamlrocks.YAMLRocksScalar("x", style="literal"),
            b"a: |-\n  x\n",
            id="literal-scalar",
        ),
        pytest.param(lambda: yamlrocks.YAMLRocksTag("!c", 5), b"a: !c 5\n", id="tag"),
        pytest.param(
            lambda: yamlrocks.YAMLRocksTag("!c", [1, 2]),
            b"a: !c\n- 1\n- 2\n",
            id="tagged-list",
        ),
        pytest.param(
            lambda: yamlrocks.YAMLRocksSequence([1, 2], tag="!s", flow=True),
            b"a: !s [1, 2]\n",
            id="flow-sequence",
        ),
        pytest.param(
            lambda: yamlrocks.YAMLRocksMapping([("x", 1)], tag="!m", flow=True),
            b"a: !m {x: 1}\n",
            id="flow-mapping",
        ),
        pytest.param(
            lambda: yamlrocks.YAMLRocksMapping([("x", 1)], tag="!m"),
            b"a: !m\n  x: 1\n",
            id="block-mapping",
        ),
    ],
)
def test_a_value_object_assigned_into_the_source(
    value: Callable[[], Any], expected: bytes
) -> None:
    """A value object assigned in place of a value is written into the source."""
    doc = edits.load(b"a: 1\n" + KEPT)
    doc["a"] = value()
    assert doc.to_yaml() == expected + KEPT
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda seq: seq.__setitem__(0, yamlrocks.YAMLRocksTag("!t", 3)),
            b"a: [!t 3, 2]\n",
            id="tagged-scalar",
        ),
        pytest.param(
            lambda seq: seq.__setitem__(
                0, yamlrocks.YAMLRocksMapping([("p", 1)], tag="!m")
            ),
            b"a: [!m {p: 1}, 2]\n",
            id="tagged-mapping",
        ),
        pytest.param(
            lambda seq: seq.__setitem__(0, yamlrocks.YAMLRocksTag("!s", [])),
            b"a: [!s [], 2]\n",
            id="tagged-empty-list",
        ),
        pytest.param(
            lambda seq: seq.append(yamlrocks.YAMLRocksScalar("x", style="single")),
            b"a: [1, 2, 'x']\n",
            id="appended",
        ),
    ],
)
def test_a_value_object_written_into_a_flow_list(
    edit: Callable[[Any], Any], expected: bytes
) -> None:
    """A value object in a flow list is written in flow, between the commas."""
    doc = edits.load(b"a: [1, 2]\n" + KEPT)
    edit(doc["a"])
    assert doc.to_yaml() == expected + KEPT


@pytest.mark.parametrize(
    "tail",
    [
        pytest.param(b"   \n\n", id="deeper-blank-line"),
        pytest.param(b"\n\n", id="blank-lines"),
    ],
)
def test_a_new_list_ending_in_a_block_scalar_above_blank_lines(tail: bytes) -> None:
    """A block scalar a new list ends in does not take in the blank lines below it."""
    doc = edits.load(b"a: |\n  x\n" + tail + KEPT)
    doc["a"] = ["", yamlrocks.YAMLRocksScalar("y", style="folded")]
    assert yamlrocks.loads(doc.to_yaml()) == {"a": ["", "y"], "k": {"x": 1}}
    assert doc.to_dict() == {"a": ["", "y"], "k": {"x": 1}}


@pytest.mark.parametrize(
    ("source", "path", "edit"),
    [
        pytest.param(
            b"a: x\n        # note\nb: 1\n",
            ("a",),
            "literal",
            id="literal-deep-comment",
        ),
        pytest.param(b"a: x\n  # note\nb: 1\n", ("a",), "folded", id="folded-comment"),
        pytest.param(b"- x\n   # note\n- 1\n", (0,), "literal", id="item"),
        pytest.param(
            b"a:\n  c: x\n    # note\nb: 1\n", ("a", "c"), "literal", id="nested"
        ),
        pytest.param(b"a: x\n   # note", ("a",), "literal", id="last-line"),
        pytest.param(
            b"a: x\n  # note\nb: 1\n",
            ("a",),
            yamlrocks.YAMLRocksScalar("y", style="literal"),
            id="value-object",
        ),
        pytest.param(
            b"a: x\n  # note\nb: 1\n",
            ("a",),
            ["p", yamlrocks.YAMLRocksScalar("y", style="folded")],
            id="list-ending-in-one",
        ),
    ],
)
def test_a_new_block_scalar_leaves_a_deeper_line_below_it_alone(
    source: bytes, path: tuple[Any, ...], edit: Any
) -> None:
    """A line further in than the key below a new block scalar does not become its text."""
    doc = edits.load(source)
    if isinstance(edit, str):
        edits.node_at(doc, path).style = edit
    else:
        _sequence_at(doc, path[:-1])[path[-1]] = edit
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


def test_a_new_block_scalar_above_a_comment_in_the_key_column_is_written_in() -> None:
    """A comment in the column of the key stays below a new block scalar, in place."""
    doc = edits.load(b"a: x\n# note\n" + KEPT)
    doc.node["a"].style = "literal"
    assert doc.to_yaml() == b"a: |-\n  x\n# note\n" + KEPT


@pytest.mark.parametrize(
    ("source", "name", "data"),
    [
        pytest.param(b"!t ---\n", "tag", "---", id="tag-document-start"),
        pytest.param(b"!t ...\n", "tag", "...", id="tag-document-end"),
        pytest.param(b"&x ---\n", "anchor", "---", id="anchor-document-start"),
        pytest.param(b"\xef\xbb\xbf!t ---\n", "tag", "---", id="behind-a-bom"),
        pytest.param(b"!t &x ---\n", "both", "---", id="both"),
    ],
)
def test_a_property_removed_in_front_of_marker_text(
    source: bytes, name: str, data: str
) -> None:
    """Text that reads as a document marker without a property in front stays a value."""
    doc = edits.load(source)
    for attribute in ("tag", "anchor") if name == "both" else (name,):
        setattr(doc.node, attribute, None)
    assert doc.to_dict() == data
    assert yamlrocks.loads(doc.to_yaml()) == data


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b"!t ---x\n", b"---x\n", id="no-marker"),
        pytest.param(b"a: !t ---\n", b"a: ---\n", id="behind-a-key"),
        pytest.param(b"- !t ...\n", b"- ...\n", id="behind-a-dash"),
    ],
)
def test_a_property_removed_where_marker_text_stays_a_value(
    source: bytes, expected: bytes
) -> None:
    """Away from the start of a line, the tag goes and the text stays as it is."""
    doc = edits.load(source)
    node = (
        doc.node
        if source.startswith(b"!")
        else doc.node[0 if source.startswith(b"-") else "a"]
    )
    node.tag = None
    assert doc.to_yaml() == expected


@pytest.mark.parametrize(
    ("source", "path", "value", "expected"),
    [
        pytest.param(
            b"a:   \n", ("a",), yamlrocks.YAMLRocksTag("!t", 5), b"a: !t 5\n", id="tag"
        ),
        pytest.param(b"a: &x   \nb: *x\n", ("a",), 5, b"a: &x 5\nb: *x\n", id="anchor"),
        pytest.param(
            b"a: &x   \nb: *x\n",
            ("a",),
            yamlrocks.YAMLRocksTag("!t", 5),
            b"a: !t &x 5\nb: *x\n",
            id="anchor-and-tag",
        ),
        pytest.param(
            b"s:\n-   \n- 2\n",
            ("s", 0),
            yamlrocks.YAMLRocksTag("!t", 5),
            None,
            id="item",
        ),
        pytest.param(
            b"m: {a:   , b: 1}\n",
            ("m", "a"),
            yamlrocks.YAMLRocksTag("!t", 5),
            None,
            id="flow",
        ),
    ],
)
def test_a_tagged_value_in_place_of_an_empty_one_with_blanks_behind_it(
    source: bytes, path: tuple[Any, ...], value: Any, expected: bytes | None
) -> None:
    """The tag of a value written over an empty one goes in front of it, not behind."""
    doc = edits.load(source + KEPT)
    _sequence_at(doc, path[:-1])[path[-1]] = value

    # In a sequence or a flow mapping the document is rebuilt (`None`), and
    # has to read back all the same.
    if expected is not None:
        assert doc.to_yaml() == expected + KEPT
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


# A string over more lines, assigned into a round-trip document, is written as
# a literal block where one can stand, the same choice `dumps()` makes. The
# rest of the document stays as it was.

#: The text most of the cases below assign.
TEXT = "x\ny\n"


def _assign(path: tuple[Any, ...], value: Any) -> Callable[[Any], None]:
    """An edit that assigns `value` at `path`."""

    def edit(doc: Any) -> None:
        _sequence_at(doc, path[:-1])[path[-1]] = value

    return edit


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"a: 1\n", _assign(("a",), TEXT), b"a: |\n  x\n  y\n", id="replaced"
        ),
        pytest.param(
            b"a: 1\n", _assign(("a",), "x\ny"), b"a: |-\n  x\n  y\n", id="strip"
        ),
        pytest.param(b"a: 1\n", _assign(("a",), "x\n\n"), b"a: |+\n  x\n\n", id="keep"),
        pytest.param(
            b"m:\n  a: 1\n",
            _assign(("m", "a"), TEXT),
            b"m:\n  a: |\n    x\n    y\n",
            id="view",
        ),
        pytest.param(
            b"a: 1\n",
            _set_on_node(("a",), "value", TEXT),
            b"a: |\n  x\n  y\n",
            id="node-value",
        ),
        pytest.param(
            b"s:\n- 1\n- 2\n",
            _assign(("s", 0), TEXT),
            b"s:\n- |\n  x\n  y\n- 2\n",
            id="item",
        ),
        pytest.param(
            b"s:\n- 1\n",
            lambda doc: doc["s"].insert(0, TEXT),
            b"s:\n- |\n  x\n  y\n- 1\n",
            id="inserted",
        ),
        pytest.param(
            b"m:\n  a: 1\n",
            lambda doc: doc["m"].insert("n", TEXT, before="a"),
            b"m:\n  n: |\n    x\n    y\n  a: 1\n",
            id="inserted-key",
        ),
        pytest.param(
            b"a: 1\n",
            _assign(("a",), {"k": TEXT, "l": [TEXT]}),
            b"a:\n  k: |\n    x\n    y\n  l:\n  - |\n    x\n    y\n",
            id="nested",
        ),
        pytest.param(
            b"a: 1\n",
            _assign(("a",), yamlrocks.YAMLRocksScalar(TEXT)),
            b"a: |\n  x\n  y\n",
            id="scalar-without-style",
        ),
        pytest.param(
            b"a: &x 1\nb: *x\n",
            _assign(("a",), TEXT),
            b"a: &x |\n  x\n  y\nb: *x\n",
            id="anchored",
        ),
        pytest.param(
            b"a: !t 1\n", _assign(("a",), TEXT), b"a: !t |\n  x\n  y\n", id="tagged"
        ),
        pytest.param(
            b"a: 1  # c\n",
            _assign(("a",), TEXT),
            b"a: |  # c\n  x\n  y\n",
            id="comment-behind",
        ),
        pytest.param(
            b"? a\n: 1\n",
            _assign(("a",), TEXT),
            b"? a\n: |\n  x\n  y\n",
            id="explicit-key",
        ),
        pytest.param(
            b"m:\n    a: 1\n",
            _assign(("m", "a"), TEXT),
            b"m:\n    a: |\n      x\n      y\n",
            id="four-space-indent",
        ),
    ],
)
def test_a_text_over_more_lines_is_assigned_as_a_literal_block(
    source: bytes, edit: Callable[[Any], None], expected: bytes
) -> None:
    """A multi-line string goes in as a `|` block, and nothing else changes."""
    doc = edits.load(source + KEPT)
    edit(doc)
    assert doc.to_yaml() == expected + KEPT
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda doc: doc["s"].append(TEXT), b"s:\n- 1\n- |\n  x\n  y\n", id="append"
        ),
        pytest.param(
            lambda doc: doc["s"].extend([TEXT]),
            b"s:\n- 1\n- |\n  x\n  y\n",
            id="extend",
        ),
        pytest.param(_assign(("n",), TEXT), b"s:\n- 1\nn: |\n  x\n  y\n", id="new-key"),
    ],
)
def test_a_text_over_more_lines_is_added_as_a_literal_block(
    edit: Callable[[Any], None], expected: bytes
) -> None:
    """An added multi-line string goes in as a `|` block below the entries there."""
    doc = edits.load(b"s:\n- 1\n")
    edit(doc)
    assert doc.to_yaml() == expected
    assert doc.node["s"][-1].style == "literal" or doc.node["n"].style == "literal"


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        pytest.param("\n\n", b"|+\n\n\n", id="only-line-breaks"),
        pytest.param("\nx\n", b"|\n\n  x\n", id="starts-with-a-line-break"),
        pytest.param(
            "# c\n---\n...\n%x\n",
            b"|\n  # c\n  ---\n  ...\n  %x\n",
            id="lines-like-markers",
        ),
        pytest.param("x\ty\n\tz\n", b"|\n  x\ty\n  \tz\n", id="tabs"),
        pytest.param("x  \ny\n", b"|\n  x  \n  y\n", id="trailing-blanks"),
        pytest.param(
            "w " * 50 + "\ny\n", b"|\n  " + b"w " * 50 + b"\n  y\n", id="long-line"
        ),
    ],
)
def test_a_literal_block_holds_any_printable_text(text: str, expected: bytes) -> None:
    """Marker-like lines, tabs, trailing blanks and long lines stay in the block."""
    doc = edits.load(b"a: 1\n" + KEPT)
    doc["a"] = text
    assert doc.to_yaml() == b"a: " + expected + KEPT
    assert yamlrocks.loads(doc.to_yaml())["a"] == text


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"s: [1, 2]\n",
            _assign(("s", 0), TEXT),
            b's: ["x\\ny\\n", 2]\n',
            id="flow-sequence",
        ),
        pytest.param(
            b"m: {a: 1}\n",
            _assign(("m", "a"), TEXT),
            b'm: {a: "x\\ny\\n"}\n',
            id="flow-mapping",
        ),
        pytest.param(
            b"s: [1]\n",
            lambda doc: doc["s"].append(TEXT),
            b's: [1, "x\\ny\\n"]\n',
            id="flow-append",
        ),
        pytest.param(
            b"a: 1\n",
            _assign((TEXT,), 1),
            b'a: 1\nk: {?  x: 1}\n"x\\ny\\n": 1\n',
            id="key",
        ),
        pytest.param(
            b"a: 1\n",
            _assign(("a",), " x\ny\n"),
            b'a: " x\\ny\\n"\n',
            id="leading-blank",
        ),
        pytest.param(
            b"a: 1\n",
            _assign(("a",), "x\ry\n"),
            b'a: "x\\ry\\n"\n',
            id="carriage-return",
        ),
        pytest.param(
            b"a: 1\n",
            _assign(("a",), "x\x07\ny\n"),
            b'a: "x\\x07\\ny\\n"\n',
            id="unprintable",
        ),
        pytest.param(
            b"a: 1\n",
            _assign(("a",), yamlrocks.YAMLRocksScalar(TEXT, style="double")),
            b'a: "x\\ny\\n"\n',
            id="explicit-style",
        ),
    ],
)
def test_a_text_that_cannot_be_a_literal_block_is_quoted(
    source: bytes, edit: Callable[[Any], None], expected: bytes
) -> None:
    """In flow, as a key, with a leading blank, a `\\r` or an own style, it is quoted."""
    doc = edits.load(source + KEPT)
    edit(doc)
    output = doc.to_yaml()
    assert output == (expected if KEPT in expected else expected + KEPT)
    assert yamlrocks.loads(output) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "value", "expected"),
    [
        pytest.param(
            b"a: |-\n  one\n", "two", b"a: |-\n  two\n", id="literal-one-line"
        ),
        pytest.param(
            b"a: |\n  one\n", "  two\n", b"a: |2\n    two\n", id="literal-indented"
        ),
        pytest.param(
            b"a: >\n  one\n  two\n",
            "three four\n",
            b"a: >\n  three four\n",
            id="folded-one-line",
        ),
        pytest.param(
            b"a: >\n  one\n", TEXT, b"a: |\n  x\n  y\n", id="folded-over-more-lines"
        ),
        pytest.param(b"a: |\n  one\n", 5, b"a: 5\n", id="not-a-string"),
        pytest.param(b"a: |\n  one\n", "", b'a: ""\n', id="empty"),
        pytest.param(
            b"a: |\n  one\n",
            yamlrocks.YAMLRocksScalar(TEXT, style="double"),
            b'a: "x\\ny\\n"\n',
            id="explicit-style",
        ),
        pytest.param(
            b"a: |\n\nb: 1\n", "x\n\n", b"a: |+\n  x\n\nb: 1\n", id="over-blank-lines"
        ),
    ],
)
def test_a_string_over_a_block_scalar_keeps_its_style(
    source: bytes, value: Any, expected: bytes
) -> None:
    """A string over `|` stays `|`, over `>` too unless it breaks inside a line."""
    doc = edits.load(source + KEPT)
    doc["a"] = value
    assert doc.to_yaml() == expected + KEPT
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(
            b"s:\n- 1\n- 2\n", ("s", 1), b"s:\n- 1\n- |\n  x\n  y\n", id="last-item"
        ),
        pytest.param(
            b"a: 1\nb: 2\n", ("b",), b"a: 1\nb: |\n  x\n  y\n", id="last-entry"
        ),
        pytest.param(
            b"a: 1\n    # deep\nb: 2\n",
            ("a",),
            b"a: |\n  x\n  y\n# deep\nb: 2\n",
            id="above-a-deeper-comment",
        ),
        pytest.param(
            b"a: 1\n\t# tab\nb: 2\n",
            ("a",),
            b"a: |\n  x\n  y\n# tab\nb: 2\n",
            id="above-a-comment-indented-by-a-tab",
        ),
        pytest.param(
            b"a:\n  # note\n  1\nb: 2\n",
            ("a",),
            b"a:\n  # note\n  |\n  x\n  y\nb: 2\n",
            id="below-a-comment-line",
        ),
        pytest.param(
            b"s:\n-\n   # note\n   1\nb: 2\n",
            ("s", 0),
            b"s:\n-\n   # note\n   |\n   x\n   y\nb: 2\n",
            id="item-below-a-comment-line",
        ),
        pytest.param(b"a: 1\n", ("a",), b"a: |\n  x\n  y\n", id="end-of-file"),
        pytest.param(
            b"a: 1", ("a",), b"a: |\n  x\n  y\n", id="end-of-file-without-line-break"
        ),
        pytest.param(
            b"a: 1\r\nb: 2\r\n", ("a",), b"a: |\r\n  x\r\n  y\r\nb: 2\r\n", id="crlf"
        ),
    ],
)
def test_an_assigned_literal_block_reads_back_as_written(
    source: bytes, path: tuple[Any, ...], expected: bytes
) -> None:
    """The node says `literal`, and the written file loads back to the same tree."""
    doc = edits.load(source)
    _sequence_at(doc, path[:-1])[path[-1]] = TEXT
    output = doc.to_yaml()
    assert output == expected

    node = edits.node_at(doc, path)
    again = edits.node_at(edits.load(output), path)
    assert (node.style, node.value) == ("literal", TEXT)
    assert (again.style, again.value) == ("literal", TEXT)


def test_a_literal_block_without_a_final_line_break_keeps_its_end() -> None:
    """At the end of a file without a line break, a `|-` block ends the same way."""
    doc = edits.load(b"a: 1")
    doc["a"] = "x\ny"
    assert doc.to_yaml() == b"a: |-\n  x\n  y"


@pytest.mark.parametrize(
    ("source", "value", "expected"),
    [
        pytest.param(b"--- a\n--- b\n", TEXT, b"--- |\n  x\n  y\n--- b\n", id="text"),
        pytest.param(
            b"--- |\n  a\n--- b\n", "one", b"--- |-\n  one\n--- b\n", id="over-a-block"
        ),
    ],
)
def test_a_document_of_a_stream_takes_a_literal_block(
    source: bytes, value: str, expected: bytes
) -> None:
    """A text set as one of the documents is a `|` block, the others stay."""
    doc = edits.load(source)
    doc[0] = value
    assert doc.to_yaml() == expected


def test_a_comment_line_below_a_new_entry_moves_out_to_its_column() -> None:
    """A deeper comment below an added literal block moves out, so it stays a comment."""
    doc = edits.load(b"a:\n  k: 1\n     # deep\n" + KEPT)
    doc["a"]["n"] = TEXT
    assert doc.to_yaml() == b"a:\n  k: 1\n  n: |\n    x\n    y\n  # deep\n" + KEPT


@pytest.mark.parametrize(
    ("source", "path"),
    [
        pytest.param(b"--- 'x\n\n  y'\n", (), id="document"),
        pytest.param(b"a: 'x\n\n  y'\n", ("a",), id="quoted-text"),
        pytest.param(b"a: >\n  x\n\n  y\n", ("a",), id="folded-text"),
        pytest.param(b"a: >\n  x\n", ("a",), id="folded-on-one-line"),
        pytest.param(b"a: |-\n  x\n", ("a",), id="literal-on-one-line"),
        pytest.param(b"a: [x]\n", ("a", 0), id="in-flow"),
        pytest.param(b"a: ' x\n\n  y'\n", ("a",), id="leading-blank"),
    ],
)
def test_auto_style_is_the_style_of_a_new_value(
    source: bytes, path: tuple[Any, ...]
) -> None:
    """`node.style = "auto"` picks the style the text gets as a new value, whatever is there."""
    styled = edits.load(source)
    node = edits.node_at(styled, path)
    text = node.value
    node.style = "auto"
    assert yamlrocks.loads(styled.to_yaml()) == styled.to_dict()

    # The same text added next to it: a new key, a new item, or a new document
    # root.
    fresh = edits.load(source)
    if not path:
        # Over the quoted root it would keep its quotes.
        fresh = edits.load(b"--- x\n")
        fresh.node.value = text
        added = fresh.node
    elif isinstance(path[-1], int):
        _sequence_at(fresh, path[:-1]).append(text)
        added = edits.node_at(fresh, (*path[:-1], 1))
    else:
        _sequence_at(fresh, path[:-1])["n"] = text
        added = edits.node_at(fresh, (*path[:-1], "n"))
    assert node.style == added.style


@pytest.mark.parametrize(
    "option", [0, yamlrocks.OPT_YAML_1_1, yamlrocks.OPT_PYYAML_COMPAT]
)
@pytest.mark.parametrize("source", ["k: x\n", "k: [x]\n"], ids=["block", "flow"])
@pytest.mark.parametrize(
    "text", ["=", "==", "on", "y", "?x", "-x", "1_", "5", "12:30", "a,b", "a b"]
)
def test_auto_style_quotes_what_a_new_value_quotes(
    text: str, source: str, option: int
) -> None:
    """`node.style = "auto"` quotes a string exactly where an assignment does."""
    fresh = yamlrocks.loads(source, option=option | yamlrocks.OPT_ROUND_TRIP)
    styled = yamlrocks.loads(
        source.replace("x", f'"{text}"'), option=option | yamlrocks.OPT_ROUND_TRIP
    )

    if "[" in source:
        fresh["k"][0] = text
        styled.node["k"][0].style = "auto"
    else:
        fresh["k"] = text
        styled.node["k"].style = "auto"
    assert yamlrocks.dumps(styled) == yamlrocks.dumps(fresh)


@pytest.mark.parametrize("source", [b"a: 5\n", b"a: on\n", b"a: !!str 5\n"])
def test_auto_style_keeps_a_plain_non_string_or_tagged_scalar(source: bytes) -> None:
    """`node.style = "auto"` leaves a number, a 1.1 boolean, and a tagged text plain."""
    doc = yamlrocks.loads(
        source, option=yamlrocks.OPT_YAML_1_1 | yamlrocks.OPT_ROUND_TRIP
    )
    doc.node["a"].style = "auto"
    assert yamlrocks.dumps(doc) == source


def test_a_literal_block_assigned_into_an_include_lands_in_its_file(tmp_path) -> None:
    """The block is written into the included file, the root file stays as it was."""
    (tmp_path / "part.yaml").write_text("# part\nq: 1\nr: 2\n")
    root = tmp_path / "main.yaml"
    root.write_text("# main\npart: !include part.yaml\nname: x\n")
    doc = yamlrocks.load(root, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES)

    doc["part"]["q"] = TEXT
    assert doc.save() == [str(tmp_path / "part.yaml")]
    assert (tmp_path / "part.yaml").read_text() == "# part\nq: |\n  x\n  y\nr: 2\n"
    assert root.read_text() == "# main\npart: !include part.yaml\nname: x\n"


@pytest.mark.parametrize(
    ("source", "path", "value", "expected"),
    [
        pytest.param(
            b"a:\n  # note\n  x\n",
            ("a",),
            {"q": 1},
            b"a:\n  # note\n  q: 1\n",
            id="mapping",
        ),
        pytest.param(
            b"a:\n  # note\n  x\n", ("a",), [1], b"a:\n  # note\n  - 1\n", id="list"
        ),
        pytest.param(
            b"a:\n  # note\n  &n x\n",
            ("a",),
            {"q": 1},
            b"a:\n  # note\n  &n\n  q: 1\n",
            id="anchored",
        ),
        pytest.param(
            b"s:\n-\n   # note\n   x\n",
            ("s", 0),
            {"q": 1},
            b"s:\n-\n   # note\n   q: 1\n",
            id="item",
        ),
        pytest.param(
            b"s:\n-\n   # note\n   x\n",
            ("s", 0),
            [1],
            b"s:\n-\n   # note\n   - 1\n",
            id="list-in-an-item",
        ),
    ],
)
def test_a_collection_below_a_comment_line_lines_up_with_it(
    source: bytes, path: tuple[Any, ...], value: Any, expected: bytes
) -> None:
    """A collection under a comment line between key or dash and value starts below it."""
    doc = edits.load(source + KEPT)
    _sequence_at(doc, path[:-1])[path[-1]] = value
    assert doc.to_yaml() == expected + KEPT
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "value", "expected"),
    [
        pytest.param(b"a: x\n   \n", TEXT, b"a: |\n  x\n  y\n\n", id="blank-line"),
        pytest.param(
            b"a: x\n\n   # deep\n",
            TEXT,
            b"a: |\n  x\n  y\n\n# deep\n",
            id="blank-line-and-comment",
        ),
        pytest.param(b"a: x\n\n", "x\n\n", b"a: |+\n  x\n\n", id="kept-line-breaks"),
        pytest.param(b"a: |\n   \n", TEXT, b"a: |\n  x\n  y\n", id="empty-block"),
    ],
)
def test_the_blank_lines_below_a_literal_block_make_way_for_it(
    source: bytes, value: str, expected: bytes
) -> None:
    """Blank lines below a new block lose their blanks, or go if it would take them in."""
    doc = edits.load(source + KEPT)
    doc["a"] = value
    assert doc.to_yaml() == expected + KEPT
    assert yamlrocks.loads(doc.to_yaml())["a"] == value


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(
            b's:\n  -\n     # one\n     "  x\\ny"\n',
            ("s", 0),
            b"s:\n  -\n     # one\n     |2-\n      x\n    y\n",
            id="item",
        ),
        pytest.param(
            b'a:\n    # note\n    "  x\\ny"\n',
            ("a",),
            b"a:\n    # note\n    |2-\n    x\n  y\n",
            id="entry",
        ),
    ],
)
def test_an_indentation_indicator_below_a_comment_line_counts_from_the_entry(
    source: bytes, path: tuple[Any, ...], expected: bytes
) -> None:
    """A `|2` body below a comment line is indented from the key or dash, as it reads."""
    doc = edits.load(source + KEPT)
    edits.node_at(doc, path).style = "literal"
    assert doc.to_yaml() == expected + KEPT
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


def test_an_item_added_below_a_moved_comment_line_follows_it() -> None:
    """An item added behind a new block, whose deeper comment moved out, goes below it."""
    doc = edits.load(b"s:\n  - 1\n      # deep\n" + KEPT)
    doc["s"].append("p")
    doc["s"][0] = TEXT
    assert doc.to_yaml() == b"s:\n  - |\n    x\n    y\n  # deep\n  - p\n" + KEPT


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        pytest.param("x\n\n", b"a: 1\nn: |+\n  x\n\n", id="keep"),
        pytest.param(TEXT, b"a: 1\nn: |\n  x\n  y\n", id="clip"),
        pytest.param("x\ny", b"a: 1\nn: |-\n  x\n  y", id="strip"),
    ],
)
def test_a_literal_block_added_at_the_end_of_a_file_without_a_line_break(
    text: str, expected: bytes
) -> None:
    """A block added where the file ends without a line break keeps every line break of its own."""
    doc = edits.load(b"a: 1")
    doc["n"] = text
    assert doc.to_yaml() == expected
    assert yamlrocks.loads(doc.to_yaml())["n"] == text


def test_a_literal_block_assigned_into_a_directory_member_lands_in_its_file(
    tmp_path,
) -> None:
    """Each member takes its own block, the root and the secrets file stay as they were."""
    (tmp_path / "parts").mkdir()
    (tmp_path / "parts" / "one.yaml").write_text("q: text  # c\nr: 1\n")
    (tmp_path / "parts" / "two.yaml").write_text("r: 1\n")
    (tmp_path / "secrets.yaml").write_text("token: abc\n")
    root = tmp_path / "main.yaml"
    root.write_text("parts: !include_dir_named parts\napi: !secret token\n")
    doc = yamlrocks.load(root, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES)

    doc["parts"]["one"]["q"] = TEXT
    doc["parts"]["two"]["n"] = TEXT
    assert sorted(doc.save()) == [
        str(tmp_path / "parts" / "one.yaml"),
        str(tmp_path / "parts" / "two.yaml"),
    ]
    assert (
        tmp_path / "parts" / "one.yaml"
    ).read_text() == "q: |  # c\n  x\n  y\nr: 1\n"
    assert (tmp_path / "parts" / "two.yaml").read_text() == "r: 1\nn: |\n  x\n  y\n"
    assert root.read_text() == "parts: !include_dir_named parts\napi: !secret token\n"
    assert (tmp_path / "secrets.yaml").read_text() == "token: abc\n"


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(
            b"a:\n  # between\n  !e\n",
            ("a",),
            b"a:\n  # between\n  !e |\n  x\n  y\n",
            id="tag",
        ),
        pytest.param(
            b"a:\r\n  # between\r\n  !e\r\n",
            ("a",),
            b"a:\r\n  # between\r\n  !e |\r\n  x\r\n  y\r\n",
            id="tag-crlf",
        ),
        pytest.param(
            b"a:\n  # between\n  !e   # tail\n",
            ("a",),
            b"a:\n  # between\n  !e |   # tail\n  x\n  y\n",
            id="tag-and-comment",
        ),
        pytest.param(
            b"a:\n  # between\n  &a\n",
            ("a",),
            b"a:\n  # between\n  &a |\n  x\n  y\n",
            id="anchor",
        ),
        pytest.param(
            b"s:\n-\n  # between\n  !e\n",
            ("s", 0),
            b"s:\n-\n  # between\n  !e |\n  x\n  y\n",
            id="item",
        ),
        pytest.param(
            b"s:\r\n-\r\n  # between\r\n  !e\r\n",
            ("s", 0),
            b"s:\r\n-\r\n  # between\r\n  !e |\r\n  x\r\n  y\r\n",
            id="item-crlf",
        ),
    ],
)
def test_a_block_header_below_a_comment_line_stays_apart_from_the_tag(
    source: bytes, path: tuple[Any, ...], expected: bytes
) -> None:
    """A `|` written behind the tag or anchor of an empty value has a blank in front."""
    kept = KEPT.replace(b"\n", b"\r\n") if b"\r\n" in source else KEPT
    doc = edits.load(source + kept)
    _sequence_at(doc, path[:-1])[path[-1]] = TEXT
    assert doc.to_yaml() == expected + kept
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"a:\n  # between\n  {k: v}   # tail\n",
            b"a:\n  # between\n  |   # tail\n  x\n  y\n",
            id="flow-mapping",
        ),
        pytest.param(
            b"a:\n  # between\n  !t [1]   # tail\n",
            b"a:\n  # between\n  !t |   # tail\n  x\n  y\n",
            id="tagged-flow-sequence",
        ),
        pytest.param(
            b"a:\n  # between\n  one   # tail\n",
            b"a:\n  # between\n  |   # tail\n  x\n  y\n",
            id="scalar",
        ),
    ],
)
def test_a_value_below_a_comment_line_keeps_the_comment_behind_it(
    source: bytes, expected: bytes
) -> None:
    """The comment behind a value below comment lines stays behind its replacement."""
    doc = edits.load(source + KEPT)
    doc["a"] = TEXT
    assert doc.to_yaml() == expected + KEPT
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "path", "text", "expected"),
    [
        pytest.param(
            b"a: {?  x: 1}\nkey: 1",
            ("key",),
            TEXT,
            b"a: {?  x: 1}\nkey: |\n  x\n  y\n",
            id="value",
        ),
        pytest.param(
            b"a: {?  x: 1}\nkey: [1]   # t",
            ("key",),
            TEXT,
            b"a: {?  x: 1}\nkey: |   # t\n  x\n  y\n",
            id="with-a-comment",
        ),
        pytest.param(
            b"a: {?  x: 1}\r\nkey: [1]   # t",
            ("key",),
            TEXT,
            b"a: {?  x: 1}\r\nkey: |   # t\r\n  x\r\n  y\r\n",
            id="crlf",
        ),
        pytest.param(
            b"s:\n- a: {?  x: 1}\n- 1   # t",
            ("s", 1),
            TEXT,
            b"s:\n- a: {?  x: 1}\n- |   # t\n  x\n  y\n",
            id="item",
        ),
        pytest.param(
            b"a: {?  x: 1}\n? key\n: 1   # t",
            ("key",),
            TEXT,
            b"a: {?  x: 1}\n? key\n: |   # t\n  x\n  y\n",
            id="explicit-key",
        ),
        pytest.param(
            b"a: {?  x: 1}\nkey: |\n  old",
            ("key",),
            "one\n",
            b"a: {?  x: 1}\nkey: |\n  one\n",
            id="over-a-block",
        ),
        pytest.param(
            b"a: {?  x: 1}\nkey: 1",
            ("key",),
            "x\n\n",
            b"a: {?  x: 1}\nkey: |+\n  x\n\n",
            id="keep",
        ),
    ],
)
def test_a_literal_block_replacing_the_last_value_of_a_file_without_a_line_break(
    source: bytes, path: tuple[Any, ...], text: str, expected: bytes
) -> None:
    """The last value of a file ending without a line break is replaced in place."""
    doc = edits.load(source)
    _sequence_at(doc, path[:-1])[path[-1]] = text
    assert doc.to_yaml() == expected
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"a: {?  x: 1}\n? |\n  bk\n: [1]   # t\nz: 1\n",
            b"a: {?  x: 1}\n? |\n  bk\n: |   # t\n  x\n  y\nz: 1\n",
            id="comment",
        ),
        pytest.param(
            b"a: {?  x: 1}\r\n? |\r\n  bk\r\n: [1]\r\nz: 1\r\n",
            b"a: {?  x: 1}\r\n? |\r\n  bk\r\n: |\r\n  x\r\n  y\r\nz: 1\r\n",
            id="crlf",
        ),
    ],
)
def test_a_literal_block_under_a_block_scalar_key_is_written_in_place(
    source: bytes, expected: bytes
) -> None:
    """The value of a `? |` key takes the block on the line of its `:`."""
    doc = edits.load(source)
    doc["bk\n"] = TEXT
    assert doc.to_yaml() == expected
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    "value",
    [
        pytest.param(TEXT, id="text"),
        pytest.param(
            yamlrocks.YAMLRocksScalar(TEXT, style="literal"), id="literal-scalar"
        ),
    ],
)
def test_a_rebuilt_document_ending_in_a_block_outdents_the_comment_after_it(
    value: Any,
) -> None:
    """An indented comment line kept between two documents moves out of the block."""
    doc = edits.load(b"k:\n  : 1\n       # deep\n---\nother: doc\n")
    doc[0]["k"]["nk"] = value
    output = doc.to_yaml()
    assert output == b"k:\n  : 1\n  nk: |\n    x\n    y\n# deep\n---\nother: doc\n"
    assert yamlrocks.loads_all(output) == doc.to_dict()


#: The stream the cases below edit: a comment line between its first two
#: documents, and a flow mapping in its last that takes a key the splice cannot
#: write in place.
STREAM = b"k: 1\n       # deep\n---\nother: doc\n---\nm: {a: 1}\n"


@pytest.mark.parametrize(
    ("source", "value", "expected"),
    [
        pytest.param(STREAM, TEXT, b"k: |\n  x\n  y\n# deep\n", id="text"),
        pytest.param(
            STREAM.replace(b"\n", b"\r\n"),
            TEXT,
            b"k: |\r\n  x\r\n  y\r\n# deep\r\n",
            id="crlf",
        ),
        pytest.param(
            STREAM.replace(b"       # deep", b"\n  # deep"),
            TEXT,
            b"k: |\n  x\n  y\n\n# deep\n",
            id="blank-line-before",
        ),
        pytest.param(STREAM, "x\ny", b"k: |-\n  x\n  y\n# deep\n", id="strip"),
        pytest.param(
            STREAM,
            yamlrocks.YAMLRocksScalar(TEXT, style="literal"),
            b"k: |\n  x\n  y\n# deep\n",
            id="literal-scalar",
        ),
        pytest.param(
            STREAM.replace(b"       # deep", b"\n  # deep"),
            "x\n\n",
            b"k: |+\n  x\n\n...\n\n  # deep\n",
            id="keep",
        ),
    ],
)
def test_a_spliced_document_ending_in_a_block_outdents_the_comment_after_it(
    source: bytes, value: Any, expected: bytes
) -> None:
    """Next to a rebuilt document, the comment line after a new block moves out of it."""
    doc = edits.load(source)
    doc[0]["k"] = value
    doc[2]["m"]["b"] = 2
    output = doc.to_yaml()
    line_break = b"\r\n" if b"\r\n" in source else b"\n"
    assert output.startswith(expected)
    assert output.endswith(b"m: {a: 1, b: 2}" + line_break)
    assert yamlrocks.loads_all(output) == doc.to_dict()


def test_a_keep_block_written_as_it_was_ends_its_document_before_the_lines_after_it() -> (
    None
):
    """A `|+` kept from the source takes no line between documents in, even one of a tab."""
    doc = edits.load(
        b"s: v\nlast: |+\n  x\n\t\n        # deep\n---\nother: doc\n---\nm: {a: 1}\n"
    )
    doc[0]["s"] = TEXT
    doc[2]["m"]["b"] = 2
    output = doc.to_yaml()
    assert output.startswith(
        b"s: |\n  x\n  y\nlast: |+\n  x\n...\n\t\n        # deep\n---\n"
    )
    assert yamlrocks.loads_all(output) == doc.to_dict()


def test_dumps_writes_a_text_over_more_lines_as_before() -> None:
    """`dumps()` on plain data is untouched by the round-trip choice."""
    assert yamlrocks.dumps({"a": TEXT, "s": [TEXT], "f": " x\ny\n"}) == (
        b'a: |\n  x\n  y\ns:\n  - |\n    x\n    y\nf: " x\\ny\\n"\n'
    )


def test_an_empty_block_as_a_document_ends_before_the_comment_after_it() -> None:
    """An empty `|` root has no indentation, so `...` keeps the next comment out."""
    doc = edits.load(b"a: 1\n       # deep\n---\nother: doc\n---\nlast: 1\n")
    doc[0] = yamlrocks.YAMLRocksScalar("", style="literal")
    doc[2] = "changed"
    output = doc.to_yaml()

    assert output == b"|-\n\n...\n       # deep\n---\nother: doc\n---\nchanged\n"
    assert yamlrocks.loads_all(output) == ["", {"other": "doc"}, "changed"]


@pytest.mark.parametrize("included", [b"|\n  text\n", b"|+\n  text\n\n"])
def test_an_include_ending_a_document_leaves_the_lines_after_it(
    tmp_path: Path, included: bytes
) -> None:
    """A document ending in `!include` ends in no block scalar, whatever the file holds."""
    (tmp_path / "inc.yaml").write_bytes(included)
    main = tmp_path / "main.yaml"
    main.write_bytes(
        b"a: 1\nb: !include inc.yaml\n   # deep\n---\nother: doc\n---\nlast: 1\n"
    )
    doc = yamlrocks.load(main, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES)
    doc[0]["a"] = 2
    doc[2] = "changed"

    assert doc.to_yaml() == (
        b"a: 2\nb: !include inc.yaml\n   # deep\n---\nother: doc\n---\nchanged\n"
    )
