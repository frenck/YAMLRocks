"""The indentation of block collections across a rebuild.

Every loaded mapping and list keeps how far it stands from the key, the dash or
the `?` it belongs to, also in a file that mixes steps. One an edit added has no
distance of its own and follows the layout of the document.
"""

from __future__ import annotations

import pathlib

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

KEPT = {
    # A mapping below a key.
    "mapping-one-in": b"a:\n b:\n  c: 1\n d: 2\n",
    "mapping-three-in": b"a:\n   b:\n      c: 1\n   d: 2\n",
    "mapping-four-in": b"on:\n    issues:\n        types: [opened]\n    push:\n",
    "mapping-mixed": b"a:\n    b:\n      c:\n       d: 1\n    e: 2\nf:\n  g: 1\n",
    "mapping-far-in": b"a:\n" + b" " * 30 + b"b: 1\n",
    # A list below a key.
    "list-flush": b"a:\n- 1\n- b:\n  - 2\n",
    "list-one-in": b"a:\n - 1\n - 2\n",
    "list-two-in": b"a:\n  - 1\n  - 2\n",
    "list-four-in": b"a:\n    - b: 1\n      c: 2\n    - d: 3\n",
    "list-mixed": b"a:\n- 1\nb:\n - 1\nc:\n    - 1\nd:\n  - 1\n",
    "list-in-a-mapping-four-in": b"a:\n    b:\n    - 1\n    c:\n     - 1\n",
    # Below a dash, or on its line.
    "item-wide-dash": b"-   a: 1\n    b: 2\n-  c: 1\n   d: 2\n- e: 1\n",
    "item-below-its-dash": b"-\n  a: 1\n  b: 2\n-\n    c: 1\n- d: 1\n",
    "item-one-in": b"-\n a: 1\n b: 2\n-\n - 1\n",
    "lists-in-lists": b"- - - 1\n    -   - 2\n        - 3\n  -\n     - 4\n",
    "item-below-a-comment": b"-   # note\n     a: 1\n-  # note\n    - 1\n",
    "item-with-an-explicit-key": b"-   ? a\n    : 1\n    b: 2\n",
    "item-with-an-anchored-key": b"-   &x a: 1\n    b: 2\n",
    # An explicit pair.
    "explicit-value": b"? a\n:\n    b: 1\n? c\n:\n - 1\n? d\n:\n- 1\n",
    "explicit-key": b"?\n    a: 1\n: b\n?\n   - 1\n: c\n?\n- 1\n: d\n",
    # An anchor or a tag on the line of the introducer, or below it.
    "mapping-with-properties": b"a: &x\n    b: 1\nc: !t\n b: 1\n",
    "list-with-properties": b"a: &x\n    - 1\nb: !t\n - 1\nc: !t\n- 1\nd: &y\n- 1\n",
    "item-with-properties": b"- !t\n    a: 1\n- &x\n - 1\n- &y\n     - 1\n",
    "properties-below-the-key": b"a:\n    !t\n    b: 1\nc:\n     &x\n     - 1\n",
    "properties-below-the-dash": b"-\n    !t\n    b: 1\n-\n   &x\n   - 1\n",
    # Comments count from the entries they stand with.
    "comments": (
        b"a:\n    # c1\n    b: 1\n      # c2\n  # c3\n    c: 2\n    # c4\n\n    # c5\nd: 1\n"
    ),
    "comments-around-a-list": b"a:\n    # c1\n    - 1\n    # c2\nb:\n - 1\n # c3\n",
    # The text of a scalar stays where it is.
    "scalars": b"a:\n b: |\n  x\n c: >1\n   y\n d: x\n  y\n e: 'x\n\n  y'\n",
    # A document that does not start in column 0.
    "root-mapping": b"  a: 1\n  b:\n    c: 1\n",
    "root-list": b" - a: 1\n   b: 2\n - 2\n",
    "root-comments": b"# c1\n  # c2\n  a: 1\n  # c3\n  b: 2\n  # c4\n# c5\n",
    "root-below-a-marker": b"---\n  a: 1\n---\n - 1\n---\nb: 1\n",
    "root-below-an-anchor": b"&x\n  a: 1\n",
}


@pytest.mark.parametrize("line_break", [b"\n", b"\r\n"], ids=["lf", "crlf"])
@pytest.mark.parametrize("source", KEPT.values(), ids=KEPT)
def test_a_rebuild_keeps_the_indentation(source: bytes, line_break: bytes) -> None:
    """Every collection stays as far from its key, dash or `?` as it was."""
    source = source.replace(b"\n", line_break)
    doc = yamlrocks.loads(source, option=RT)
    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"? a\n:" + b" " * 300 + b"b: 1\n",
            b"? a\n:\n  b: 1\n",
            id="too-far-behind-a-colon",
        ),
        pytest.param(
            b"?" + b" " * 300 + b"- a\n: b\n",
            b"?\n  - a\n: b\n",
            id="too-far-behind-a-question-mark",
        ),
        pytest.param(
            b"a:\n" + b" " * 300 + b"b: 1\n", b"a:\n  b: 1\n", id="too-far-in"
        ),
        pytest.param(
            b"-" + b" " * 300 + b"a: 1\n", b"- a: 1\n", id="too-far-behind-a-dash"
        ),
        pytest.param(
            b"- \n" + b" " * 300 + b"a: 1\n",
            b"- \n  a: 1\n",
            id="too-far-below-a-dash",
        ),
        pytest.param(
            b"-\n" + b" " * 300 + b"- 1\n",
            b"-\n  - 1\n",
            id="list-too-far-below-a-dash",
        ),
    ],
)
def test_a_collection_without_a_kept_distance_goes_a_step_in(
    source: bytes, expected: bytes
) -> None:
    """Very far in, the emitter's own step holds."""
    output = reemit.emit_from_tree(yamlrocks.loads(source, option=RT))
    assert output == expected
    assert reemit.data_of(output) == reemit.data_of(source)
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


SOURCE = (
    b"on:\n"
    b"    issues:\n"
    b"        types: [opened]\n"
    b"    list:\n"
    b"     - a: 1\n"
    b"       b:\n"
    b"         c: 2\n"
    b"     -   d: 3\n"
    b"         e: 4\n"
    b"last: 1\n"
)


@pytest.mark.parametrize(
    ("path", "old", "new"),
    [
        pytest.param(("last",), b"last: 1", b"last: 5", id="elsewhere"),
        pytest.param(("on", "list", 0, "a"), b"a: 1", b"a: 5", id="in-an-item"),
        pytest.param(("on", "list", 0, "b", "c"), b"c: 2", b"c: 5", id="further-in"),
        pytest.param(("on", "list", 1, "d"), b"d: 3", b"d: 5", id="behind-a-dash"),
    ],
)
def test_an_edit_leaves_the_indentation_around_it(
    path: tuple[str | int, ...], old: bytes, new: bytes
) -> None:
    """A value set next to such collections changes only its own line."""
    doc = yamlrocks.loads(SOURCE, option=RT)
    doc.locate(path).value = 5
    assert reemit.emit_both_ways(doc) == SOURCE.replace(old, new)


def test_entries_added_and_removed_keep_the_columns_of_the_rest() -> None:
    """A new entry lines up with those of its collection, and the rest stays."""
    doc = yamlrocks.loads(SOURCE, option=RT)
    doc["on"]["issues"]["new"] = 1
    doc["on"]["list"].append(2)
    doc["on"]["list"][1]["f"] = 5
    del doc["on"]["list"][0]["b"]

    assert reemit.emit_both_ways(doc) == (
        b"on:\n"
        b"    issues:\n"
        b"        types: [opened]\n"
        b"        new: 1\n"
        b"    list:\n"
        b"     - a: 1\n"
        b"     -   d: 3\n"
        b"         e: 4\n"
        b"         f: 5\n"
        b"     - 2\n"
        b"last: 1\n"
    )


def test_a_new_collection_follows_the_layout_of_the_document() -> None:
    """What an edit adds is indented as the first mapping and list are."""
    doc = yamlrocks.loads(SOURCE, option=RT)
    doc["new"] = {"a": {"b": 1}, "c": [1, {"d": 1, "e": 2}]}

    assert reemit.emit_both_ways(doc) == SOURCE + (
        b"new:\n    a:\n        b: 1\n    c:\n     - 1\n     - d: 1\n       e: 2\n"
    )


def test_a_replaced_collection_does_not_keep_the_old_distance() -> None:
    """A collection in the place of another is laid out as a new one."""
    source = b"a:\n  b: 1\nc:\n     d: 1\n"
    doc = yamlrocks.loads(source, option=RT)
    doc["c"] = {"e": 1}
    assert reemit.emit_both_ways(doc) == b"a:\n  b: 1\nc:\n  e: 1\n"


def test_an_emptied_mapping_takes_new_entries_where_it_stood() -> None:
    """A mapping that lost all its entries is still the one that was loaded."""
    doc = yamlrocks.loads(b"a:\n  b: 1\nc:\n     d: 1\n", option=RT)
    del doc["c"]["d"]
    doc["c"]["e"] = 1
    assert reemit.emit_from_tree(doc) == b"a:\n  b: 1\nc:\n     e: 1\n"


@pytest.mark.parametrize("attribute", ["anchor", "tag"])
@pytest.mark.parametrize(
    "source",
    [b"a:\n- 1\n", b"a:\n - 1\n", b"a:\n    b: 1\n", b"a:\n b: 1\n"],
    ids=["list-flush", "list-one-in", "mapping-four-in", "mapping-one-in"],
)
def test_a_property_set_on_a_collection_binds_to_it(
    source: bytes, attribute: str
) -> None:
    """An anchor or a tag set behind the key leaves the collection where it was."""
    doc = yamlrocks.loads(source, option=RT)
    setattr(doc.node["a"], attribute, "x" if attribute == "anchor" else "!x")

    output = reemit.emit_both_ways(doc)

    written = b" &x" if attribute == "anchor" else b" !x"
    assert output == source.replace(b"a:", b"a:" + written, 1)
    assert getattr(yamlrocks.loads(output, option=RT).node["a"], attribute) is not None


@pytest.mark.parametrize("source", [b"- &x\n a: 1\n", b"- &x\n - 1\n"])
def test_an_item_one_column_in_never_joins_its_dash(source: bytes) -> None:
    """Without its anchor, an item right below its dash has no room on that line."""
    doc = yamlrocks.loads(source, option=RT)
    doc.node[0].anchor = None
    assert reemit.emit_both_ways(doc) == source.replace(b" &x", b"")


def test_a_comment_set_below_an_indented_root_lines_up_with_it() -> None:
    """Both ways to write a document put the comment in the column of its root."""
    doc = yamlrocks.loads(b"  a: 1\n  b: 2\n", option=RT)
    doc.node.comment_after = "note"
    assert reemit.emit_both_ways(doc) == b"  a: 1\n  b: 2\n  # note\n"


def test_a_view_starts_in_the_first_column() -> None:
    """The text of a nested value leaves out how far it stood from its key."""
    doc = yamlrocks.loads(SOURCE, option=RT)
    assert doc["on"]["issues"].to_yaml() == b"types: [opened]\n"
    assert doc["on"]["list"].to_yaml() == (
        b"- a: 1\n  b:\n    c: 2\n-   d: 3\n    e: 4\n"
    )


def test_an_included_file_keeps_its_indentation(tmp_path: pathlib.Path) -> None:
    """The collections of an included file, its root too, stay in their columns."""
    included = b"  a:\n      b: 1\n  c:\n  - 1\n"
    (tmp_path / "part.yaml").write_bytes(included)
    source = b"x:\n    part: !include part.yaml\n"
    doc = yamlrocks.loads(
        source, option=RT | yamlrocks.OPT_INCLUDES, include_dir=str(tmp_path)
    )

    assert reemit.emit_from_tree(doc) == source
    assert list(reemit.emit_includes_from_tree(doc).values()) == [included]


@pytest.mark.parametrize(
    ("option", "expected"),
    [
        pytest.param(0, b"a:\n  b:\n    - c: 1\n      d: 2\n", id="default"),
        pytest.param(
            yamlrocks.OPT_INDENT_4,
            b"a:\n    b:\n        - c: 1\n          d: 2\n",
            id="indent-4",
        ),
        pytest.param(
            yamlrocks.OPT_INDENTLESS_SEQUENCES,
            b"a:\n  b:\n  - c: 1\n    d: 2\n",
            id="indentless",
        ),
    ],
)
def test_the_options_of_dumps_say_how_it_indents(option: int, expected: bytes) -> None:
    """Dumped data follows the options, not the columns it was loaded from."""
    doc = yamlrocks.loads(b"a:\n   b:\n     -   c: 1\n         d: 2\n", option=RT)
    data = doc.to_dict()
    assert yamlrocks.dumps(data, option=option) == expected
    assert yamlrocks.dumps(data, option=option, represent=lambda _: None) == expected
