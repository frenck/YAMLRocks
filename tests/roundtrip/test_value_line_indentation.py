"""A value on the line below its key or dash, in a document rebuilt from its tree."""

from __future__ import annotations

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

#: Values on a line of their own that a rebuild writes byte for byte.
LAYOUTS = [
    # Further in than the usual two columns.
    pytest.param(b"a:\n      text\n", id="plain"),
    pytest.param(b"a:\n    'quoted'\n", id="single-quoted"),
    pytest.param(b'a:\n    "quoted"\n', id="double-quoted"),
    pytest.param(b"a:\n      text\n      more\n", id="plain-on-two-lines"),
    pytest.param(b"a:\n        text\n  more\n", id="second-line-less-indented"),
    pytest.param(b"a:\n    'one\n  two'\n", id="quoted-on-two-lines"),
    pytest.param(b"a:\n    [1, 2]\n", id="flow-sequence"),
    pytest.param(b"a:\n    {b: 1}\n", id="flow-mapping"),
    pytest.param(b"x: &x 1\na:\n    *x\n", id="alias"),
    pytest.param(b"a:\n      text # c\n", id="comment-behind"),
    pytest.param(b"a:\n    # c\n      text\n", id="below-a-comment"),
    pytest.param(b"a: # c\n      text\n", id="below-a-comment-on-the-key"),
    pytest.param(b"a:\n\n      text\n", id="below-a-blank-line"),
    # Closer to the key than that.
    pytest.param(b"a:\n text\n", id="one-column"),
    pytest.param(b"- a:\n   text\n", id="one-column-in-a-list"),
    # Nested, and below a dash.
    pytest.param(b"a:\n  b:\n      text\nc: 1\n", id="nested"),
    pytest.param(b"- a:\n        text\n", id="in-a-list-item"),
    pytest.param(b"-\n    text\n", id="below-a-dash"),
    pytest.param(b"-\n      text\n- x\n", id="below-a-dash-above-an-item"),
    # With its anchor or tag in front of it.
    pytest.param(b"a:\n    !t text\n", id="tagged"),
    pytest.param(b"a:\n    &y text\n", id="anchored"),
    pytest.param(b"a:\n    !t [1, 2]\n", id="tagged-flow-sequence"),
    pytest.param(b"-\n    &y {b: 1}\n", id="anchored-flow-mapping-below-a-dash"),
    # An anchor or tag with nothing behind it.
    pytest.param(b"a:\n    !t\n", id="tag-of-an-empty-value"),
    pytest.param(b"a:\n !t\nb: 1\n", id="tag-of-an-empty-value-one-column"),
    pytest.param(b"-\n    &a\n- 1\n", id="anchor-of-an-empty-item"),
    # An anchor or tag on a line of its own above a block collection.
    pytest.param(b"k:\n  !t\n    - 1\n", id="tag-left-of-a-list"),
    pytest.param(b"k:\n  &a\n      b: 1\n", id="anchor-left-of-a-mapping"),
    pytest.param(b"k:\n    !t\n  - 1\n", id="tag-right-of-a-list"),
    pytest.param(b"k:\n      !t\n  b: 1\n", id="tag-right-of-a-mapping"),
    pytest.param(b"k:\n  !t\n- 1\n", id="tag-above-a-list-at-its-key"),
    pytest.param(b"- k:\n    !t\n      - 1\n", id="tag-left-of-a-list-in-an-item"),
    pytest.param(b"-\n  !t\n    b: 1\n", id="tag-left-of-a-mapping-below-a-dash"),
    pytest.param(b"-\n    !t\n    - 1\n", id="tag-above-a-list-below-a-dash"),
]


@pytest.mark.parametrize("source", LAYOUTS)
def test_a_rebuild_keeps_the_column_of_a_value_below_its_key(source: bytes) -> None:
    """A value, anchor or tag on a line of its own is rebuilt in its column."""
    rebuilt = reemit.emit_from_tree(yamlrocks.loads(source, option=RT))

    assert rebuilt == source


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"a:\n      text\n", id="plain"),
        pytest.param(b"a:\n  !Sub\n    - x\n", id="tag-left-of-a-list"),
        pytest.param(b"a:\n      &x\n", id="anchor-of-an-empty-value"),
    ],
)
def test_an_edit_that_rebuilds_the_document_keeps_the_column(source: bytes) -> None:
    """A comment set in a flow collection rebuilds the document, columns and all."""
    doc = yamlrocks.loads(source + b"b: {k: 1}\n", option=RT)

    doc.node["b"]["k"].comment = "n"

    assert reemit.emit_both_ways(doc) == source + b"b: {\n    k: 1 # n\n  }\n"


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        pytest.param({"x": 1}, b"a:\n  x: 1\nb: 1\n", id="mapping"),
        pytest.param([1], b"a:\n- 1\nb: 1\n", id="list"),
    ],
)
def test_a_collection_in_the_place_of_the_value_is_laid_out_anew(
    value: object, expected: bytes
) -> None:
    """A collection assigned there does not take the column of the text it replaces."""
    doc = yamlrocks.loads(b"a:\n      text\nb: 1\n", option=RT)

    doc["a"] = value

    assert reemit.emit_both_ways(doc) == expected


def test_a_tag_set_on_the_value_goes_in_front_of_it() -> None:
    """A tag set on a value below its key is written in the column of that value."""
    doc = yamlrocks.loads(b"a:\n      text\nb: 1\n", option=RT)

    doc.node["a"].tag = "!u"

    assert reemit.emit_both_ways(doc) == b"a:\n      !u text\nb: 1\n"


@pytest.mark.parametrize(("style", "header"), [("literal", b"|9-"), ("folded", b">9-")])
@pytest.mark.parametrize("introducer", [b"a:", b"-"], ids=["key", "dash"])
def test_a_block_style_set_far_in_keeps_a_one_digit_indicator(
    style: str, header: bytes, introducer: bytes
) -> None:
    """Text that needs an indentation indicator stands at most nine columns in."""
    doc = yamlrocks.loads(introducer + b'\n            " x"\n', option=RT)

    doc.node["a" if introducer == b"a:" else 0].style = style

    output = reemit.emit_both_ways(doc)
    assert output == introducer + b"\n            " + header + b"\n          x\n"
    assert yamlrocks.loads(output) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b"k:\n    !t\n    text\n", b"k:\n    !t text\n", id="tag-above"),
        pytest.param(b"a:\n\ttext\n", b"a:\n text\n", id="tab"),
        pytest.param(b"? k\n:\n      text\n", b"? k\n: text\n", id="explicit-key"),
    ],
)
def test_what_a_rebuild_normalizes_about_a_value_below_its_key(
    source: bytes, expected: bytes
) -> None:
    """A tag above its text joins it, a tab is a space, a `:` takes its value."""
    assert reemit.emit_from_tree(yamlrocks.loads(source, option=RT)) == expected
