"""An anchor and a tag on lines of their own stay on those lines on a rebuild."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"k:\n  &a\n  v\n", id="anchor-above-text"),
        pytest.param(b"k:\n  !t\n  v\n  w\n", id="tag-above-text-on-two-lines"),
        pytest.param(b"k:\n  &a\n  'v'\n", id="above-a-quoted-text"),
        pytest.param(b"k:\n  !!seq\n  [ a ]\n", id="above-a-flow-list"),
        pytest.param(b"k:\n  !t\n  {\n    a: 1\n  }\n", id="above-a-flow-mapping"),
        pytest.param(b"k:\n   !foo\n  >1\n text\n", id="above-a-folded-text"),
        pytest.param(b"k:\n  &a !t\n  |2+\n    text\n\n", id="above-a-literal-text"),
        pytest.param(b"k:\n  !t &a\n      v\n", id="value-further-in"),
        pytest.param(b"k:\n      !t\n  v\n", id="value-further-out"),
        pytest.param(b"-\n  &a\n  v\n- 1\n", id="below-a-dash"),
        pytest.param(b"a:\n  k:\n    &a\n    v\n  l: 1\n", id="nested"),
        pytest.param(b"k:\n  &a  \n\n \n  v\n", id="blanks-and-blank-lines"),
        pytest.param(b"k:\n  &a\n  \tv\n", id="a-tab-in-front-of-the-value"),
        pytest.param(b"k:\r\n  &a\r\n  v\r\n", id="carriage-returns"),
    ],
)
def test_a_rebuild_keeps_a_value_below_its_anchor_or_tag(source: bytes) -> None:
    """A value on the line below an anchor or a tag comes back on that line."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"k: &a\n  !t\n  x: y\n", id="above-a-mapping"),
        pytest.param(b"k: &a\n !t\n  x: y\n", id="one-column-in"),
        pytest.param(b"k: !t\n  &a\n- x\n", id="above-a-list-at-the-key"),
        pytest.param(b"k: &a\n  !t v\n", id="in-front-of-text"),
        pytest.param(b"k: !t\n  &a   v\n", id="blanks-in-front-of-text"),
        pytest.param(b"k: &a\n  !t\n  v\n", id="above-text"),
        pytest.param(b"k: &a\n  !t |\n  text\n", id="in-front-of-a-literal-text"),
        pytest.param(b"k: &a\n  !t\nl: 1\n", id="without-a-value"),
        pytest.param(b"k:\n  &a\n  !t\nl: 1\n", id="without-a-value-below-the-key"),
        pytest.param(b"k:\n  !t\n  &a\n  x: y\n", id="below-the-key"),
        pytest.param(b"k:\n    &a\n  !t\n      x: y\n", id="each-in-its-own-column"),
        pytest.param(b"- &a\n  !t\n  x: y\n", id="above-a-mapping-item"),
        pytest.param(b"- - !t\n    &a\n    v\n  - 1\n", id="in-a-nested-list"),
        pytest.param(b"k: &a  \n\n  !t \n \n  x: y\n", id="blanks-and-blank-lines"),
        pytest.param(b"? &a\n  !t\n  k\n: !t\n  &b\n  v\n", id="explicit-key"),
        pytest.param(b"? &a\n  k\n: !t\n  [1]\n", id="value-below-an-explicit-key"),
        pytest.param(b"a: 1\n\n? &a\n\n  k\n: v\n", id="blank-lines-in-a-key"),
    ],
)
def test_a_rebuild_keeps_an_anchor_and_a_tag_on_two_lines(source: bytes) -> None:
    """An anchor and a tag on two lines come back there, in their order."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"&a\nv\n", id="anchor-above-text"),
        pytest.param(b"&a\n!t\nv\n", id="above-text"),
        pytest.param(b"  !t\n &a\n   [x]\n", id="each-in-its-own-column"),
        pytest.param(b"!t\n&a\nx: y\n", id="above-a-mapping"),
        pytest.param(b"&a\n!t\n", id="without-a-value"),
        pytest.param(b"---\n&a\n!!str\nv\n---\n!t\n&b w\n", id="below-a-marker"),
        pytest.param(b"--- &a\n!t v\n", id="behind-a-marker"),
        pytest.param(b"--- &a  \n!t\nx: y\n", id="behind-a-marker-above-a-mapping"),
        pytest.param(b"--- &a\n!t\n", id="behind-a-marker-without-a-value"),
        pytest.param(
            b"--- &a\n\n!t\nx: y\n", id="a-blank-line-between-them-behind-a-marker"
        ),
        pytest.param(
            b"--- !t\n\n\n&a\n\n- x\n", id="blank-lines-between-and-below-them"
        ),
        pytest.param(b"--- &a\n  v\n", id="value-in-its-column-below-a-marker"),
        pytest.param(b"!t\n|\n  text\n", id="above-a-literal-text"),
    ],
)
def test_a_rebuild_keeps_the_lines_above_a_root(source: bytes) -> None:
    """The anchor and tag of a document keep their lines, also in the first column."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"k: [&a\n  v, !t\n  &b\n  w]\n", id="in-a-list"),
        pytest.param(b"!!map {\n  k: !!seq\n  [ a, b]\n}\n", id="in-a-mapping"),
        pytest.param(b"{? &a\n  k: v}\n", id="in-front-of-an-explicit-key"),
    ],
)
def test_a_rebuild_keeps_the_lines_in_a_flow_collection(source: bytes) -> None:
    """A line break behind an anchor or a tag stays in a flow collection."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"k: # note\n  &a\n  !t\n  v\n", id="behind-the-key"),
        pytest.param(b"k:\n  # note\n    &a\n  v\n", id="above-the-anchor"),
        pytest.param(b"k: &a\n  !t\n  # note\n  v\n", id="above-text"),
        pytest.param(b"k: &a\n  !t\n  # note\n  x: y\n", id="above-a-mapping"),
        pytest.param(b"k: &a\n  !t # note\nl: 1\n", id="behind-the-tag"),
        pytest.param(b"k:\n  &a\n  v # note\n", id="behind-the-value"),
        pytest.param(b"- 1\n\n# note\n- &a\n  !t\n  v\n", id="above-a-dash"),
        pytest.param(b"- 1\n# note\n- &a\n  !t\n  # note\n  v\n", id="around-a-dash"),
        pytest.param(b"# note\n? &a\n  k\n: v\n", id="above-an-explicit-key"),
        pytest.param(b"# note\n&a\n!t\nv\n", id="above-a-root"),
    ],
)
def test_a_rebuild_keeps_the_lines_next_to_a_comment(source: bytes) -> None:
    """A comment around these lines stays where it is, and out of the data."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source
    assert "note" not in repr(doc.to_dict())


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"k:\n  &a # note\n  v\n",
            b"k:\n  # note\n  &a v\n",
            id="behind-an-anchor-below-the-key",
        ),
        pytest.param(
            b"k: &a # note\n  !t\n  v\n",
            b"k: !t &a # note\n  v\n",
            id="behind-an-anchor-at-the-key",
        ),
        pytest.param(
            b"k: &a\n  # note\n  !t\n  x: y\n",
            b"k: !t &a\n  # note\n  x: y\n",
            id="between-the-two",
        ),
        pytest.param(
            b"k: &a\n  !t # note\n  v\n",
            b"k: &a\n  !t\n  # note\n  v\n",
            id="behind-the-tag",
        ),
        pytest.param(b"&a\n# note\nv\n", b"# note\n&a v\n", id="in-a-root"),
    ],
)
def test_a_comment_between_the_lines(source: bytes, expected: bytes) -> None:
    """A comment without a place between the lines moves, and stays a comment."""
    doc = yamlrocks.loads(source, option=RT)

    rebuilt = reemit.emit_from_tree(doc)

    assert rebuilt == expected
    assert reemit.data_of(rebuilt) == reemit.data_of(source)
    assert "note" not in repr(doc.to_dict())
    assert reemit.emit_from_tree(yamlrocks.loads(rebuilt, option=RT)) == rebuilt


def _node(doc: Any, path: tuple[Any, ...]) -> Any:
    node = doc.node
    for step in path:
        node = node[step]
    return node


def _set(**attributes: Any) -> Callable[[Any], None]:
    def edit(doc: Any) -> None:
        for name, value in attributes.items():
            setattr(doc.node["k"], name, value)

    return edit


def _put(value: Any) -> Callable[[Any], None]:
    return lambda doc: doc.__setitem__("k", value)


BELOW = b"k:\n  &a\n  !t\n  v\nz: 1\n"
BEHIND = b"k: &a\n  !t v\nz: 1\n"
ABOVE = b"k: &a\n  !t\n  x: y\nz: 1\n"


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(BELOW, _put("w"), b"k:\n  &a\n  !t\n  w\nz: 1\n", id="below-text"),
        pytest.param(
            BELOW, _put({"b": 1}), b"k:\n  &a\n  !t\n  b: 1\nz: 1\n", id="below-mapping"
        ),
        pytest.param(BELOW, _put(None), b"k:\n  &a\n  !t\nz: 1\n", id="below-null"),
        pytest.param(
            BELOW,
            _put("b\nc\n"),
            b"k:\n  &a\n  !t\n  |\n  b\n  c\nz: 1\n",
            id="below-lines",
        ),
        pytest.param(
            BELOW,
            _set(anchor="b", tag="!u"),
            b"k:\n  &b\n  !u\n  v\nz: 1\n",
            id="below-both-renamed",
        ),
        pytest.param(
            BELOW, _set(anchor=None), b"k:\n  !t\n  v\nz: 1\n", id="below-no-anchor"
        ),
        pytest.param(
            BELOW, _set(tag=None), b"k:\n  &a\n  v\nz: 1\n", id="below-no-tag"
        ),
        pytest.param(
            BELOW, _set(anchor=None, tag=None), b"k:\n  v\nz: 1\n", id="below-neither"
        ),
        pytest.param(
            BELOW,
            _set(comment="c"),
            b"k:\n  &a\n  !t\n  v # c\nz: 1\n",
            id="below-comment",
        ),
        pytest.param(
            BELOW,
            lambda doc: doc.__delitem__("z"),
            b"k:\n  &a\n  !t\n  v\n",
            id="below-neighbour-deleted",
        ),
        pytest.param(
            BELOW, lambda doc: doc.__delitem__("k"), b"z: 1\n", id="below-deleted"
        ),
        pytest.param(BEHIND, _put("w"), b"k: &a\n  !t w\nz: 1\n", id="behind-text"),
        pytest.param(
            BEHIND, _put([1]), b"k: &a\n  !t\n- 1\nz: 1\n", id="behind-a-list"
        ),
        pytest.param(
            BEHIND,
            _put("b\nc\n"),
            b"k: &a\n  !t |\n  b\n  c\nz: 1\n",
            id="behind-lines",
        ),
        pytest.param(
            BEHIND, _set(anchor=None), b"k:\n  !t v\nz: 1\n", id="behind-no-anchor"
        ),
        pytest.param(BEHIND, _set(tag=None), b"k: &a\n  v\nz: 1\n", id="behind-no-tag"),
        pytest.param(
            BEHIND, _set(comment="c"), b"k: &a\n  !t v # c\nz: 1\n", id="behind-comment"
        ),
        pytest.param(ABOVE, _put("w"), b"k: &a\n  !t w\nz: 1\n", id="above-text"),
        pytest.param(
            ABOVE, _put({"b": 1}), b"k: &a\n  !t\n  b: 1\nz: 1\n", id="above-a-mapping"
        ),
        pytest.param(ABOVE, _put(None), b"k: &a\n  !t\nz: 1\n", id="above-null"),
        pytest.param(
            ABOVE, _set(anchor=None), b"k:\n  !t\n  x: y\nz: 1\n", id="above-no-anchor"
        ),
        pytest.param(
            ABOVE, _set(tag=None), b"k: &a\n  x: y\nz: 1\n", id="above-no-tag"
        ),
        pytest.param(
            b"k: [&a\n  !t v, 1]\n",
            _set(style="block"),
            b"k:\n- &a\n  !t v\n- 1\n",
            id="flow-list-in-block-style",
        ),
        pytest.param(
            b"&a\n!t\nv\n",
            lambda doc: setattr(doc.node, "value", "--- w"),
            b'&a\n!t\n"--- w"\n',
            id="marker-in-the-first-column",
        ),
        pytest.param(
            b"!t\nv\n",
            lambda doc: setattr(doc.node, "value", "%w"),
            b'!t\n"%w"\n',
            id="directive-in-the-first-column",
        ),
    ],
)
def test_an_edit_next_to_these_lines(
    source: bytes, edit: Callable[[Any], None], expected: bytes
) -> None:
    """An edit leaves the lines of the anchor and tag as far as both are there."""
    doc = yamlrocks.loads(source, option=RT)

    edit(doc)

    assert reemit.emit_both_ways(doc) == expected
    assert yamlrocks.loads(expected, option=RT).to_dict() == doc.to_dict()


def test_a_comment_behind_the_key_puts_both_on_its_line() -> None:
    """With a comment for the line of the key, the anchor and tag both go in front of it."""
    doc = yamlrocks.loads(ABOVE, option=RT)

    doc.node["k"].comment = "note"

    assert reemit.emit_from_tree(doc) == b"k: &a !t # note\n  x: y\nz: 1\n"
    for output in (doc.to_yaml(), reemit.emit_from_tree(doc)):
        again = yamlrocks.loads(output, option=RT)
        assert again.to_dict() == {"k": {"x": "y"}, "z": 1}


def test_an_anchor_added_above_a_value_joins_its_tag() -> None:
    """An anchor the source has no line for goes on one line with the tag."""
    doc = yamlrocks.loads(b"k:\n  !t\n  v\n", option=RT)

    doc.node["k"].anchor = "a"

    assert reemit.emit_from_tree(doc) == b"k:\n  !t &a v\n"
    assert reemit.data_of(doc.to_yaml()) == reemit.data_of(b"k: !t &a v\n")


@pytest.mark.parametrize(
    ("source", "path"),
    [
        pytest.param(b"s:\n  k:\n    &a\n    !t\n    v\n", ("s", "k"), id="below"),
        pytest.param(b"s:\n  k: &a\n    !t v\n", ("s", "k"), id="behind"),
        pytest.param(b"s:\n  k: &a\n    !t\n    x: y\n", ("s", "k"), id="mapping"),
        pytest.param(b"s:\n- !t\n  &a\n  [1]\n", ("s", 0), id="item"),
        pytest.param(b"s: [!t\n  &a\n  v]\n", ("s", 0), id="flow-item"),
    ],
)
def test_a_copy_leaves_the_lines_behind(source: bytes, path: tuple[Any, ...]) -> None:
    """A copy elsewhere leaves the lines behind, and the original keeps them."""
    doc = yamlrocks.loads(source, option=RT)
    node = _node(doc, path)

    doc["out"] = node
    doc["in"] = {"deep": [node]}
    doc["flow"] = yamlrocks.YAMLRocksSequence([node], flow=True)

    output = reemit.emit_both_ways(doc)
    assert output.startswith(source)
    assert output.endswith((b"flow: [!t v]\n", b"flow: [!t {x: y}]\n", b"[!t [1]]\n"))
    assert b"&a" not in output[len(source) :]
    assert yamlrocks.loads(output, option=RT).to_dict() == doc.to_dict()


def test_an_alias_written_out_leaves_the_lines_behind() -> None:
    """A copy that takes the place of an alias starts where that alias does."""
    source = b"base: &x\n  !t\n  v\nsrc:\n  k: *x\n---\nz: 1\n"
    doc = yamlrocks.loads(source, option=RT)

    doc[1]["t"] = doc[0].node["src"]

    assert reemit.emit_both_ways(doc) == source + b"t:\n  k: !t v\n"


def test_an_include_directive_below_its_anchor_goes_on_one_line(tmp_path: Any) -> None:
    """The lines are not the directive's, and the included file keeps its own."""
    part = b"&a\n!t\nv\n"
    (tmp_path / "part.yaml").write_bytes(part)
    main = tmp_path / "main.yaml"
    main.write_bytes(b"k: &x\n  !include part.yaml\n")

    doc = yamlrocks.load(main, option=RT | yamlrocks.OPT_INCLUDES)

    assert reemit.emit_from_tree(doc) == b"k: &x !include part.yaml\n"
    assert list(reemit.emit_includes_from_tree(doc).values()) == [part]


@pytest.mark.parametrize(
    "value",
    [
        pytest.param("x", id="text"),
        pytest.param("one\ntwo\n", id="lines"),
        pytest.param([1, {"b": 2}], id="list"),
        pytest.param({"b": [1]}, id="mapping"),
        pytest.param([], id="empty-list"),
        pytest.param(None, id="null"),
    ],
)
@pytest.mark.parametrize(
    "last", [b" v", b"\n    v", b"\n    x: y", b"\n    |\n     v", b""]
)
@pytest.mark.parametrize("first", [b" &a\n    !t", b"\n    !t\n    &a", b"\n    !t"])
@pytest.mark.parametrize("introducer", [b"k:\n  a:", b"k:\n  -", b"k:\n  ? a\n  :"])
def test_a_value_put_below_these_lines_reads_back(
    introducer: bytes, first: bytes, last: bytes, value: Any
) -> None:
    """Every kind of value reads back from both outputs, and a rebuild is stable."""
    doc = yamlrocks.loads(introducer + first + last + b"\nz: 1\n", option=RT)
    holder = doc["k"]

    holder[0 if introducer.endswith(b"-") else "a"] = value

    rebuilt = reemit.emit_from_tree(doc)
    for output in (doc.to_yaml(), rebuilt):
        assert yamlrocks.loads(output, option=RT).to_dict() == doc.to_dict()
    assert reemit.emit_from_tree(yamlrocks.loads(rebuilt, option=RT)) == rebuilt
