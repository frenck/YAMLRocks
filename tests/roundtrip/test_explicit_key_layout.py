"""A block collection on the line of its `?` or `:`, in a document rebuilt from its tree."""

from __future__ import annotations

import pathlib

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

#: Explicit keys and values that a rebuild writes byte for byte.
LAYOUTS = [
    # The value on the line of its `:`.
    pytest.param(b"? k\n: a: 1\n  b: 2\n", id="mapping"),
    pytest.param(b"? k\n: - 1\n  - 2\n", id="list"),
    pytest.param(b"? k\n:   a: 1\n    b: 2\n", id="mapping-further-in"),
    pytest.param(b"? k\n:    - 1\n     - 2\n", id="list-further-in"),
    pytest.param(b"? ''\n: type: array\n  items: 1\n", id="empty-text-key"),
    pytest.param(b"? k\n: a: 1 # c\n  b: 2\n", id="comment-behind-the-first-entry"),
    pytest.param(b"? k\n: a: 1\n  # c\n  b: 2\n", id="comment-above-the-second"),
    pytest.param(b"? k\n: a: 1\n  # c\n", id="comment-below-the-last"),
    pytest.param(b"? k\n: &x a: 1\n", id="anchor-on-the-first-key"),
    pytest.param(b"? k\n: a:\n    b: 1\n", id="nested-mapping"),
    pytest.param(b"? k\n: - - 1\n  - 2\n", id="list-in-a-list"),
    pytest.param(b"? k\n: - a: 1\n    b: 2\n", id="mapping-in-a-list"),
    pytest.param(b"? k\n: ? j\n  : a: 1\n", id="explicit-key-in-the-value"),
    pytest.param(b"? k\n: -\n# c\n    - 1\n", id="comment-below-the-first-dash"),
    # The key on the line of its `?`.
    pytest.param(b"? - a\n  - b\n: 1\n", id="list-key"),
    pytest.param(b"? a: 1\n  b: 2\n: 1\n", id="mapping-key"),
    pytest.param(b"?   - a\n: b\n", id="list-key-further-in"),
    pytest.param(b"? - a\n: b: 1\n", id="key-and-value"),
    # Inside other collections.
    pytest.param(b"x:\n  ? k\n  : a: 1\n    b:\n      c: 2\n", id="in-a-mapping"),
    pytest.param(b"- ? k\n  : a: 1\n", id="in-a-list-item"),
    pytest.param(b"  ? k\n  : a: 1\n    b: 2\n", id="indented-root"),
    # Below the indicator, as before.
    pytest.param(b"? k\n:\n  a: 1\n", id="mapping-below-the-colon"),
    pytest.param(b"? k\n:\n    a: 1\n", id="mapping-further-in-below-the-colon"),
    pytest.param(b"? k\n:\n- 1\n", id="list-at-the-colon"),
    pytest.param(b"?\n  - a\n: b\n", id="list-key-below-the-question-mark"),
    pytest.param(b"? k\n: !t\n  a: 1\n", id="tag-on-the-colon"),
]


@pytest.mark.parametrize("source", LAYOUTS)
def test_a_rebuild_keeps_a_collection_on_the_line_of_its_indicator(
    source: bytes,
) -> None:
    """A block collection that opens behind a `?` or `:` is rebuilt there."""
    rebuilt = reemit.emit_from_tree(yamlrocks.loads(source, option=RT))

    assert rebuilt == source


def test_an_edit_that_rebuilds_the_document_keeps_the_line() -> None:
    """A comment set in a flow collection rebuilds the document, that line and all."""
    source = b"? long key\n: title: x\n  flow: {k: 1}\n"
    doc = yamlrocks.loads(source, option=RT)

    doc.node["long key"]["flow"]["k"].comment = "n"

    expected = b"? long key\n: title: x\n  flow: {\n      k: 1 # n\n    }\n"
    assert reemit.emit_both_ways(doc) == expected


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        pytest.param({"x": 1}, b"? k\n:\n  x: 1\n", id="mapping"),
        pytest.param([1], b"? k\n:\n- 1\n", id="list"),
        pytest.param("text", b"? k\n: text\n", id="text"),
    ],
)
def test_a_value_assigned_there_is_laid_out_anew(
    value: object, expected: bytes
) -> None:
    """A collection an edit puts behind the `:` goes below it, as it did."""
    doc = yamlrocks.loads(b"? k\n: a: 1\n  b: 2\n", option=RT)

    doc["k"] = value

    assert reemit.emit_from_tree(doc) == expected
    assert yamlrocks.loads(doc.to_yaml()) == {"k": value}


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"? k\n# c\n: a: 1\n", b"? k\n:\n# c\n  a: 1\n", id="comment-above-colon"
        ),
        pytest.param(
            b"? k\n: # c\n  a: 1\n", b"? k\n:\n  # c\n  a: 1\n", id="comment-on-colon"
        ),
        pytest.param(
            b"? k\n: -\n   # c\n   !t\n",
            b"? k\n:\n  # c\n  -\n   !t\n",
            id="empty-item",
        ),
    ],
)
def test_a_comment_that_needs_the_line_moves_the_collection_below(
    source: bytes, expected: bytes
) -> None:
    """A comment with no place on the line of the `:` keeps its text, below it."""
    rebuilt = reemit.emit_from_tree(yamlrocks.loads(source, option=RT))

    assert rebuilt == expected
    assert reemit.data_of(rebuilt) == reemit.data_of(source)


@pytest.mark.parametrize("directive", [b"!secret creds", b"!include secrets.yaml"])
def test_a_directive_behind_an_explicit_key_stays_a_directive(
    tmp_path: pathlib.Path, directive: bytes
) -> None:
    """A `!secret` or `!include` is rebuilt as written, not as the collection it reads."""
    source = b"? db\n: " + directive + b"\nflow: {k: 1}\n"
    (tmp_path / "main.yaml").write_bytes(source)
    (tmp_path / "secrets.yaml").write_bytes(b"? creds\n: user: admin\n  password: x\n")
    doc = yamlrocks.load(tmp_path / "main.yaml", option=RT | yamlrocks.OPT_INCLUDES)

    doc.node["flow"]["k"].comment = "n"

    expected = source.replace(b"{k: 1}", b"{\n    k: 1 # n\n  }")
    assert reemit.emit_both_ways(doc) == expected


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"? a\n  true\n: null\n  d\n? e\n  42\n", id="plain"),
        pytest.param(b"? a\n\n     b\n   c\n: 1\n", id="blank-line-and-columns"),
        pytest.param(b'? "a\\\n  b \\u00C4"\n: 1\n', id="double-quoted"),
        pytest.param(b"? 'a\n  b'\n", id="single-quoted-without-a-colon"),
        pytest.param(b"? &x !t a\n %b\n: 1\n", id="anchor-and-tag"),
        pytest.param(b"- x:\n    ? a\n      b\n    : 1\n", id="nested"),
        pytest.param(b"? [a\n  b, {c\n  d: 1}]\n: 1\n", id="in-a-flow-list"),
        pytest.param(b"? a\r\n  b\r\n: 1\r\n", id="carriage-returns"),
    ],
)
def test_a_rebuild_keeps_the_lines_of_a_text_behind_a_question_mark(
    source: bytes,
) -> None:
    """A key over several lines comes back on them behind its `?`."""
    rebuilt = reemit.emit_from_tree(yamlrocks.loads(source, option=RT))

    assert rebuilt == source


def test_a_comment_behind_a_key_over_lines_is_no_part_of_it() -> None:
    """The comment that ends the last line of a key stays a comment."""
    source = b"? a\n  b # note\n? c\n"
    rebuilt = reemit.emit_from_tree(yamlrocks.loads(source, option=RT))

    assert rebuilt == source
    assert yamlrocks.loads(rebuilt) == {"a b": None, "c": None}


def test_the_lines_of_a_key_move_with_a_copy() -> None:
    """The lines of a copied key keep their distance to its `?`."""
    doc = yamlrocks.loads(b"m:\n  ? a\n    b\n  : 1\nz: 1\n", option=RT)
    doc["z"] = [{"q": doc.node["m"]}]

    output = reemit.emit_both_ways(doc)
    assert output == (b"m:\n  ? a\n    b\n  : 1\nz:\n- q:\n    ? a\n      b\n    : 1\n")
    assert yamlrocks.loads(output) == doc.to_dict()
