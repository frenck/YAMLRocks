"""Comments above a `---` stay above it when a document is rebuilt.

Such a comment is one above the document the `---` opens: it is part of that
document's `comment_before`, and goes when the document does. Only the place
it is written in is special, and text above it may never take it in.
"""

from __future__ import annotations

import pathlib
from collections.abc import Callable
from typing import Any

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP
LINE_BREAKS = pytest.mark.parametrize(
    "line_break", [b"\n", b"\r\n", b"\r"], ids=["lf", "crlf", "cr"]
)


def rebuild(source: bytes) -> bytes:
    """The stream rebuilt, checked to hold the same data and to be stable."""
    output = reemit.emit_from_tree(yamlrocks.loads(source, option=RT))

    assert reemit.data_of(output) == reemit.data_of(source)
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output
    return output


@LINE_BREAKS
@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"# c\n---\na: 1\n", id="mapping"),
        pytest.param(b"# c\n---\n- 1\n", id="list"),
        pytest.param(b"# c\n---\nx\n", id="scalar"),
        pytest.param(b"# c\n---\n[1, 2]\n", id="flow-list"),
        pytest.param(b"# c\n---\n&a\nk: 1\n", id="anchor-on-its-own-line"),
        pytest.param(b"\xef\xbb\xbf# c\n---\na: 1\n", id="byte-order-mark"),
        pytest.param(b"#!/bin/x\n#c \n---  \na: 1\n", id="signs-and-line-ends"),
        pytest.param(b"# c\n%YAML 1.2\n---\na: 1\n", id="above-a-directive"),
        # On both sides of the marker.
        pytest.param(b"# c\n# d\n---\n# e\na: 1\n", id="both-sides"),
        # Blank lines, empty ones and ones that hold spaces or tabs.
        pytest.param(b"# c\n\n---\na: 1\n", id="blank-line-below"),
        pytest.param(b"\n# c\n---\na: 1\n", id="blank-line-above"),
        pytest.param(b"\n \n# c\n\t\n\n# d\n  \n---\n \n# e\n\na: 1\n", id="blanks"),
        # Columns, also with a root that does not start in the first one.
        pytest.param(b"  # c\n---\na: 1\n", id="indented"),
        pytest.param(b"# c\n---\n  # d\n  a: 1\n", id="indented-root"),
        pytest.param(b"    # c\n  # d\n---\n  - 1\n", id="indented-list"),
        # Between two documents.
        pytest.param(b"a: 1\n# c\n---\nb: 2\n", id="between"),
        pytest.param(b"---\na: 1\n\n# c\n\n---\n\nb: 2\n", id="between-blank-lines"),
        pytest.param(b"---\na: 1\n \n# c\n\t\n---\nb: 2\n", id="between-blanks"),
        pytest.param(b"a:\n  b: 1\n  # c\n# d\n---\nb: 2\n", id="in-line-with-a-block"),
        pytest.param(b"# a\n---\na: 1\n# b\n---\nb: 2\n# c\n---\nc: 3\n", id="three"),
        # Below a block scalar.
        pytest.param(b"a: |\n  t\n# c\n---\nb: 1\n", id="literal"),
        pytest.param(b"a: |+\n  t\n\n# c\n\n---\nb: 1\n", id="keep-scalar"),
        pytest.param(b"a:\n  b: |\n    t\n  # c\n---\nb: 1\n", id="nested-literal"),
        pytest.param(b"a: |\n  t\n # c\n---\nb: 1\n", id="left-of-a-literal"),
        pytest.param(b"|\n  t\n# c\n---\nb: 1\n", id="root-literal"),
        pytest.param(b"---\n|\nt\n...\n# c\n---\nb: 1\n", id="unindented-root-literal"),
        pytest.param(b"---\n|\n...\n# c\n---\nb: 1\n", id="empty-root-literal"),
        # Next to empty documents.
        pytest.param(b"# c\n---\n---\na: 1\n", id="above-an-empty-first-document"),
        pytest.param(b"a: 1\n# c\n---\n---\nb: 2\n", id="above-an-empty-document"),
        pytest.param(
            b"a: 1\n\n# c\n\n---\n# e\n---\nb: 2\n", id="above-a-commented-one"
        ),
        pytest.param(b"a: 1\n---\n# c\n---\nb: 2\n", id="below-an-empty-document"),
        pytest.param(b"a: 1\n# c\n---\n", id="above-an-empty-last-document"),
        pytest.param(
            b"a: 1\n...\n# c\n%YAML 1.2\n---\n---\nb: 2\n",
            id="above-an-empty-directive",
        ),
    ],
)
def test_a_rebuild_keeps_comments_above_a_marker(
    source: bytes, line_break: bytes
) -> None:
    """A comment above a `---` is written there, with its blank lines and its column."""
    source = source.replace(b"\n", line_break)

    assert rebuild(source) == source


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"%YAML 1.2\n# c\n---\na: 1\n",
            b"# c\n%YAML 1.2\n---\na: 1\n",
            id="below-a-directive",
        ),
    ],
)
def test_comments_a_rebuild_moves_near_a_marker(source: bytes, expected: bytes) -> None:
    """A comment moves above a directive."""
    assert rebuild(source) == expected


def test_a_line_of_text_above_a_marker_is_no_comment() -> None:
    """A `#` line indented as a block scalar's text stays text of that scalar."""
    source = b"a: |\n  t\n  # c\n---\nb: 1\n"
    doc = yamlrocks.loads(source, option=RT)

    assert rebuild(source) == source
    assert doc.to_dict() == [{"a": "t\n# c\n"}, {"b": 1}]


def test_comments_above_a_marker_belong_to_the_document_below_it() -> None:
    """`comment_before` of a root and of its first key holds the comments on both sides of the `---`."""
    doc = yamlrocks.loads(b"# c\n\n# d\n---\n# e\na: 1\n", option=RT)

    assert doc.node.comment_before == "c\nd\ne"
    assert doc.node["a"].comment_before == "c\nd\ne"


STREAM = b"# a\n---\na: 1\nk: 0\n# b\n\n---\nb: 2\n\n# c\n---\nc: 3\n"


@LINE_BREAKS
@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda doc: doc[0].__setitem__("a", 9),
            STREAM.replace(b"a: 1", b"a: 9"),
            id="set-a-value",
        ),
        pytest.param(
            lambda doc: doc[1].__setitem__("n", 9),
            STREAM.replace(b"b: 2\n", b"b: 2\nn: 9\n"),
            id="add-a-key",
        ),
        pytest.param(
            lambda doc: doc[0].__delitem__("a"),
            STREAM.replace(b"a: 1\n", b""),
            id="delete-the-first-key",
        ),
        pytest.param(
            lambda doc: doc.__delitem__(0),
            b"# b\n\n---\nb: 2\n\n# c\n---\nc: 3\n",
            id="delete-the-first-document",
        ),
        pytest.param(
            lambda doc: doc.__delitem__(1),
            b"# a\n---\na: 1\nk: 0\n# c\n---\nc: 3\n",
            id="delete-a-document-between",
        ),
        pytest.param(
            lambda doc: doc.__delitem__(2),
            b"# a\n---\na: 1\nk: 0\n# b\n\n---\nb: 2\n",
            id="delete-the-last-document",
        ),
    ],
)
def test_edits_leave_comments_above_a_marker(
    edit: Callable[[Any], None], expected: bytes, line_break: bytes
) -> None:
    """An edit leaves these comments where they are, and a deleted document takes its own along."""
    doc = yamlrocks.loads(STREAM.replace(b"\n", line_break), option=RT)

    edit(doc)

    output = reemit.emit_both_ways(doc)
    assert output == expected.replace(b"\n", line_break)
    assert yamlrocks.loads_all(output) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"a: |\n  t\n---\nb: 1\n  # c\n# d\n---\nc: 1\n",
            b"a: |\n  t\n# c\n# d\n---\nc: 1\n",
            id="literal",
        ),
        pytest.param(
            b"a: |+\n  t\n\n---\nb: 1\n\n  # c\n---\nc: 1\n",
            b"a: |+\n  t\n\n# c\n---\nc: 1\n",
            id="keep-scalar",
        ),
        pytest.param(
            b"a:\n  b: |\n    t\n---\nb: 1\n   # c\n---\nc: 1\n",
            b"a:\n  b: |\n    t\n   # c\n---\nc: 1\n",
            id="scalar-that-ends-a-block",
        ),
        # A line of a space and a tab is text, and sets the column of the text.
        pytest.param(
            b"a: |\n \t\n    deep\n---\nb: 1\n  # c\n---\nc: 1\n",
            b"a: |\n \t\n    deep\n# c\n---\nc: 1\n",
            id="text-that-starts-with-a-line-of-a-tab",
        ),
        pytest.param(
            b"---\n|\nt\n---\nb: 1\n# c\n---\nc: 1\n",
            b"---\n|\nt\n...\n# c\n---\nc: 1\n",
            id="unindented-root-literal",
        ),
        # Nothing to keep out of.
        pytest.param(
            b"a:\n  b: 1\n---\nb: 1\n  # c\n---\nc: 1\n",
            b"a:\n  b: 1\n  # c\n---\nc: 1\n",
            id="block-without-a-text",
        ),
    ],
)
def test_a_comment_above_a_marker_never_joins_the_text_above(
    source: bytes, expected: bytes
) -> None:
    """A comment that ends up below a block scalar of another document stays a comment."""
    doc = yamlrocks.loads(source, option=RT)
    del doc[1]

    output = reemit.emit_both_ways(doc)
    assert output == expected
    assert yamlrocks.loads_all(output) == doc.to_dict()
    assert rebuild(output) == output


@pytest.mark.parametrize(
    "first",
    [
        pytest.param(b"a: |\n  t\n", id="literal"),
        pytest.param(b"a: |+\n  t\n\n", id="keep-scalar"),
        pytest.param(b"a:\n  b: |\n    t\n", id="nested-literal"),
        pytest.param(b"- |\n  t\n", id="list-item"),
        pytest.param(b"|\n  t\n", id="root-literal"),
        pytest.param(b"---\n|\nt\n", id="unindented-root-literal"),
    ],
)
@pytest.mark.parametrize("comment", [b"# c\n", b"  # c\n", b"    # c\n      # d\n"])
def test_a_document_end_marker_keeps_a_comment_out_of_the_text_above(
    first: bytes, comment: bytes
) -> None:
    """The `...` below an untouched text is written back when the document below it is rebuilt."""
    doc = yamlrocks.loads(
        first + b"...\n" + comment + b"---\nb: {k: [1,\n  2]}\n", option=RT
    )

    # A key in a flow mapping has the second document rebuilt.
    doc[1]["b"]["n"] = 1

    assert doc.to_yaml() == first + b"...\n" + comment + (
        b"---\nb: {k: [1,\n  2], n: 1}\n"
    )
    # So it is in a rebuild of both.
    assert first + b"...\n" + comment in reemit.emit_from_tree(doc)
    assert yamlrocks.loads_all(reemit.emit_from_tree(doc)) == doc.to_dict()


@pytest.mark.parametrize(
    "first",
    [
        pytest.param(b"a: |\n  t\n", id="literal"),
        pytest.param(b"a:\n  b: |+\n    t\n\n", id="nested-keep-scalar"),
        pytest.param(b"|\n  t\n", id="root-literal"),
        pytest.param(b"---\n|\nt\n", id="unindented-root-literal"),
    ],
)
@pytest.mark.parametrize("comment", [b"# c\n", b"  # c\n", b"    # c\n  # d\n"])
@pytest.mark.parametrize("value", [{"c": 2}, None, "x"])
def test_a_replaced_root_keeps_its_comment_out_of_the_text_above(
    first: bytes, comment: bytes, value: object
) -> None:
    """The `...` above a root set anew stays, and so does the comment below that."""
    doc = yamlrocks.loads(first + b"...\n" + comment + b"---\nb: 1\n", option=RT)

    doc[1].node.value = value

    for output in (doc.to_yaml(), reemit.emit_from_tree(doc)):
        assert yamlrocks.loads_all(output) == doc.to_dict()
        assert b"# c\n" in output


@pytest.mark.parametrize("text", ["x\ny\n", "x\n\n", "\n", "x"])
@pytest.mark.parametrize("position", ["value", "root"])
def test_a_new_text_above_a_marker_takes_no_comment_in(
    text: str, position: str
) -> None:
    """A text set right above such comments is written without them, next to a rebuilt document."""
    doc = yamlrocks.loads(
        b"---\na: 1\n\n   # c\n# d\n---\nb: {k: [1,\n  2]}\n", option=RT
    )

    if position == "value":
        doc[0]["a"] = text
    else:
        doc[0] = text
    # A key in a flow mapping has the second document rebuilt.
    doc[1]["b"]["n"] = 1

    for output in (doc.to_yaml(), reemit.emit_from_tree(doc)):
        assert yamlrocks.loads_all(output) == doc.to_dict()
        assert yamlrocks.loads(output, option=RT)[1].node.comment_before == "c\nd"
        assert output.endswith(b"# c\n# d\n---\nb: {k: [1,\n  2], n: 1}\n")


def test_a_comment_set_above_a_document_goes_below_its_marker() -> None:
    """A new `comment_before` stands below the `---`, and the loaded one gets its place back."""
    source = b"  # c\n\n# d\n---\n# e\na: 1\n"
    doc = yamlrocks.loads(source, option=RT)

    doc.node.comment_before = "new"
    assert reemit.emit_both_ways(doc) == b"---\n# new\na: 1\n"

    doc.node.comment_before = None
    assert reemit.emit_both_ways(doc) == b"---\na: 1\n"

    doc.node.comment_before = "c\nd\ne"
    assert reemit.emit_both_ways(doc) == source


def test_clearing_a_comment_above_a_marker_keeps_the_blank_line_above_it() -> None:
    """The blank lines a document ends with stay when the comment below them goes."""
    doc = yamlrocks.loads(b"a: 1\n\n# c\n---\nb: 2\n", option=RT)

    doc[1].node.comment_before = None

    assert reemit.emit_both_ways(doc) == b"a: 1\n\n---\nb: 2\n"


def test_an_emptied_document_keeps_the_blank_lines_above_its_marker() -> None:
    """The blank lines above a deleted last key do not go above the `---`."""
    doc = yamlrocks.loads(b"# c\n---\n&x\n\na: 1\n", option=RT)

    del doc["a"]

    assert reemit.emit_from_tree(doc) == b"# c\n---\n&x {}\n"


def test_an_included_file_keeps_its_comments_above_a_marker(
    tmp_path: pathlib.Path,
) -> None:
    """Comments above the `---` of a file and of the one it includes stay in their files."""
    child = b"\n# licence\n\n---\nx: 1\n# d\n---\ny: 1\n"
    (tmp_path / "x.yaml").write_bytes(child)
    source = b"# c\n---\n!include x.yaml\n"
    doc = yamlrocks.loads(
        source, option=RT | yamlrocks.OPT_INCLUDES, include_dir=str(tmp_path)
    )

    assert reemit.emit_from_tree(doc) == source
    assert list(reemit.emit_includes_from_tree(doc).values()) == [child]


@pytest.mark.parametrize(
    "middle",
    [
        pytest.param(b"---\n|\n  t\n", id="literal"),
        pytest.param(b"--- >\n  t\n  u\n", id="folded-on-the-marker-line"),
        pytest.param(b"---\nk: |\n    t\n", id="nested-literal"),
        pytest.param(b"---\nk:\n  m: |+\n    t\n\n", id="kept-line-breaks"),
        pytest.param(b"---\n- |\n  t\n", id="list-item"),
        pytest.param(b"---\n|2\n   t\n", id="indentation-indicator"),
        pytest.param(b"---\nk: |\n \t\n    t\n", id="text-that-starts-with-a-tab"),
    ],
)
@pytest.mark.parametrize(
    "first",
    [
        pytest.param(b"  # g\n---\na: 1\n", id="indented-comment"),
        pytest.param(b"\n \n  # g\n---\na: 1\n", id="below-blank-lines"),
        pytest.param(b"    # g\n---\n- 1\n", id="above-a-list"),
        pytest.param(b"  # g\n---\n!t\na: 1\n", id="above-a-tagged-mapping"),
    ],
)
def test_a_document_set_below_a_block_scalar_keeps_its_comment_out_of_the_text(
    first: bytes, middle: bytes
) -> None:
    """A document set over the one below an unchanged block scalar brings its comment as a comment."""
    doc = yamlrocks.loads(first + middle + b"---\nb: 1\n", option=RT)
    text = doc.to_dict()[1]

    doc[2] = doc[0].node

    for output in (doc.to_yaml(), reemit.emit_from_tree(doc)):
        assert yamlrocks.loads_all(output) == doc.to_dict()
        assert yamlrocks.loads_all(output)[1] == text
        assert output.count(b"# g") == 2


@pytest.mark.parametrize(
    ("middle", "comment"),
    [
        pytest.param(b"---\nk: |\n    t\n", b"  # g\n", id="left-of-the-text"),
        pytest.param(b"---\n|\n  t\n", b"# g\n", id="at-the-column-of-the-text"),
        pytest.param(b"---\nk: |\n   t\n", b"  # g\n", id="one-left-of-the-text"),
        pytest.param(
            b"---\nk: |4\n      t\n", b"  # g\n", id="left-of-a-text-with-an-indicator"
        ),
        pytest.param(b"---\nk: |1\n  t\n", b"# g\n", id="in-a-text-with-an-indicator"),
        pytest.param(b"---\nk: |2\n\n", b"# g\n", id="below-a-text-without-a-line"),
    ],
)
def test_a_comment_set_below_a_block_scalar_moves_only_out_of_the_text(
    middle: bytes, comment: bytes
) -> None:
    """A comment a document brings below an unchanged block scalar keeps its column left of the text."""
    doc = yamlrocks.loads(b"  # g\n---\na: 1\n" + middle + b"---\nb: 1\n", option=RT)

    doc[2] = doc[0].node

    expected = b"  # g\n---\na: 1\n" + middle + comment + b"---\na: 1\n"
    assert doc.to_yaml() == expected
    assert yamlrocks.loads_all(expected) == doc.to_dict()


def test_a_comment_below_a_text_with_an_indicator_stays_next_to_an_edit() -> None:
    """An edit of the next document leaves a comment left of a text with an indentation indicator."""
    source = b"a: |2\n    t\n # c\n---\nflow: {k: 1}\n"
    doc = yamlrocks.loads(source, option=RT)

    doc[1]["flow"]["n"] = 2

    assert doc.to_yaml() == b"a: |2\n    t\n # c\n---\nflow: {k: 1, n: 2}\n"
