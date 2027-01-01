"""A tab that parts a value or a comment from what is in front of it stays on a rebuild."""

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
        pytest.param(b"a:\tb\n", id="behind-a-colon"),
        pytest.param(b"a: \tb\n", id="a-space-and-a-tab"),
        pytest.param(b"a:\t b\n", id="a-tab-and-a-space"),
        pytest.param(b"a:\t\tb\nc:   d\n", id="two-tabs"),
        pytest.param(b"a  :\tb\n", id="blanks-around-the-colon"),
        pytest.param(b"-\tb\n- c\n-  \td\n", id="behind-a-dash"),
        pytest.param(b"- -\tb\n  -\tc\n", id="nested-dashes"),
        pytest.param(b"- a:\tb\n  c:\td\n", id="in-a-list-of-mappings"),
        pytest.param(b"-\t-1\n", id="a-negative-number"),
        pytest.param(b"? a\n:\tb\n", id="behind-the-colon-of-an-explicit-key"),
        pytest.param(b"? a\n# a: b\n:  \t!t b\n", id="below-a-comment-with-a-colon"),
        pytest.param(b"[a]:\tb\n", id="behind-a-flow-key"),
        pytest.param(b"a: &a b\n*a :\tb\n", id="behind-an-alias-key"),
        pytest.param(b":\tb\n", id="behind-an-empty-key"),
        pytest.param(b"a:\t'q'\nb:\t\"q\"\n", id="quoted"),
        pytest.param(b"a:\tb\n  c\nd:\t'e\n  f'\n", id="text-over-two-lines"),
        pytest.param(b"a:\t|\n  t\nb:\t>-\n  t\nc:\t|2\n   t\n", id="block-scalars"),
        pytest.param(b"a:\t[1,\t2]\nb:\t{}\n", id="flow-collections"),
        pytest.param(b"a:\t&x !t b\nc:\t*x\n", id="properties-and-an-alias"),
        pytest.param(b"a:\t&x\n  b: 1\nc:\t!t\n", id="properties-alone"),
        pytest.param(b"-\t&x\n  b: 1\n-\t!t\n", id="properties-alone-in-a-list"),
    ],
)
def test_a_rebuild_keeps_a_tab_in_front_of_a_value(source: bytes) -> None:
    """The blanks behind a `:` or `-` come back as written."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"a: b\t# c\n", id="behind-a-value"),
        pytest.param(b"a: b \t # c\n", id="spaces-and-a-tab"),
        pytest.param(b"a:\tb\t# c\t\n", id="blanks-everywhere"),
        pytest.param(b"- b\t# c\n- [1]\t# d\n", id="behind-items"),
        pytest.param(b"a:\t# c\n  b: 1\n", id="above-a-mapping"),
        pytest.param(b"a:\t# c\n- 1\n", id="above-a-list"),
        pytest.param(b"-\t# c\n  b\n", id="behind-a-dash"),
        pytest.param(b"a: !t\t# c\n  b: 1\n", id="behind-a-tag"),
        pytest.param(b"a:\t# c\n", id="behind-an-empty-value"),
        pytest.param(b"a: 2\n[b]:\t#\n", id="behind-a-flow-key"),
        pytest.param(b"a:\t# c\n  |\t# d\n  t\n", id="behind-a-block-header"),
        pytest.param(b"text\t# c\n", id="behind-the-root"),
    ],
)
def test_a_rebuild_keeps_a_tab_in_front_of_a_comment(source: bytes) -> None:
    """The blanks in front of a comment behind something else come back as written."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"a:\n \tb\n", id="a-space-and-a-tab"),
        pytest.param(b"a:\n\tb\n", id="a-tab-alone"),
        pytest.param(b"a:\n  \t \tb\nc: d\n", id="a-mix"),
        pytest.param(b"a:\n  b:\n   \t[1]\n", id="further-in"),
        pytest.param(b"-\n \tb\n", id="below-a-dash"),
        pytest.param(b"a: # c\n  # d\n \tb\n", id="below-comments"),
        pytest.param(b"a:\n  # d\n \tb\n", id="below-a-comment-line"),
        pytest.param(b"a:\n\n \tb\n", id="below-a-blank-line"),
        pytest.param(b"a:\n \t!t b\n", id="in-front-of-a-tag"),
        pytest.param(b"a:\n \t&x\n b: 1\n", id="properties-above-a-mapping"),
        pytest.param(b"a:\n \t&x\n- 1\n", id="properties-above-a-list"),
        pytest.param(b"a:\n \t&x\nb: 1\n", id="properties-alone"),
        pytest.param(b"-\t# c\n   # d\n   \t&x\n", id="properties-below-a-comment"),
    ],
)
def test_a_rebuild_keeps_a_tab_on_a_line_below_a_key(source: bytes) -> None:
    """A tab behind the indentation of a value below its key or dash stays."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"\t[1]\n", id="a-tab"),
        pytest.param(b"\t{}\n", id="an-empty-mapping"),
        pytest.param(b"\t[\n\t]\n", id="brackets-on-two-lines"),
        pytest.param(b"  [1, 2]  \n  ", id="spaces"),
        pytest.param(b" \ttext\n", id="text"),
        pytest.param(b"  |\n t\n", id="a-block-scalar"),
        pytest.param(b" \t!t text\n", id="a-tag"),
        pytest.param(b" \t!t\n", id="a-tag-alone"),
        pytest.param(b" \t&x\na: 1\n", id="an-anchor-above-a-mapping"),
        pytest.param(b"---\n\t[1]\n", id="below-a-start-marker"),
        pytest.param(b"  # c\n # d\n  text\n", id="below-comments"),
        pytest.param(b"---\t# c\n# d\n  text\n", id="below-a-commented-marker"),
        pytest.param(b"a: 1\n---\n \ttext\n", id="of-a-second-document"),
    ],
)
def test_a_rebuild_keeps_the_blanks_in_front_of_a_root(source: bytes) -> None:
    """A document that is one value keeps the blanks its line starts with."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


def _set(path: tuple[Any, ...], name: str, value: Any) -> Callable[[Any], None]:
    def edit(doc: Any) -> None:
        node = doc.node
        for step in path:
            node = node[step]
        setattr(node, name, value)

    return edit


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"a:\tb\t# c\n",
            _set(("a",), "comment", "new"),
            b"a:\tb # new\n",
            id="comment-changed",
        ),
        pytest.param(
            b"a:\tb\t# c\n",
            _set(("a",), "comment", None),
            b"a:\tb\n",
            id="comment-gone",
        ),
        pytest.param(
            b"a:\tb\n", _set(("a",), "comment", "c"), b"a:\tb # c\n", id="comment-added"
        ),
        pytest.param(
            b"a:\tb\n", _set(("a",), "anchor", "x"), b"a:\t&x b\n", id="anchor-added"
        ),
        pytest.param(
            b"a:\t&x b\n", _set(("a",), "anchor", None), b"a:\tb\n", id="anchor-gone"
        ),
        pytest.param(
            b"-\t!t b\n", _set((0,), "tag", None), b"-\tb\n", id="tag-gone-in-a-list"
        ),
        pytest.param(
            b"a:\n \tb\n",
            _set(("a",), "tag", "!t"),
            b"a:\n \t!t b\n",
            id="tag-below-key",
        ),
        pytest.param(
            b"a:\tb\t# c\n",
            lambda doc: doc.insert("n", 1, before="a"),
            b"n: 1\na:\tb\t# c\n",
            id="entry-inserted-above",
        ),
        pytest.param(
            b"a:\tb\t# c\n",
            lambda doc: doc.__setitem__("n", 1),
            b"a:\tb\t# c\nn: 1\n",
            id="entry-added-below",
        ),
        pytest.param(
            b"a: 1\nb:\tc\n",
            lambda doc: doc.__delitem__("a"),
            b"b:\tc\n",
            id="entry-above-deleted",
        ),
        pytest.param(
            b"a:\tb\n",
            lambda doc: setattr(doc.node["a"].key, "value", "new"),
            b"new:\tb\n",
            id="key-renamed",
        ),
        pytest.param(
            b"a:\tb\t# c\n",
            lambda doc: doc.__setitem__("n", doc.node["a"]),
            b"a:\tb\t# c\nn: b # c\n",
            id="copied",
        ),
        pytest.param(
            b"s:\n-\tb\t# c\n",
            lambda doc: doc["s"].append(doc.node["s"][0]),
            b"s:\n-\tb\t# c\n- b # c\n",
            id="item-copied",
        ),
    ],
)
def test_an_edit_next_to_a_tab(
    source: bytes, edit: Callable[[Any], None], expected: bytes
) -> None:
    """A tab stays between what it was loaded between; what an edit writes has spaces."""
    doc = yamlrocks.loads(source, option=RT)

    edit(doc)

    assert reemit.emit_both_ways(doc) == expected
    assert yamlrocks.loads(expected, option=RT).to_dict() == doc.to_dict()


SOURCES = [
    pytest.param(b"k:\n  a:\tb\t# c\n  z: 1\n", ("k", "a"), id="key"),
    pytest.param(b"k:\n  a: \t!t b\n  z: 1\n", ("k", "a"), id="tagged"),
    pytest.param(b"k:\n  a:\n   \tb\t# c\n  z: 1\n", ("k", "a"), id="below-a-key"),
    pytest.param(b"k:\n  a:\t# c\n   \tb\n  z: 1\n", ("k", "a"), id="commented-key"),
    pytest.param(b"k:\n-\tb\t# c\n- 1\n", ("k", 0), id="item"),
    pytest.param(b"k:\n- -\tb\n  - 1\n", ("k", 0, 0), id="nested-item"),
    pytest.param(b"k:\n-\n \tb\n- 1\n", ("k", 0), id="below-a-dash"),
    pytest.param(b"k:\n- a:\tb\n", ("k", 0, "a"), id="key-behind-a-dash"),
    pytest.param(b"k:\n  ? a\n  :\tb\n", ("k", "a"), id="explicit-key"),
    pytest.param(b"k:\n  a:\t|\n    t\n  z: 1\n", ("k", "a"), id="block-scalar"),
    pytest.param(b"k:\n  a:\t[1]\n  z: 1\n", ("k", "a"), id="flow-list"),
]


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
@pytest.mark.parametrize(("source", "path"), SOURCES)
def test_a_value_put_behind_a_tab_reads_back(
    source: bytes, path: tuple[Any, ...], value: Any
) -> None:
    """A new value has spaces in front of it on a rebuild, and both outputs hold it."""
    doc = yamlrocks.loads(source, option=RT)
    holder = doc
    for step in path[:-1]:
        holder = holder[step]

    holder[path[-1]] = value

    rebuilt = reemit.emit_from_tree(doc)
    assert b"\t" not in rebuilt
    for output in (doc.to_yaml(), rebuilt):
        assert yamlrocks.loads(output, option=RT).to_dict() == doc.to_dict()


@pytest.mark.parametrize(("source", "path"), SOURCES)
def test_a_copy_of_a_value_behind_a_tab_reads_back(
    source: bytes, path: tuple[Any, ...]
) -> None:
    """A copy further out, further in or in a flow list takes no tab along."""
    doc = yamlrocks.loads(source, option=RT)
    node = doc.node
    for step in path:
        node = node[step]

    doc["out"] = node
    doc["in"] = {"deep": {"deeper": [node]}}
    doc["flow"] = yamlrocks.YAMLRocksSequence([node], flow=True)

    output = reemit.emit_both_ways(doc)
    assert b"\t" not in output.partition(b"out:")[2]
    assert yamlrocks.loads(output, option=RT).to_dict() == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "path"),
    [
        pytest.param(b"a:\t[1, 2]\n", ("a",), id="behind-a-colon"),
        pytest.param(b"a:\t!t [1, 2]\n", ("a",), id="behind-a-tag"),
        pytest.param(b"a:\n \t{b: 1}\n", ("a",), id="below-a-key"),
        pytest.param(b"-\t[1, 2]\t# c\n", (0,), id="behind-a-dash"),
        pytest.param(b"? a\n:\t{b: 1}\n", ("a",), id="explicit-key"),
        pytest.param(b"\t[1, 2]\n", (), id="root"),
        pytest.param(b" \t!t [1, 2]\n", (), id="tagged-root"),
    ],
)
def test_a_flow_collection_behind_a_tab_written_in_block_style(
    source: bytes, path: tuple[Any, ...]
) -> None:
    """No entry of a block collection ends up behind a tab, which is no indentation."""
    doc = yamlrocks.loads(source, option=RT)
    data = doc.to_dict()

    _set(path, "style", "block")(doc)

    for output in (doc.to_yaml(), reemit.emit_from_tree(doc)):
        assert yamlrocks.loads(output, option=RT).to_dict() == data


def test_a_tab_stays_in_front_of_the_comment_of_a_directive(tmp_path: Any) -> None:
    """The comment behind an `!include` keeps its tab, and so does the included file."""
    (tmp_path / "part.yaml").write_bytes(b" \ttext\t# in\n")
    main = tmp_path / "main.yaml"
    main.write_bytes(b"a: !include part.yaml\t# out\n")

    doc = yamlrocks.load(main, option=RT | yamlrocks.OPT_INCLUDES)

    assert reemit.emit_from_tree(doc) == main.read_bytes()
    assert list(reemit.emit_includes_from_tree(doc).values()) == [b" \ttext\t# in\n"]


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"\ta: b\n", id="in-front-of-a-key"),
        pytest.param(b"-\ta: b\n", id="in-front-of-a-key-behind-a-dash"),
        pytest.param(b"-\t-\tb\n", id="in-front-of-a-dash"),
        pytest.param(b"?\ta\n: b\n", id="behind-a-question-mark"),
        pytest.param(b"a:\n\tb: 1\n", id="in-front-of-a-nested-key"),
    ],
)
def test_a_tab_is_still_refused_as_indentation(source: bytes) -> None:
    """A tab never says how far in an entry stands."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="tab"):
        yamlrocks.loads(source, option=RT)


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b"\t# c\na: 1\n", b"# c\na: 1\n", id="above-an-entry"),
        pytest.param(b"a: 1\n \t# c\n", b"a: 1\n# c\n", id="below-an-entry"),
        pytest.param(
            b"a: |\n  t\n\t# c\nb: 1\n", b"a: |\n  t\n# c\nb: 1\n", id="below-a-text"
        ),
    ],
)
def test_a_tab_in_front_of_a_comment_line_is_not_kept(
    source: bytes, expected: bytes
) -> None:
    """A comment on a line of its own lines up with its entry."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == expected


def test_a_copy_of_an_alias_behind_a_tab_has_a_space_in_front_of_its_comment() -> None:
    """A copy that writes an alias out has spaces in front of the comment, like any other copy."""
    source = b"base: &x 1\nsrc:\n  k: *x\t# c\n---\nz: 1\n"
    doc = yamlrocks.loads(source, option=RT)

    doc[1]["t"] = doc[0].node["src"]

    assert reemit.emit_both_ways(doc) == source + b"t:\n  k: 1 # c\n"


def test_a_copy_of_an_include_behind_a_tab_has_a_space_in_front_of_its_comment(
    tmp_path: Any,
) -> None:
    """A copied include directive has spaces in front of its comment, and the original keeps its tab."""
    (tmp_path / "part.yaml").write_bytes(b"x: 1\n")
    main = tmp_path / "main.yaml"
    main.write_bytes(b"a: !include part.yaml\t# c\nz: 1\n")
    doc = yamlrocks.load(main, option=RT | yamlrocks.OPT_INCLUDES)

    doc["t"] = doc.node["a"]

    expected = b"a: !include part.yaml\t# c\nz: 1\nt: !include part.yaml # c\n"
    assert reemit.emit_both_ways(doc) == expected


def test_a_copy_of_a_mapping_with_an_include_behind_a_tab(tmp_path: Any) -> None:
    """An include directive inside a copied mapping has spaces in front of its comment."""
    (tmp_path / "part.yaml").write_bytes(b"x: 1\n")
    main = tmp_path / "main.yaml"
    source = b"src:\n  k: !include part.yaml\t# c\nz: 1\n"
    main.write_bytes(source)
    doc = yamlrocks.load(main, option=RT | yamlrocks.OPT_INCLUDES)

    doc["t"] = doc.node["src"]

    expected = source + b"t:\n  k: !include part.yaml # c\n"
    assert reemit.emit_both_ways(doc) == expected


def test_a_copied_include_leaves_the_tab_inside_the_included_file(
    tmp_path: Any,
) -> None:
    """A copy of an include directive writes the same edit to the included file as the original does."""
    part = tmp_path / "part.yaml"
    part.write_bytes(b"{x: 1}\t# c\n")
    main = tmp_path / "main.yaml"
    main.write_bytes(b"a: !include part.yaml\nz: 1\n")
    doc = yamlrocks.load(main, option=RT | yamlrocks.OPT_INCLUDES)

    doc["t"] = doc.node["a"]
    doc["a"]["y"] = 2
    doc["t"]["y"] = 2
    doc.save()

    assert part.read_bytes() == b"{x: 1, y: 2}\t# c\n"
    assert main.read_bytes() == b"a: !include part.yaml\nz: 1\nt: !include part.yaml\n"
