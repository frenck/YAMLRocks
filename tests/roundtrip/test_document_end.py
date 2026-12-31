"""The `...` that ends a document, in a document rebuilt from its tree."""

from __future__ import annotations

import pathlib

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

LINE_BREAKS = pytest.mark.parametrize(
    "line_break", [b"\n", b"\r\n", b"\r"], ids=["lf", "crlf", "cr"]
)

#: Streams with a `...` that a rebuild writes byte for byte.
LAYOUTS = [
    # Closing the only document.
    pytest.param(b"a: 1\n...\n", id="mapping"),
    pytest.param(b"- 1\n...\n", id="sequence"),
    pytest.param(b"x\n...\n", id="scalar"),
    pytest.param(b"{a: 1}\n...\n", id="flow"),
    pytest.param(b"---\na: 1\n...\n", id="below-a-start-marker"),
    pytest.param(b"%YAML 1.2\n---\na: 1\n...\n", id="below-a-directive"),
    pytest.param(b"a: 1\n...", id="no-final-line-break"),
    pytest.param(b"a: 1\n...\n\n\n", id="blank-lines-at-the-end"),
    # What its line holds behind it.
    pytest.param(b"a: 1\n...  \n", id="blanks-behind"),
    pytest.param(b"a: 1\n... # c\n", id="comment-behind"),
    pytest.param(b"a: 1\n...\t#c \n# d\n", id="unspaced-comment-behind"),
    # Next to comments and blank lines.
    pytest.param(b"a: 1\n\n...\n", id="below-a-blank-line"),
    pytest.param(b"a: 1\n  \n\n...\n", id="below-a-line-of-blanks"),
    pytest.param(b"a: 1\n# c    \n...\n", id="below-a-comment"),
    pytest.param(b"a:\n  b: 1\n  # c\n# d\n...\n", id="below-an-indented-comment"),
    pytest.param(b"a: 1\n\n...\n# c\n", id="above-a-comment"),
    pytest.param(b"a:\n  b: 1\n...\n  # c\n", id="above-an-indented-comment"),
    pytest.param(b"a: 1\n# c\n\n...\n\n# d\n\n# e\n", id="between-comments"),
    # Below a block scalar.
    pytest.param(b"a: |\n  t\n...\n", id="below-a-clipped-scalar"),
    pytest.param(b"a: |+\n  t\n\n...\n", id="below-a-kept-scalar"),
    pytest.param(b"a: |-\n  t\n\n...\n", id="blank-line-below-a-stripped-scalar"),
    pytest.param(b"a: |\n  t\n...", id="below-a-scalar-no-final-line-break"),
    pytest.param(b"a: |\n  t\n...\n\n", id="below-a-scalar-blank-line-at-the-end"),
    pytest.param(b"a: |\n  t\n...\n  # c\n", id="between-a-scalar-and-a-comment"),
    pytest.param(b"---\n|\nt\n... # c\n# d\n", id="below-an-unindented-root-scalar"),
    # Between documents.
    pytest.param(b"---\na: 1\n...\n---\nb: 2\n...\n", id="every-document"),
    pytest.param(b"a: 1\n...\nb: 2\n", id="no-start-marker"),
    pytest.param(b"a: 1\n\n...\nb:\n  x: 1\n", id="blank-line-no-start-marker"),
    pytest.param(b"a: 1\n...\n\n  # c\n\nb: 2\n", id="comment-no-start-marker"),
    pytest.param(b"a: 1\n# c\n...\n\n# d\n---\nb: 2\n", id="comments-start-marker"),
    pytest.param(b"a: |\n  t\n...\n  # c\n---\nb: 2\n", id="scalar-above-a-comment"),
    pytest.param(b"a: 1\n...\n\n%YAML 1.2\n---\nb: 2\n", id="above-a-directive"),
    pytest.param(b"a: 1\n... # c\n---\n# d\n---\nb: 2\n", id="above-an-empty-document"),
    pytest.param(b"a: 1\n...\n\n---\n# d\n", id="above-an-empty-last-document"),
]


@pytest.mark.parametrize("source", LAYOUTS)
@LINE_BREAKS
def test_a_rebuild_keeps_the_end_marker(source: bytes, line_break: bytes) -> None:
    """A `...` is rebuilt where it was, with its line and the lines around it."""
    source = source.replace(b"\n", line_break)

    rebuilt = reemit.emit_from_tree(yamlrocks.loads(source, option=RT))

    assert rebuilt == source
    assert reemit.emit_from_tree(yamlrocks.loads(rebuilt, option=RT)) == source


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b"a: 1\n...\n...\n", b"a: 1\n...\n", id="repeated"),
        pytest.param(b"--- a\n...\n", b"---\na\n...\n", id="content-behind-the-start"),
    ],
)
def test_what_a_rebuild_normalizes_around_an_end_marker(
    source: bytes, expected: bytes
) -> None:
    """A second `...` in a row goes, and content on the line of a `---` moves below it."""
    assert reemit.emit_from_tree(yamlrocks.loads(source, option=RT)) == expected


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"a: {b: 1}\n...\n", b"a: {\n    b: 1 # n\n  }\n...\n", id="at-the-end"
        ),
        pytest.param(
            b"a: {b: 1}\n\n... # c\n# d\n",
            b"a: {\n    b: 1 # n\n  }\n\n... # c\n# d\n",
            id="above-a-comment",
        ),
    ],
)
def test_an_edit_that_rebuilds_the_document_keeps_the_end_marker(
    source: bytes, expected: bytes
) -> None:
    """A comment set in a flow collection rebuilds the document, `...` and all."""
    doc = yamlrocks.loads(source, option=RT)

    doc.node["a"]["b"].comment = "n"

    assert reemit.emit_both_ways(doc) == expected


@pytest.mark.parametrize("separator", [b"...\n", b"\n... # c\n\n", b"...\n# c\n---\n"])
@pytest.mark.parametrize("edited", [0, 1])
@pytest.mark.parametrize("rebuilds", [False, True], ids=["in-place", "rebuilt"])
def test_an_edit_in_a_stream_writes_every_end_marker_once(
    separator: bytes, edited: int, rebuilds: bool
) -> None:
    """The `...` between two documents is there once, whichever of them changed."""
    documents = [b"a: {k: 1}\n", b"a: {k: 1}\n"]
    doc = yamlrocks.loads(separator.join(documents) + b"...\n", option=RT)

    if rebuilds:
        doc[edited].node["a"]["k"].comment = "n"
        documents[edited] = b"a: {\n    k: 1 # n\n  }\n"
    else:
        doc[edited]["a"]["k"] = 2
        documents[edited] = b"a: {k: 2}\n"

    assert reemit.emit_both_ways(doc) == separator.join(documents) + b"...\n"


@pytest.mark.parametrize("value", [None, "x", "%x", "", [], {"c": 1}, "t\n\n"])
@pytest.mark.parametrize("replaced", [0, 1])
def test_a_replaced_document_keeps_its_end_marker(value: object, replaced: int) -> None:
    """The `...` belongs to the place of a document, not to the value there."""
    doc = yamlrocks.loads(b"a: 1\n...\nb: 2\n...\n", option=RT)

    doc[replaced] = value

    output = reemit.emit_both_ways(doc)
    assert output.count(b"...\n") == 2
    assert yamlrocks.loads_all(output) == doc.to_dict()


def test_a_deleted_document_takes_its_end_marker_along() -> None:
    """Without the document that had the `...`, the next one is separated by a `---`."""
    doc = yamlrocks.loads(b"a: 1\n---\nb: 2\n...\nc: 3\n", option=RT)

    del doc[1]

    assert reemit.emit_both_ways(doc) == b"a: 1\n---\nc: 3\n"


def test_a_comment_above_an_end_marker_belongs_to_the_document_it_ends() -> None:
    """The comments on the two sides of a `...` are of the two documents there."""
    doc = yamlrocks.loads(b"a: 1\n# c\n...\n# d\nb: 2\n", option=RT)

    assert doc[0].node.comment_after == "c"
    assert doc[1].node.comment_before == "d"


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b"a: 1\n# c\n...\n", b"a: 1\n# n\n...\n", id="above"),
        pytest.param(b"a: 1\n...\n# c\n", b"a: 1\n...\n# n\n", id="below"),
        pytest.param(b"a: 1\n...\n", b"a: 1\n# n\n...\n", id="new"),
    ],
)
def test_a_comment_set_after_a_document_stays_on_its_side_of_the_end_marker(
    source: bytes, expected: bytes
) -> None:
    """`comment_after` of a root writes the new lines where the old ones were."""
    doc = yamlrocks.loads(source, option=RT)

    doc.node.comment_after = "n"

    assert reemit.emit_both_ways(doc) == expected


@pytest.mark.parametrize("end", [b"", b"...\n", b"...\n---\nb: 1\n"])
def test_a_comment_below_a_replaced_list_is_written_once(end: bytes) -> None:
    """The comment below a list at the column of its key moves in below the new value."""
    doc = yamlrocks.loads(b"a:\n- 1\n# c\n" + end, option=RT)

    root = doc[0] if b"---" in end else doc
    root["a"] = {"n": 1}

    assert reemit.emit_both_ways(doc) == b"a:\n  n: 1\n  # c\n" + end


@pytest.mark.parametrize(
    "child", [b"b: 1\n...\n", b"---\nb: 1\n\n... # c\n# d\n", b"b: 1\n...\nc: 2\n"]
)
def test_an_included_file_keeps_its_end_marker(
    tmp_path: pathlib.Path, child: bytes
) -> None:
    """The `...` of an included file is written in that file, not in the one including it."""
    (tmp_path / "main.yaml").write_bytes(b"a: !include child.yaml\n...\n")
    (tmp_path / "child.yaml").write_bytes(child)
    doc = yamlrocks.load(tmp_path / "main.yaml", option=RT | yamlrocks.OPT_INCLUDES)

    assert reemit.emit_from_tree(doc) == b"a: !include child.yaml\n...\n"
    assert list(reemit.emit_includes_from_tree(doc).values()) == [child]

    doc["a"]["b"] = 5
    doc.save()

    assert (tmp_path / "child.yaml").read_bytes() == child.replace(b"b: 1", b"b: 5")
