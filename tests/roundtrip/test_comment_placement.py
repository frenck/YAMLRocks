"""Comment placement across every shape, edit, and cursor.

The introducer-line comment (`key: # note`, `- # note`) is stored with the
node's other head comments, and the two can straddle a sequence dash: some
lines belong above it, some below. That split is easy to get right for one
shape and wrong for the next, so these sweeps assert the invariants over the
whole matrix rather than case by case:

* an edit anywhere must not lose a comment, move it to another line, or make
  the document unparsable, and
* reading ``comment_before`` from any cursor and assigning it straight back
  must leave the document byte-for-byte unchanged.
"""

from __future__ import annotations

import pathlib
import re
from collections.abc import Callable
from typing import Any

import pytest
import yaml

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP
COMMENT = re.compile(rb"#\s*(c\d+)")

# One shape per node kind an introducer comment can precede. `c1` sits above the
# introducer, `c2` on it, `c3` below it.
SHAPES = {
    "map-block-map": b"k: # c2\n  # c3\n  a: 1\nz: 9\n",
    "map-block-seq": b"k: # c2\n  # c3\n  - 1\nz: 9\n",
    "map-scalar": b"k: # c2\n  # c3\n  v\nz: 9\n",
    "map-flow": b"k: # c2\n  # c3\n  [1]\nz: 9\n",
    "map-block-scalar": b"k: # c2\n  # c3\n  |\n  text\nz: 9\n",
    "map-anchored": b"k: &a # c2\n  # c3\n  v\nz: 9\n",
    "map-above-and-on": b"# c1\nk: # c2\n  a: 1\nz: 9\n",
    "seq-block-map": b"- x\n# c1\n- # c2\n  # c3\n  a: 1\n",
    "seq-block-seq": b"- x\n# c1\n- # c2\n  # c3\n  - 1\n",
    "seq-scalar": b"- x\n# c1\n- # c2\n  # c3\n  v\n",
    "seq-flow": b"- x\n# c1\n- # c2\n  # c3\n  [1]\n",
    "seq-anchored": b"- x\n# c1\n- &a # c2\n  # c3\n  a: 1\n",
    "seq-nested": b"- x\n# c1\n- # c2\n  - 1\n",
    "map-trailing": b"k: v # c2\nz: 9\n",
    "seq-trailing": b"- y\n- v # c2\n",
    "map-flow-trailing": b"k: [1, 2] # c2\nz: 9\n",
    "seq-flow-trailing": b"- y\n- {a: 1, b: 2} # c2\n",
}

# Each operation is applied to the commented entry, except the first, which
# edits an unrelated one to force the AST path.
OPERATIONS = [
    "edit elsewhere",
    "read comment",
    "set same comment",
    "set same comment_before",
    "replace value",
]


def _entries(doc, name):
    """The commented node and an unrelated one, for a shape."""
    if name.startswith("seq"):
        return doc.node[1], doc.node[0]
    return doc.node["k"], doc.node["z"]


def _apply(operation, target, other):
    if operation == "edit elsewhere":
        other.value = "EDITED"
    elif operation == "read comment":
        # A read alone must not disturb anything either.
        assert target.comment is None or isinstance(target.comment, str)
    elif operation == "set same comment":
        target.comment = target.comment
    elif operation == "set same comment_before":
        target.comment_before = target.comment_before
    elif operation == "replace value":
        target.value = {"new": 1}


@pytest.mark.parametrize("name", sorted(SHAPES))
@pytest.mark.parametrize("operation", OPERATIONS)
def test_no_edit_loses_a_comment(name: str, operation: str) -> None:
    """Every comment survives every edit, and the result still parses."""
    source = SHAPES[name]
    doc = yamlrocks.loads(source, option=RT)
    _apply(operation, *_entries(doc, name))
    # Rendered from the tree: setting a comment to its own value is no edit,
    # so `to_yaml` would replay the cached source.
    emitted = reemit.emit_from_tree(doc)

    assert sorted(COMMENT.findall(emitted)) == sorted(COMMENT.findall(source))
    yaml.safe_load(emitted)


@pytest.mark.parametrize("name", sorted(SHAPES))
def test_an_unrelated_edit_keeps_every_comment_on_its_line(name: str) -> None:
    """Editing one value moves nothing else: each comment keeps its own line."""
    source = SHAPES[name]
    doc = yamlrocks.loads(source, option=RT)
    _apply("edit elsewhere", *_entries(doc, name))

    def lines(text: bytes) -> dict[bytes, int]:
        return {
            found: number
            for number, line in enumerate(text.split(b"\n"))
            for found in COMMENT.findall(line)
        }

    assert lines(reemit.emit_both_ways(doc)) == lines(source)


# Every combination of a sequence item with or without a comment on its dash,
# with or without comments above and below it, addressed from every cursor that
# can reach one. Generated rather than listed: the cell this missed the first
# time (the first key of an item whose dash carries no comment) is exactly the
# kind a hand-written list of examples leaves out.
def _item_sources() -> dict[str, bytes]:
    sources = {}
    for above in ("", "# above\n"):
        for dash in ("", " # dash"):
            for below in ("", "  # below\n"):
                # A comment below the dash needs one on the dash to sit under.
                if below and not dash:
                    continue
                name = f"above={bool(above)},dash={bool(dash)},below={bool(below)}"
                sources[name] = (
                    b"- first: 0\n"
                    + above.encode()
                    + b"-"
                    + dash.encode()
                    + b"\n"
                    + below.encode()
                    + b"  a: 1\n  b: 2\n"
                ).replace(b"-\n  a: 1", b"- a: 1")
    return sources


ITEM_SOURCES = _item_sources()

# Which node each cursor addresses, and how to find the line its "before"
# comments precede. The item's line is its own `-`, which is the *second* dash
# in these sources; the keys are found by their text. When the dash carries no
# comment the item and its first key share that one line, so the two cursors
# address the same block by design.
CURSORS = {
    "item": (lambda doc: doc.node[1], lambda lines: _second_dash(lines)),
    "first-key": (
        lambda doc: doc.node[1]["a"],
        lambda lines: _line_with(lines, b"a: 1"),
    ),
    "second-key": (
        lambda doc: doc.node[1]["b"],
        lambda lines: _line_with(lines, b"b: 2"),
    ),
}


def _second_dash(lines: list[bytes]) -> int:
    """The line of the second item's `-`."""
    dashes = [i for i, line in enumerate(lines) if line.lstrip().startswith(b"-")]
    return dashes[1]


def _line_with(lines: list[bytes], text: bytes) -> int:
    return next(i for i, line in enumerate(lines) if text in line)


def _comments_directly_above(source: bytes, line_of) -> str | None:
    """The comment lines immediately above a line, the oracle for the getter.

    Whatever a reader sees written above that line, and nothing further up.
    """
    lines = source.split(b"\n")
    index = line_of(lines)
    collected = []
    while index > 0 and lines[index - 1].strip().startswith(b"#"):
        index -= 1
        collected.insert(0, lines[index].strip().lstrip(b"#").strip().decode())
    return "\n".join(collected) if collected else None


@pytest.mark.parametrize("name", sorted(ITEM_SOURCES))
@pytest.mark.parametrize("cursor", sorted(CURSORS))
def test_comment_before_matches_what_is_written_above_that_line(
    name: str, cursor: str
) -> None:
    """Each cursor reports exactly the comment lines written above its own line."""
    source = ITEM_SOURCES[name]
    resolve, line_of = CURSORS[cursor]
    doc = yamlrocks.loads(source, option=RT)

    assert resolve(doc).comment_before == _comments_directly_above(source, line_of)


@pytest.mark.parametrize("name", sorted(ITEM_SOURCES))
@pytest.mark.parametrize("cursor", sorted(CURSORS))
def test_comment_before_writes_back_where_it_was_read(name: str, cursor: str) -> None:
    """Assigning ``comment_before`` its own value changes nothing, from any cursor."""
    source = ITEM_SOURCES[name]
    resolve, _ = CURSORS[cursor]
    doc = yamlrocks.loads(source, option=RT)
    node = resolve(doc)
    node.comment_before = node.comment_before
    assert doc.to_yaml() == source
    # Rendered from the tree, so the source cache cannot hide a move.
    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "name", sorted(name for name in ITEM_SOURCES if "dash=True" in name)
)
def test_writing_one_side_of_a_dash_leaves_the_other_alone(name: str) -> None:
    """With a comment on the dash, the item and its first key own separate blocks.

    Without one they share a line, and so address the same block on purpose;
    only a dash comment splits them.
    """
    source = ITEM_SOURCES[name]
    doc = yamlrocks.loads(source, option=RT)
    below = doc.node[1]["a"].comment_before
    doc.node[1].comment_before = "written above"
    assert doc.node[1]["a"].comment_before == below

    doc = yamlrocks.loads(source, option=RT)
    above = doc.node[1].comment_before
    doc.node[1]["a"].comment_before = "written below"
    assert doc.node[1].comment_before == above


# The comment on a mapping's own key line, reached from the first key inside it.
def test_mapping_first_key_reports_the_leading_block() -> None:
    """A mapping's leading comments stay readable from its first key."""
    doc = yamlrocks.loads(b"parent: # note\n  # leading\n  first: 1\n", option=RT)
    assert doc.node["parent"].comment == "note"
    assert doc.node["parent"]["first"].comment_before == "leading"


# An entry left empty with only a comment after its introducer, and the same
# document once a sibling is edited. The entry stays empty, with its comment
# where it was: a `null` token would put text on a line the author left bare.
COMMENTED_EMPTY_ENTRIES = [
    pytest.param(b"-  # note\n- 1\n", [1], b"-  # note\n- 2\n", id="sequence-item"),
    pytest.param(
        b"a:  # note\nb: 1\n", ["b"], b"a:  # note\nb: 2\n", id="mapping-value"
    ),
    pytest.param(b"a: # note\nb: 1\n", ["b"], b"a: # note\nb: 2\n", id="one-space"),
    pytest.param(
        b"a:  # note\r\nb: 1\r\n", ["b"], b"a:  # note\r\nb: 2\r\n", id="crlf"
    ),
    pytest.param(
        b"x: 0\na:  # note\nb: 1\n",
        ["b"],
        b"x: 0\na:  # note\nb: 2\n",
        id="not-on-the-first-line",
    ),
    pytest.param(
        b"x:\n  a:   # note\n  b: 1\nc: 1\n",
        ["c"],
        b"x:\n  a:   # note\n  b: 1\nc: 2\n",
        id="nested-mapping",
    ),
    pytest.param(
        b"x:\n  -   # note\n  - 1\nc: 1\n",
        ["c"],
        b"x:\n  -   # note\n  - 1\nc: 2\n",
        id="nested-sequence",
    ),
    pytest.param(
        b"- a:  # note\n  b: 1\n- 2\n",
        [1],
        b"- a:  # note\n  b: 1\n- 3\n",
        id="mapping-in-sequence",
    ),
    pytest.param(
        b"a :  # note\nz: 1\n", ["z"], b"a :  # note\nz: 2\n", id="space-before-colon"
    ),
    pytest.param(
        b"a   :  # note\nz: 1\n",
        ["z"],
        b"a   :  # note\nz: 2\n",
        id="spaces-before-colon",
    ),
    pytest.param(
        b"&x k: 1\n*x : # c\nz: 1\n",
        ["z"],
        b"&x k: 1\n*x : # c\nz: 2\n",
        id="alias-key",
    ),
    pytest.param(b"{a}: # c\nz: 1\n", ["z"], b"{a}: # c\nz: 2\n", id="flow-key"),
    pytest.param(
        b"a :  # note\n  v\nz: 1\n",
        ["z"],
        b"a :  # note\n  v\nz: 2\n",
        id="value-below-the-key",
    ),
    pytest.param(
        b"q: {a: , b: 1}\nz: 1\n",
        ["z"],
        b"q: {a: , b: 1}\nz: 2\n",
        id="flow-mapping",
    ),
]


@pytest.mark.parametrize(("source", "path", "expected"), COMMENTED_EMPTY_ENTRIES)
def test_commented_empty_entry_stays_empty_after_a_sibling_edit(
    source: bytes, path: list[str | int], expected: bytes
) -> None:
    """An empty entry keeps no token and its comment's spacing when a sibling changes."""
    doc = yamlrocks.loads(source, option=RT)
    before = doc.to_dict()
    parent = doc
    for step in path[:-1]:
        parent = parent[step]
    parent[path[-1]] = parent[path[-1]] + 1
    out = reemit.emit_from_tree(doc)

    assert out == expected
    assert yamlrocks.loads(out) == doc.to_dict()
    assert yamlrocks.loads(out, option=RT).to_dict() == doc.to_dict()
    assert doc.to_dict() != before


def test_commented_empty_value_owns_its_comment() -> None:
    """A comment after an empty value's `:` is that value's, not the next key's."""
    doc = yamlrocks.loads(b"x:\n  a:   # note\n  b: 1\n", option=RT)

    assert doc.node["x"]["a"].comment == "note"
    assert doc.node["x"]["b"].comment_before is None


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"x: 1\nq: {a: # note\n  , b: 1}\n", b"    a: # note\n", id="after-colon"
        ),
        pytest.param(
            b"x: 1\nq: {a: , # note\n  b: 1}\n", b"    a: # note\n", id="after-comma"
        ),
        pytest.param(
            b"x: 1\nq: {a:   # note\n  , b: 1}\n", b"    a:   # note\n", id="padded"
        ),
        pytest.param(
            b"x: 1\nq: {a, # note\n  b: 1}\n", b"    a # note\n", id="key-only"
        ),
    ],
)
def test_commented_empty_flow_value_keeps_its_comment(
    source: bytes, expected: bytes
) -> None:
    """A comment after an empty flow value stays with it when the next entry goes."""
    doc = yamlrocks.loads(source, option=RT)
    assert doc.node["q"]["a"].comment == "note"

    del doc["q"]["b"]
    assert expected in doc.to_yaml()


def test_comment_after_a_flow_mapping_is_not_its_empty_value_s() -> None:
    """A comment past the closing `}` trails the mapping, not its empty last value."""
    doc = yamlrocks.loads(b"x: 1\nq: {a: } # note\n", option=RT)

    assert doc.node["q"]["a"].comment is None
    assert doc.node["q"].comment == "note"


@pytest.mark.parametrize(
    ("source", "owner", "data"),
    [
        (b"q: {a # note\n  }\nz: 1\n", "a", {"a": None}),
        (b"q: {a, b # note\n  }\nz: 1\n", "b", {"a": None, "b": None}),
        (b"q: {a\n  , # note\n  b: 1}\nz: 1\n", "a", {"a": None, "b": 1}),
        (b"a: &k a\nq: {*k # note\n  }\nz: 1\n", "a", {"a": None}),
    ],
)
def test_key_only_flow_entry_keeps_its_comment(
    source: bytes, owner: str, data: dict[str, int | None]
) -> None:
    """A comment after a key with no `:` stays inside the braces with that key."""
    doc = yamlrocks.loads(source, option=RT)
    assert doc.node["q"][owner].comment == "note"
    assert doc.node["q"].comment is None

    del doc["z"]
    output = doc.to_yaml()
    assert output.index(b"# note") < output.index(b"}")
    assert yamlrocks.loads(output)["q"] == data


@pytest.mark.parametrize(
    "source",
    [b"? a # note\nb: 1\nc: 2\n", b"x:\n  ? a # note\n  b: 1\n  c: 2\n"],
)
def test_explicit_key_without_a_colon_keeps_its_comment(source: bytes) -> None:
    """A comment after `? key` with no `:` stays with that entry when the next goes."""
    doc = yamlrocks.loads(source, option=RT)
    mapping = doc["x"] if source.startswith(b"x:") else doc

    del mapping["b"]
    assert b"# note" in doc.to_yaml()


def test_non_breaking_space_before_a_comment_is_an_entry() -> None:
    """A U+00A0 key between an empty value and a comment owns the comment."""
    doc = yamlrocks.loads("x: 1\nq: {a: , \u00a0 # note\n  }\n".encode(), option=RT)
    assert doc.node["q"]["a"].comment is None


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (b"? a\n# keep\n:\nb: 1\nc: 2\n", b"? a\n# keep\n:\nb: 1\n"),
        (b"? a\n# keep\n: !t\nb: 1\nc: 2\n", b"? a\n# keep\n: !t\nb: 1\n"),
        (
            b"? a\n# keep\n: # inline\n# below\nb: 1\nc: 2\n",
            b"? a\n# keep\n: # inline\n# below\nb: 1\n",
        ),
    ],
)
def test_comment_above_an_empty_explicit_value_survives_an_edit(
    source: bytes, expected: bytes
) -> None:
    """A comment between `? key` and an empty value's `:` stays above the `:`."""
    doc = yamlrocks.loads(source, option=RT)

    del doc["c"]
    assert doc.to_yaml() == expected


def test_empty_flow_value_leaves_the_next_entry_s_comment_alone() -> None:
    """A comment past the next entry is that entry's, so deleting the empty one keeps it."""
    doc = yamlrocks.loads(b"x: 1\nq: {a: , b: 1 # note\n  }\n", option=RT)
    assert doc.node["q"]["a"].comment is None
    assert doc.node["q"]["b"].comment == "note"

    del doc["q"]["a"]
    assert b"b: 1 # note" in doc.to_yaml()


@pytest.mark.parametrize("key", [b"a", b'"}"'])
def test_empty_single_pair_value_owns_its_comment(key: bytes) -> None:
    """An empty value of a flow sequence pair keeps its comment, a quoted `}` key or not."""
    doc = yamlrocks.loads(b"x: 1\nq: [" + key + b": # note\n  , b]\n", option=RT)
    pair = doc.node["q"][0]
    assert pair[yamlrocks.loads(key)].comment == "note"

    doc["q"][1] = "c"
    assert key + b": , # note" in reemit.emit_from_tree(doc)


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b"a:  # note\nb: 1\n", b"a: null  # note\nb: 1\n", id="commented"),
        pytest.param(b"a: 1\nb: 1\n", b"a:\nb: 1\n", id="bare"),
    ],
)
def test_none_assigned_to_a_value_keeps_its_rendering(
    source: bytes, expected: bytes
) -> None:
    """An assigned `None` is a new value: it follows the null rules, not the empty source."""
    doc = yamlrocks.loads(source, option=RT)
    doc["a"] = None

    assert reemit.emit_both_ways(doc) == expected


@pytest.mark.parametrize("key", ["a", "!t", "&x", "!t a", "[a]", "|\n  a"])
@pytest.mark.parametrize(
    "value", [" 1", " &y 1", " [1]", " |\n  text", " 1 # note", ""]
)
def test_comment_between_an_explicit_key_and_its_value_stays(
    key: str, value: str
) -> None:
    """A comment above an explicit entry's `:` is written back there on an edit."""
    src = f"? {key}\n# keep\n# both\n:{value}\nz: 1\n"
    doc = yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP)

    doc["z"] = 2

    assert reemit.emit_both_ways(doc).decode() == src.replace("z: 1", "z: 2")


def test_comment_above_an_explicit_entrys_include_stays(tmp_path: pathlib.Path) -> None:
    """The comment above the `:` of an included value stays in the including file."""
    main = tmp_path / "main.yaml"
    # Bytes, as `write_text` turns each newline into CRLF on Windows.
    main.write_bytes(b"? a\n# keep\n: !include child.yaml\nz: 1\n")
    (tmp_path / "child.yaml").write_text("# own\nkey: 1\n")
    doc = yamlrocks.load(main, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES)

    doc["z"] = 2

    assert reemit.emit_both_ways(doc) == b"? a\n# keep\n: !include child.yaml\nz: 2\n"


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(
            b"a: [1, 2] # c\nz: {p: 1}\n",
            ["z", "p"],
            b"a: [1, 2] # c\nz: {}\n",
            id="edit-elsewhere",
        ),
        pytest.param(
            b"a: [1, 2] # c\nz:\n- k: 1\n  m: 2\n",
            ["z", 0, "k"],
            b"a: [1, 2] # c\nz:\n- m: 2\n",
            id="edit-in-a-block-elsewhere",
        ),
        pytest.param(
            b"a: {x: 1, y: 2} # c\n", ["a", "x"], b"a: {y: 2} # c\n", id="first-entry"
        ),
        pytest.param(
            b"a: {x: 1, y: 2} # c\n", ["a", "y"], b"a: {x: 1} # c\n", id="last-entry"
        ),
        pytest.param(b"a: {x: 1} # c\n", ["a", "x"], b"a: {} # c\n", id="only-entry"),
        pytest.param(b"a: [1, 2] # c\n", ["a", 0], b"a: [2] # c\n", id="first-item"),
    ],
)
def test_deleting_keeps_a_comment_behind_a_flow_collection(
    source: bytes, path: list[str | int], expected: bytes
) -> None:
    """A comment past the closing bracket stays there, on one line, when an entry goes."""
    doc = yamlrocks.loads(source, option=RT)
    parent = doc
    for step in path[:-1]:
        parent = parent[step]
    del parent[path[-1]]

    output = doc.to_yaml()
    assert output == expected
    assert yamlrocks.loads(output) == doc.to_dict()


def test_adding_an_entry_keeps_a_comment_behind_a_flow_mapping() -> None:
    """A new entry goes inside the braces, with the comment still behind them."""
    doc = yamlrocks.loads(b"a: {x: 1, y: 2} # c\n", option=RT)
    doc["a"]["w"] = 5

    output = doc.to_yaml()
    assert output == b"a: {x: 1, y: 2, w: 5} # c\n"
    assert yamlrocks.loads(output) == {"a": {"x": 1, "y": 2, "w": 5}}


# Every place a flow collection can carry a comment past its closing bracket.
# `None` is a document that re-emits from its tree as it was written.
FLOW_TRAILING = [
    pytest.param(b"a: [1, 2] # c\n", ["a"], None, id="sequence"),
    pytest.param(b"a: {x: 1, y: 2} # c\n", ["a"], None, id="mapping"),
    pytest.param(b"a: [1, 2]   # c\n", ["a"], None, id="padded"),
    pytest.param(b"- [1, 2] # c\n- 3\n", [0], None, id="sequence-item"),
    pytest.param(b"- {x: 1} # c\n- 3\n", [0], None, id="mapping-item"),
    pytest.param(b"- - [1] # c\n  - 2\n", [0, 0], None, id="compact-item"),
    pytest.param(b"a: [1, [2, 3]] # c\n", ["a"], None, id="nested-last"),
    pytest.param(b"a: [[1, 2], 3] # c\n", ["a"], None, id="nested-first"),
    pytest.param(b"a: {x: {y: [1]}} # c\n", ["a"], None, id="nested-mapping"),
    pytest.param(b"a: [] # c\n", ["a"], None, id="empty-sequence"),
    pytest.param(b"a: {} # c\n", ["a"], None, id="empty-mapping"),
    pytest.param(b"a: {x: } # c\n", ["a"], None, id="empty-value"),
    pytest.param(b"a: &x [1, 2] # c\n", ["a"], None, id="anchored"),
    pytest.param(b"a: !t [1, 2] # c\n", ["a"], None, id="tagged"),
    pytest.param(b"[1, 2] # c\n", [], None, id="root-sequence"),
    pytest.param(b"{x: 1} # c\n", [], None, id="root-mapping"),
    pytest.param(b"a: [1,\n  2] # c\nz: 1\n", ["a"], None, id="two-lines"),
    pytest.param(
        b"a: {\n  x: 1\n  }  # c\nz: 1\n", ["a"], None, id="bracket-on-its-own-line"
    ),
    pytest.param(b"[1,\n 2\n] # c\n", [], None, id="multi-line-root"),
]


@pytest.mark.parametrize(("source", "path", "expected"), FLOW_TRAILING)
def test_comment_past_a_closing_bracket_is_the_collection_s(
    source: bytes, path: list[str | int], expected: bytes | None
) -> None:
    """The comment is read from the collection, and written behind its bracket again."""
    doc = yamlrocks.loads(source, option=RT)
    node = doc.node
    for step in path:
        node = node[step]
    assert node.comment == "c"
    assert doc.to_yaml() == source

    output = reemit.emit_from_tree(doc)
    assert output == (expected or source)
    assert reemit.data_of(output) == reemit.data_of(source)


def test_no_entry_reports_the_comment_behind_its_flow_collection() -> None:
    """Neither an item nor the key below has a comment past a closing bracket."""
    doc = yamlrocks.loads(b"a: [1, [2]] # c\nb: {\n  x: 1\n  } # d\nz: 1\n", option=RT)

    assert doc.node["a"][0].comment is None
    assert doc.node["a"][1].comment is None
    assert doc.node["b"]["x"].comment is None
    assert doc.node["z"].comment_before is None


def test_comments_inside_and_behind_a_flow_collection_are_both_kept() -> None:
    """An item's own comment stays with it, next to the one behind the bracket."""
    source = b"a: [1, # one\n  2] # c\nz: 1\n"
    doc = yamlrocks.loads(source, option=RT)
    assert doc.node["a"][0].comment == "one"
    assert doc.node["a"].comment == "c"

    output = reemit.emit_from_tree(doc)
    assert re.findall(rb"# (\w+)", output) == [b"one", b"c"]
    assert output.index(b"# one") < output.index(b"]") < output.index(b"# c")
    assert yamlrocks.loads(output) == yamlrocks.loads(source)


def test_comment_behind_a_nested_flow_collection_is_the_nested_one_s() -> None:
    """A comment after an inner `],` trails that item, not the first scalar in it."""
    doc = yamlrocks.loads(b"a: [[1, 2], # in\n  3]\n", option=RT)
    assert doc.node["a"][0].comment == "in"

    assert reemit.emit_from_tree(doc) == b"a: [\n    [1, 2], # in\n    3\n  ]\n"


@pytest.mark.parametrize("introducer", [b"a:", b"-"])
def test_comments_on_both_lines_of_a_flow_value_are_kept(introducer: bytes) -> None:
    """A flow value below a commented introducer keeps that comment and its own."""
    source = introducer + b" # up\n  [1, 2] # c\n"
    doc = yamlrocks.loads(source, option=RT)
    node = doc.node["a" if introducer == b"a:" else 0]
    assert node.comment == "up"

    output = reemit.emit_from_tree(doc)
    assert output == introducer + b" # up\n  # c\n  [1, 2]\n"


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b"[1, 2]: v # c\n", None, id="implicit"),
        pytest.param(b"[1, 2]: # c\n  - v\n", None, id="block-value"),
        pytest.param(b"? [1, 2] # c\n: v\n", b"? [1, 2]\n# c\n: v\n", id="explicit"),
        pytest.param(b"? {x: 1} # c\n", None, id="explicit-no-value"),
    ],
)
def test_comment_behind_a_flow_key_stays_out_of_the_key(
    source: bytes, expected: bytes | None
) -> None:
    """A comment on the line of a flow key goes with the entry, as for a scalar key."""
    doc = yamlrocks.loads(source, option=RT)

    output = reemit.emit_from_tree(doc)
    assert output == (expected or source)
    assert reemit.data_of(output) == reemit.data_of(source)


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"a: [1\n\n  ] # c\n\nz: 1\n", id="commented"),
        pytest.param(b"a: [1\n\n  ]\n\nz: 1\n", id="plain"),
        pytest.param(b"a: {x: 1,\n\n  y: 2}\n\n\nz: 1\n", id="mapping"),
        pytest.param(b"- [1\n\n  ]\n\n- 2\n", id="item"),
    ],
)
def test_blank_lines_inside_a_flow_collection_are_not_the_next_entry_s(
    source: bytes,
) -> None:
    """Only the blank lines past the closing bracket stand before the next entry."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"s: [  # note\n  ]\nk: 1\n", b"s: []  # note\nk: 1\n", id="sequence"
        ),
        pytest.param(
            b"s: {  # note\n  }\nk: 1\n", b"s: {}  # note\nk: 1\n", id="mapping"
        ),
        pytest.param(b"- [ # note\n  ]\n- 2\n", b"- [] # note\n- 2\n", id="item"),
        pytest.param(
            b"s: [[ # in\n  ], 2] # c\nk: 1\n",
            b"s: [\n    [], # in\n    2\n  ] # c\nk: 1\n",
            id="nested",
        ),
        pytest.param(
            b"s: [[ # in\n  ], 2 # c\n  ]\nk: 1\n",
            b"s: [\n    [], # in\n    2 # c\n  ]\nk: 1\n",
            id="nested-before-a-commented-item",
        ),
        pytest.param(
            b"s: [  # note\n  ] # c\nk: 1\n",
            b"s:\n  # note\n  [] # c\nk: 1\n",
            id="closing-bracket-commented-too",
        ),
        pytest.param(
            b"s: # up\n  [ # note\n  ] # c\nk: 1\n",
            b"s: # up\n  # note\n  # c\n  []\nk: 1\n",
            id="introducer-commented-too",
        ),
    ],
)
def test_comment_behind_an_opening_bracket_stays_with_an_empty_collection(
    source: bytes, expected: bytes
) -> None:
    """With no entry to take it, a comment behind `[` or `{` is the collection's."""
    doc = yamlrocks.loads(source, option=RT)
    assert doc.node["k" if b"k:" in source else 1].comment_before is None
    assert doc.to_yaml() == source

    output = reemit.emit_from_tree(doc)
    assert output == expected
    assert reemit.data_of(output) == reemit.data_of(source)


def _rebuilt(source: bytes) -> bytes:
    """`source` rebuilt from its tree, checked to keep its data, its comments, and still."""
    doc = yamlrocks.loads(source, option=RT)
    assert doc.to_yaml() == source

    output = reemit.emit_from_tree(doc)
    assert reemit.data_of(output) == reemit.data_of(source)

    comments = re.compile(rb"# ?(\w+)")
    assert sorted(comments.findall(output)) == sorted(comments.findall(source))

    again = reemit.emit_from_tree(yamlrocks.loads(output, option=RT))
    assert again == output
    return output


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"a: # n\n  1 # c\nz: 2\n", b"a: # n\n  # c\n  1\nz: 2\n", id="value"
        ),
        pytest.param(b"- # n\n  1 # c\n", b"- # n\n  # c\n  1\n", id="item"),
        pytest.param(b"a: # n\n  'q' # c\n", b"a: # n\n  # c\n  'q'\n", id="quoted"),
        pytest.param(b"a: # n\n  !t 1 # c\n", b"a: # n\n  # c\n  !t 1\n", id="tagged"),
        pytest.param(b"a: # n\n  [1] # c\n", b"a: # n\n  # c\n  [1]\n", id="flow"),
        pytest.param(
            b"k: &x 1\na: # n\n  *x # c\n",
            b"k: &x 1\na: # n\n  # c\n  *x\n",
            id="alias",
        ),
        pytest.param(
            b"a: # n\n  # m\n  1 # c\n",
            b"a: # n\n  # m\n  # c\n  1\n",
            id="comment-line-in-between",
        ),
        pytest.param(
            b"a: # n\n  x\n  y # c\nz: 2\n",
            b"a: # n\n  # c\n  x\n  y\nz: 2\n",
            id="multi-line",
        ),
        pytest.param(b"a: # n\n  | # c\n  text\n", None, id="block-scalar"),
    ],
)
def test_comments_on_the_introducer_and_behind_the_value_are_kept(
    source: bytes, expected: bytes | None
) -> None:
    """The second comment goes on a line below the introducer, whatever the value is."""
    assert _rebuilt(source) == (expected or source)


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"a: [1,\n  # note\n  ]\nb: 2\n",
            b"a: [\n    1,\n    # note\n  ]\nb: 2\n",
            id="sequence",
        ),
        pytest.param(
            b"a: [1\n  # note\n  ]\nb: 2\n",
            b"a: [\n    1,\n    # note\n  ]\nb: 2\n",
            id="no-comma",
        ),
        pytest.param(
            b"a: [1,\n  # note\n  ] # c\nb: 2\n",
            b"a: [\n    1,\n    # note\n  ] # c\nb: 2\n",
            id="closing-bracket-commented-too",
        ),
        pytest.param(
            b"a: {x: 1,\n  # note\n  }\nb: 2\n",
            b"a: {\n    x: 1,\n    # note\n  }\nb: 2\n",
            id="mapping",
        ),
        pytest.param(
            b"a: {x: ,\n  # note\n  }\nb: 2\n",
            b"a: {\n    x: ,\n    # note\n  }\nb: 2\n",
            id="empty-value",
        ),
        pytest.param(
            b"a: [\n  # only\n  ]\nb: 2\n",
            b"a: [\n    # only\n  ]\nb: 2\n",
            id="empty-collection",
        ),
        pytest.param(
            b"a: [1,\n  # one\n  2,\n  # two\n  # three\n  ]\nb: 2\n",
            b"a: [\n    1,\n    # one\n    2,\n    # two\n    # three\n  ]\nb: 2\n",
            id="between-entries-too",
        ),
        pytest.param(
            b"a: [[1,\n  # in\n  ], 2\n  # out\n  ]\nb: 2\n",
            b"a: [\n    [\n      1,\n      # in\n    ],\n    2,\n    # out\n  ]\nb: 2\n",
            id="nested",
        ),
        pytest.param(
            b"- [1,\n  # note\n  ] # c\n- 2\n",
            b"- [\n    1,\n    # note\n  ] # c\n- 2\n",
            id="item",
        ),
        pytest.param(
            b"? [1,\n  # note\n  ]\n: 2\n",
            b"? [\n    1,\n    # note\n  ]\n: 2\n",
            id="explicit-key",
        ),
        pytest.param(
            b"a: # n\n  [ # o\n  # note\n  ] # c\nb: 2\n",
            b"a: # n\n  # o\n  # c\n  [\n    # note\n  ]\nb: 2\n",
            id="every-place",
        ),
        pytest.param(
            b"a: [1,\n  # note\n  ]\n---\nb: 2\n",
            b"a: [\n    1,\n    # note\n  ]\n---\nb: 2\n",
            id="multi-document",
        ),
        pytest.param(
            b"[1,\n  # note\n]\n---\n# lead\n{x: 1\n  # in\n}\n# after\n",
            b"[\n    1,\n    # note\n  ]\n---\n# lead\n{\n    x: 1,\n    # in\n  }\n# after\n",
            id="multi-document-roots",
        ),
    ],
)
def test_comment_above_a_closing_bracket_stays_inside(
    source: bytes, expected: bytes
) -> None:
    """A comment on its own line above a closing bracket never leaves the collection."""
    assert _rebuilt(source) == expected


def test_comment_above_a_closing_bracket_is_the_collection_s_comment_after() -> None:
    """The collection reports it, and neither its last entry nor what follows does."""
    doc = yamlrocks.loads(b"a: [1,\n  # note\n  ] # c\nb: 2\n", option=RT)

    assert doc.node["a"].comment_after == "note"
    assert doc.node["a"].comment == "c"
    assert doc.node["a"][0].comment_after is None
    assert doc.node["b"].comment_before is None
    assert doc.to_tree().value[0][1].comment_after == "note"


def test_editing_the_next_document_keeps_a_comment_above_a_closing_bracket() -> None:
    """A document keeps its own text when another in the stream is edited."""
    source = b"a: [1,\n  # note\n  ] # c\n---\nb: 2\nd: 1\n"
    docs = yamlrocks.loads(source, option=RT)
    assert docs[1].node["b"].comment_before is None

    docs[1]["b"] = [3]
    assert docs.to_yaml().startswith(b"a: [1,\n  # note\n  ] # c\n---\nb:\n")


def test_replacing_a_flow_collection_takes_the_comments_inside_it() -> None:
    """A comment inside the brackets goes with the old value, the one behind stays."""
    doc = yamlrocks.loads(b"a: [1,\n  # note\n  ] # c\nb: 2\n", option=RT)
    doc["a"] = 5

    assert doc.node["a"].comment_after is None
    assert reemit.emit_both_ways(doc) == b"a: 5 # c\nb: 2\n"


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"a: [1, 2 # two\n  ]\n", b"a: [\n    1,\n    2 # two\n  ]\n", id="last"
        ),
        pytest.param(
            b"a: [1, 2, # two\n  3]\n",
            b"a: [\n    1,\n    2, # two\n    3\n  ]\n",
            id="behind-the-comma",
        ),
        pytest.param(
            b"a: {x: 1, y: 2 # two\n  }\n",
            b"a: {\n    x: 1,\n    y: 2 # two\n  }\n",
            id="mapping",
        ),
        pytest.param(
            b"a: [1, [2, 3] # in\n  ]\n",
            b"a: [\n    1,\n    [2, 3] # in\n  ]\n",
            id="nested",
        ),
        pytest.param(
            b"a: [1, # one\n  2, 3 # three\n  ]\n",
            b"a: [\n    1, # one\n    2,\n    3 # three\n  ]\n",
            id="two-lines",
        ),
        pytest.param(
            b"- [1, 'b, c' # two\n  ] # c\n",
            b"- [\n    1,\n    'b, c' # two\n  ] # c\n",
            id="item-with-closing-bracket-commented",
        ),
        pytest.param(
            b"a: [x: 1, y # two\n  ]\n",
            b"a: [\n    x: 1,\n    y # two\n  ]\n",
            id="behind-a-single-pair",
        ),
        pytest.param(
            b"a: ['x\n  y' # one\n  , 2]\n",
            b"a: [\n    'x\n  y', # one\n    2\n  ]\n",
            id="multi-line-scalar",
        ),
    ],
)
def test_comment_behind_the_last_entry_on_a_line_is_that_entry_s(
    source: bytes, expected: bytes
) -> None:
    """A comment belongs to the flow entry it directly follows, past at most a comma."""
    assert _rebuilt(source) == expected


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"a: [\n  1, # one\n  2\n  ]\n",
            b"a: [\n    1, # one\n    2\n  ]\n",
            id="behind-a-comma",
        ),
        pytest.param(
            b"a: [\n  'q', # one\n  \"d\" # two\n  ]\n",
            b"a: [\n    'q', # one\n    \"d\" # two\n  ]\n",
            id="quoted",
        ),
        pytest.param(
            b"a: {\n  x: 1,   # one\n  y: 'q'  # two\n  }\n",
            b"a: {\n    x: 1,   # one\n    y: 'q'  # two\n  }\n",
            id="padded-mapping",
        ),
        pytest.param(b"a: 'q'   # c\n", None, id="quoted-block-value"),
        pytest.param(b'- "a\\nb"  # c\n', None, id="escaped-block-item"),
        pytest.param(b"- &x 1\n- *x   # c\n", None, id="alias"),
        pytest.param(b"a: 'x\n  y'  # c\nz: 1\n", None, id="multi-line-scalar"),
        pytest.param(b'a: "x\\ny"\n\nz: 1\n', None, id="blank-line-below-an-escape"),
    ],
)
def test_padding_in_front_of_a_comment_is_stable(
    source: bytes, expected: bytes | None
) -> None:
    """The blanks in front of a `#` are written as they were, rebuild after rebuild."""
    assert _rebuilt(source) == (expected or source)


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"{[a,\n  # c\n  ]: v}\n",
            b"{\n    ? [\n      a,\n      # c\n    ]: v\n  }\n",
            id="above-the-bracket",
        ),
        pytest.param(
            b"{[a, # c\n  b]: v}\n",
            b"{? [\n    a, # c\n    b\n  ]: v}\n",
            id="on-an-item",
        ),
        pytest.param(
            b"{{x: 1, # c\n  y: 2}: v}\n",
            b"{? {\n    x: 1, # c\n    y: 2\n  }: v}\n",
            id="mapping-key",
        ),
    ],
)
def test_a_flow_key_holding_comments_is_written_explicit(
    source: bytes, expected: bytes
) -> None:
    """Comments spread a flow collection key over lines, so it gets a `?`."""
    assert _rebuilt(source) == expected

    # PyYAML takes an implicit key on one line only, and reads this one.
    yaml.compose(expected)


def test_setting_a_value_takes_the_comment_above_a_closing_bracket() -> None:
    """A comment inside the old brackets goes with the old value; set it again to keep it."""
    doc = yamlrocks.loads(b"a: [1,\n  # note\n  ] # c\nb: 2\n", option=RT)
    node = doc.node["a"]
    note = node.comment_after
    node.value = [9]
    assert doc.to_yaml() == b"a: # c\n- 9\nb: 2\n"

    doc.node["a"].comment_after = note
    assert doc.node["a"].comment_after == "note"
    assert yamlrocks.loads(doc.to_yaml()) == {"a": [9], "b": 2}


# -- An anchor or a tag below a commented introducer ---------------------------


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"a: # n\n  !t 1\n", id="tag-below"),
        pytest.param(b"a: # n\n  &x 1\nb: *x\n", id="anchor-below"),
        pytest.param(b"a: # n\n  !t &x [1]\n", id="both-below"),
        pytest.param(b"- # n\n  !t 1\n", id="item-below"),
        pytest.param(b"a: !t # n\n  1\n", id="tag-on-the-line"),
        pytest.param(b"- &x # n\n  1\n", id="item-on-the-line"),
    ],
)
def test_an_anchor_or_tag_stays_on_the_line_it_was_written(source: bytes) -> None:
    """Below a commented `key:` or `-`, an anchor or tag stays with the value, or on that line."""
    assert _rebuilt(source) == source


# -- A pair without braces in a flow sequence ----------------------------------


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"[a: v]\n", id="one"),
        pytest.param(b"[a: v, b, c: d]\n", id="among-items"),
        pytest.param(b"k: [a: [1], {b: 2}]\n", id="next-to-braces"),
        pytest.param(b"[? a: v]\n", id="explicit-key"),
        pytest.param(b"[[a, b]: v]\n", id="sequence-key"),
        pytest.param(b"[{a: 1}: v]\n", id="mapping-key"),
        pytest.param(b"['a': v, \"b\": w]\n", id="quoted-keys"),
        pytest.param(b"[&c c: d, !t e: f]\n", id="key-properties"),
        pytest.param(b"- [a: v]\n- {a: v}\n", id="in-a-block-sequence"),
    ],
)
def test_a_flow_pair_without_braces_stays_without(source: bytes) -> None:
    """A `key: value` item of a flow sequence is rebuilt as it was written, without braces."""
    assert _rebuilt(source) == source


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"[? [a, # c\n  b]: v]\n",
            b"[? [\n    a, # c\n    b\n  ]: v]\n",
            id="commented-key",
        ),
        pytest.param(
            b"k: [a: v, # c\n  b]\n",
            b"k: [\n    a: v, # c\n    b\n  ]\n",
            id="commented-value",
        ),
        pytest.param(
            b"k: [\n  # above\n  a: v]\n",
            b"k: [\n    # above\n    a: v\n  ]\n",
            id="comment-above",
        ),
    ],
)
def test_a_flow_pair_with_comments_stays_without_braces(
    source: bytes, expected: bytes
) -> None:
    """Comments give a pair a line of its own, and still no braces."""
    assert _rebuilt(source) == expected


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b"[: v]\n", b"[{: v}]\n", id="empty-key"),
        pytest.param(b"[? ]\n", b"[{? }]\n", id="explicit-empty-key"),
    ],
)
def test_a_flow_pair_with_an_empty_key_gets_braces(
    source: bytes, expected: bytes
) -> None:
    """Without braces an empty key does not read back next to other items."""
    assert _rebuilt(source) == expected


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda doc: doc[0].__setitem__("a", 5), b"[a: 5, b]\n", id="value"
        ),
        pytest.param(
            lambda doc: doc[0].__setitem__("z", 5),
            b"[{a: v, z: 5}, b]\n",
            id="key-added",
        ),
        pytest.param(
            lambda doc: setattr(doc.node[0], "anchor", "x"),
            b"[&x {a: v}, b]\n",
            id="anchored",
        ),
        pytest.param(
            lambda doc: doc.__setitem__(0, {"q": 1}), b"[{q: 1}, b]\n", id="replaced"
        ),
    ],
)
def test_an_edited_flow_pair_gets_braces_once_it_needs_them(edit, expected) -> None:
    """A pair stays without braces while it is one pair with nothing of its own to hold."""
    doc = yamlrocks.loads(b"[a: v, b]\n", option=RT)
    edit(doc)
    assert reemit.emit_both_ways(doc) == expected


# -- Comments that end a block collection in the middle of a document ----------


@pytest.mark.parametrize(
    ("source", "path"),
    [
        pytest.param(b"a:\n  b: 1\n  # foot\nc: 2\n", ["a"], id="mapping"),
        pytest.param(b"a:\n  - 1\n  # foot\nc: 2\n", ["a"], id="sequence"),
        pytest.param(
            b"a:\n  b:\n    x: 1\n    # foot\n  c: 2\nz: 1\n", ["a", "b"], id="nested"
        ),
        pytest.param(
            b"a:\n  b:\n    x: 1\n    # foot\nz: 1\n", ["a", "b"], id="ends-two-levels"
        ),
        pytest.param(b"- a: 1\n  # foot\n- b: 2\n", [0], id="item"),
        pytest.param(b"- - 1\n  # foot\n- 2\n", [0], id="nested-item"),
        pytest.param(b"a:\n  b: |\n    x\n  # foot\nz: 1\n", ["a"], id="block-scalar"),
        pytest.param(b"a:\n  b: 1\n\n  # foot\nz: 1\n", ["a"], id="below-a-blank-line"),
    ],
)
def test_a_comment_indented_into_a_block_ends_that_block(source: bytes, path) -> None:
    """A comment below a block collection, indented into it, is its `comment_after`."""
    doc = yamlrocks.loads(source, option=RT)
    node = doc.node
    for step in path:
        node = node[step]

    assert node.comment_after == "foot"
    assert _rebuilt(source) == source


@pytest.mark.parametrize(
    ("source", "owner"),
    [
        pytest.param(b"a:\n  b: 1\n# note\nc: 2\n", "c", id="at-the-next-key"),
        pytest.param(b"a: 1\n  # note\nc: 2\n", "c", id="below-a-scalar"),
        pytest.param(b"a:\n  b: 1\n\t# note\nc: 2\n", "c", id="tab"),
    ],
)
def test_a_comment_that_does_not_end_a_block_stays_above_the_next_entry(
    source: bytes, owner: str
) -> None:
    """A comment at the next entry's column, or below a scalar, is that entry's."""
    doc = yamlrocks.loads(source, option=RT)
    assert doc.node["a"].comment_after is None
    assert doc.node[owner].comment_before == "note"
    _rebuilt(source)


def test_a_replaced_block_leaves_the_comment_that_ends_it_as_written() -> None:
    """A comment written without a blank behind its `#` stays as it is below a new value."""
    doc = yamlrocks.loads(b"a:\n  b: 1\n  #x: 2\nc: 3\n", option=RT)
    doc["a"] = {"q": 1}
    assert doc.to_yaml() == b"a:\n  q: 1\n  #x: 2\nc: 3\n"
    assert doc.node["a"].comment_after == "x: 2"


def test_a_comment_below_the_dash_of_the_next_item_is_inside_it() -> None:
    """A comment below a lone `-` belongs to that item, not to the block above it."""
    doc = yamlrocks.loads(b"- a:\n    x: 1\n-\n  # note\n  b: 2\n", option=RT)
    assert doc.node[0].comment_after is None
    assert doc.node[0]["a"].comment_after is None


SERVICE = b"""\
app:
  env:
    - A=1
    # - B=2
  restart: always
  ports:
    - 1
"""


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda doc: doc["app"].__setitem__("env", ["Q=1"]),
            b"app:\n  env:\n    - Q=1\n    # - B=2\n  restart: always\n  ports:\n    - 1\n",
            id="replaced-by-a-list",
        ),
        pytest.param(
            lambda doc: doc["app"].__setitem__("env", 7),
            b"app:\n  env: 7\n  # - B=2\n  restart: always\n  ports:\n    - 1\n",
            id="replaced-by-a-scalar",
        ),
        pytest.param(
            lambda doc: doc["app"].__delitem__("env"),
            b"app:\n  restart: always\n  ports:\n    - 1\n",
            id="deleted",
        ),
        pytest.param(
            lambda doc: doc["app"].__delitem__("restart"),
            b"app:\n  env:\n    - A=1\n    # - B=2\n  ports:\n    - 1\n",
            id="next-entry-deleted",
        ),
        pytest.param(
            lambda doc: doc["app"]["env"].append("C=3"),
            b"app:\n  env:\n    - A=1\n    - C=3\n    # - B=2\n  restart: always\n  ports:\n    - 1\n",
            id="item-added",
        ),
        pytest.param(
            lambda doc: doc["app"].insert("zz", 1, before="restart"),
            b"app:\n  env:\n    - A=1\n    # - B=2\n  zz: 1\n  restart: always\n  ports:\n    - 1\n",
            id="entry-added-below",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["app"]["restart"], "comment_before", "new"),
            b"app:\n  env:\n    - A=1\n    # - B=2\n  # new\n  restart: always\n  ports:\n    - 1\n",
            id="comment-above-the-next-entry",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["app"]["env"], "comment_after", "new"),
            b"app:\n  env:\n    - A=1\n    # new\n  restart: always\n  ports:\n    - 1\n",
            id="set",
        ),
    ],
)
def test_edits_around_a_comment_that_ends_a_block(edit, expected: bytes) -> None:
    """The comment that ends a block stays with it through edits, in both ways of writing."""
    doc = yamlrocks.loads(SERVICE, option=RT)
    edit(doc)
    assert reemit.emit_both_ways(doc) == expected


def test_a_replaced_value_keeps_its_tag_below_the_introducer() -> None:
    """A new value keeps the tag of the old one on the line it was written."""
    doc = yamlrocks.loads(b"a: # n\n  !t 1\n", option=RT)
    doc["a"] = 2
    assert reemit.emit_both_ways(doc) == b"a: # n\n  !t 2\n"


def test_a_comment_below_a_replaced_scalar_stays_with_the_next_entry() -> None:
    """A block that replaces a scalar does not take the comment below it."""
    doc = yamlrocks.loads(b"a: 1\n  # note\nb: 2\n", option=RT)
    doc["a"] = {"x": 3}
    doc.insert("z", 1, before="b")

    output = doc.to_yaml()
    assert output == b"a:\n  x: 3\nz: 1\n  # note\nb: 2\n"
    assert yamlrocks.loads(output, option=RT).node["b"].comment_before == "note"


def test_the_comment_that_ends_a_block_goes_with_its_anchored_key() -> None:
    """An anchor in front of the key does not hide the comment that ends its value."""
    doc = yamlrocks.loads(b"&anchor a:\n  b: 1\n  # foot\nc: 2\n", option=RT)
    del doc["a"]
    assert reemit.emit_both_ways(doc) == b"c: 2\n"


def test_setting_the_comment_that_ends_a_block_leaves_the_one_further_in() -> None:
    """Two blocks ending in the same words each keep their own comment."""
    doc = yamlrocks.loads(
        b"a:\n  b:\n    x: 1\n    # foot\n  # foot\nc: 2\n", option=RT
    )
    doc.node["a"].comment_after = "new"
    assert reemit.emit_both_ways(doc) == (
        b"a:\n  b:\n    x: 1\n    # foot\n  # new\nc: 2\n"
    )


def test_replacing_a_block_takes_the_comments_that_end_what_is_in_it() -> None:
    """A comment that ended a block inside the old value goes with the old value."""
    doc = yamlrocks.loads(b"a:\n  b:\n    x: 1\n    # inner\nz: 2\n", option=RT)
    doc["a"] = {"q": 1}
    assert reemit.emit_both_ways(doc) == b"a:\n  q: 1\nz: 2\n"


def test_a_scalar_below_comment_lines_keeps_the_comment_that_ended_the_block() -> None:
    """A scalar that replaces a block below comment lines keeps what ended it."""
    doc = yamlrocks.loads(b"a:\n  # head\n  b: 1\n  # foot\nc: 2\n", option=RT)
    doc["a"] = 7
    assert reemit.emit_both_ways(doc) == b"a:\n  # head\n  7\n# foot\nc: 2\n"


def test_an_emptied_value_below_comment_lines_keeps_the_comment_that_ended_it() -> None:
    """An empty value that replaces a block below comment lines keeps what ended it."""
    doc = yamlrocks.loads(b"a:\n  # head\n  b: 1\n  # foot\nc: 2\n", option=RT)
    doc["a"] = None
    assert reemit.emit_both_ways(doc) == b"a:\n  # head\n# foot\nc: 2\n"


@pytest.mark.parametrize(
    ("source", "delete", "expected", "owner"),
    [
        (
            b"a:\n  x: 1\nb: 2\n  # note\nc: 3\n",
            lambda doc: doc.__delitem__("b"),
            b"a:\n  x: 1\n# note\nc: 3\n",
            "c",
        ),
        (
            b"- - 1\n- 2\n  # note\n- 3\n",
            lambda doc: doc.pop(1),
            b"- - 1\n# note\n- 3\n",
            1,
        ),
    ],
    ids=["mapping", "sequence"],
)
def test_a_delete_keeps_an_indented_comment_with_the_entry_below_it(
    source: bytes, delete, expected: bytes, owner: str | int
) -> None:
    """A comment above an entry is not left to end the block above a deleted one."""
    doc = yamlrocks.loads(source, option=RT)
    delete(doc)

    output = reemit.emit_both_ways(doc)
    assert output == expected
    assert yamlrocks.loads(output, option=RT).node[owner].comment_before == "note"


def test_a_comment_below_a_list_at_its_keys_column_stays_with_the_next_entry() -> None:
    """A list written at its key's column does not take the comment below it."""
    doc = yamlrocks.loads(b"a:\n- 1\n  # note\nb: 2\n", option=RT)
    assert doc.node["a"].comment_after is None
    assert doc.node["b"].comment_before == "note"

    rebuilt = yamlrocks.loads(reemit.emit_from_tree(doc), option=RT)
    assert rebuilt.node["b"].comment_before == "note"


def test_a_comment_below_a_question_mark_is_inside_that_entry() -> None:
    """A comment between a `?` and its key does not end the block above them."""
    doc = yamlrocks.loads(b"a:\n  b: 1\n?\n  # note\n  c\n: 2\n", option=RT)
    assert doc.node["a"].comment_after is None

    del doc["a"]
    assert b"# note" in doc.to_yaml()


def test_a_comment_above_a_question_mark_ends_the_block_above_it() -> None:
    """A comment indented into a block still ends it in front of a `?` entry."""
    doc = yamlrocks.loads(b"a:\n  b: 1\n  # foot\n?\n  c\n: 2\n", option=RT)
    assert doc.node["a"].comment_after == "foot"


def test_a_new_comment_that_ends_a_block_goes_below_the_one_further_in() -> None:
    """A block given a closing comment keeps the one that ends its last entry above it."""
    doc = yamlrocks.loads(b"a:\n  b:\n    x: 1\n    # inner\nz: 2\n", option=RT)
    doc.node["a"].comment_after = "outer"

    output = reemit.emit_both_ways(doc)
    assert output == b"a:\n  b:\n    x: 1\n    # inner\n  # outer\nz: 2\n"
    assert yamlrocks.loads(output, option=RT).node["a"]["b"].comment_after == "inner"


@pytest.mark.parametrize("value", [1, {"q": 1}], ids=["scalar", "block"])
def test_deleting_a_replaced_block_takes_the_comments_further_in(value: object) -> None:
    """A comment that ended a block inside a replaced value goes when that value does."""
    doc = yamlrocks.loads(b"a:\n  b:\n    x: 1\n    # inner\nc: 2\n", option=RT)
    doc["a"] = value
    del doc["a"]
    assert reemit.emit_both_ways(doc) == b"c: 2\n"


def test_a_pair_added_below_a_list_at_its_keys_column_leaves_the_comment() -> None:
    """A pair added above a commented entry goes above that entry's comment."""
    doc = yamlrocks.loads(b"a:\n- 1\n  # note\nb: 2\n", option=RT)
    doc.insert("z", 1, before="b")

    output = doc.to_yaml()
    assert output == b"a:\n- 1\nz: 1\n  # note\nb: 2\n"
    assert yamlrocks.loads(output, option=RT).node["b"].comment_before == "note"


def test_a_new_comment_that_ends_a_block_goes_below_a_spaced_one_further_in() -> None:
    """A comment below a blank line still ends the block it is indented into."""
    doc = yamlrocks.loads(b"a:\n  b:\n    x: 1\n\n    # note\nc: 2\n", option=RT)
    doc.node["a"].comment_after = "outer"

    output = reemit.emit_both_ways(doc)
    assert output == b"a:\n  b:\n    x: 1\n\n    # note\n  # outer\nc: 2\n"

    reloaded = yamlrocks.loads(output, option=RT)
    assert reloaded.node["a"].comment_after == "outer"
    assert reloaded.node["a"]["b"].comment_after == "note"


# Comment lines in a column that is not the one of their entry.
SHIFTED = {
    "deeper-below-a-value": b"a: {}\n  # c1\n  # c2\nb: 1\n",
    "deeper-in-a-block": b"k:\n  a: {}\n    # c1\n  b: 1\n",
    "deeper-at-the-end-of-a-block": b"k:\n  a: {}\n    # c1\nz: 1\n",
    "deeper-at-the-end-of-the-file": b"k:\n  a: 1\n      # c1\n",
    "deeper-above-a-blank-line": b"k:\n  a: 1\n    # c1\n\n",
    "deeper-below-a-key": b"k:\n      # c1\n  a: 1\n",
    "deeper-below-a-key-of-a-scalar": b"k:\n      # c1\n  v\n",
    "deeper-below-a-commented-key": b"k: # c1\n    # c2\n  a: 1\n",
    "deeper-below-a-dash": b"-\n      # c1\n  a: 1\n",
    "deeper-above-an-anchor-line": b"k:\n    # c1\n  &x\n  a: 1\n",
    "deeper-in-a-list": b"- a\n    # c1\n- b\n",
    "deeper-in-a-list-at-its-keys-column": b"k:\n- a\n  # c1\n- b\n",
    "deeper-below-a-list-at-its-keys-column": b"k:\n- a\n  # c1\nz: 1\n",
    "deeper-in-a-nested-list": b"- - a\n    # c1\n  - b\n   # c2\n- c\n",
    "first-column-below-a-key": b"k:\n# c1\n  a: 1\n  b: 2\n",
    "first-column-between-entries": b"k:\n  a: 1\n# c1\n  b: 2\n",
    "first-column-between-items": b"k:\n  - a\n# c1\n  - b\n",
    "first-column-below-a-block": b"k:\n  j:\n    a: 1\n# c1\n  l: 2\n",
    "first-column-below-blank-lines": b"k:\n\n# c1\n\n# c2\n  a: 1\n",
    "shallower-in-an-item": b"k:\n  - a: 1\n  # c1\n    b: 2\n",
    "one-column-off": b"k:\n  a: 1\n # c1\n  b: 2\n",
    "every-line-its-own": b"k:\n  a: 1\n# c1\n    # c2\n  # c3\n  b: 2\n",
    "above-the-document": b"  # c1\na: 1\n",
    "below-the-document": b"a: 1\n  # c1\n",
    "below-a-scalar-document": b"v\n  # c1\n",
    "in-every-document": b"---\n  # c1\na: 1\n---\n  # c2\nb: 1\n   # c3\n",
    "between-a-key-and-its-colon": b"? a\n    # c1\n: 1\n",
    "below-a-folded-plain-scalar": b"k:\n  a: x\n    y\n      # c1\n  b: 1\n",
    "below-a-folded-quoted-scalar": b'k:\n  a: "x\n    y"\n      # c1\n  b: 1\n',
    "left-of-a-block-scalar": b"k:\n  a: |\n    t\n # c1\n  b: 2\n",
    "first-column-below-a-block-scalar": b"k:\n  a: |+\n    t\n\n# c1\n  b: 2\n",
    "deeper-below-a-shallower-one-below-a-block-scalar": (
        b"k:\n  a: |\n    t\n # c1\n      # c2\n  b: 2\n"
    ),
    "deeper-than-the-next-entry-but-not-the-block-scalar": (
        b"k:\n  a:\n    b: |\n      t\n   # c1\n  c: 2\n"
    ),
}


@pytest.mark.parametrize(
    "line_break", [b"\n", b"\r\n", b"\r"], ids=["lf", "crlf", "cr"]
)
@pytest.mark.parametrize("source", SHIFTED.values(), ids=SHIFTED)
def test_a_rebuild_keeps_the_column_of_a_comment(
    source: bytes, line_break: bytes
) -> None:
    """A comment line stays in the column it was written in."""
    source = source.replace(b"\n", line_break)
    doc = yamlrocks.loads(source, option=RT)
    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"k:\n    a: 1\n        # c1\n    b: 2\n",
            b"a: 1\n    # c1\nb: 2\n",
            id="further-in",
        ),
        pytest.param(
            b"k:\n    a: 1\n    # c1\n    b: 2\n",
            b"a: 1\n# c1\nb: 2\n",
            id="in-line",
        ),
        pytest.param(
            b"k:\n    a: 1\n# c1\n    b: 2\n",
            b"a: 1\n# c1\nb: 2\n",
            id="never-left-of-the-first-column",
        ),
        pytest.param(
            b"k:\n  a: 1\n\t# c1\n  b: 2\n",
            b"a: 1\n# c1\nb: 2\n",
            id="behind-a-tab",
        ),
    ],
)
def test_a_comment_moves_along_with_its_entry(source: bytes, expected: bytes) -> None:
    """Text that moves an entry keeps the distance of the comments around it."""
    doc = yamlrocks.loads(source, option=RT)
    assert doc["k"].to_yaml() == expected
    assert yamlrocks.loads(expected) == yamlrocks.loads(source)["k"]


def test_a_comment_behind_a_tab_goes_in_line_with_its_entry() -> None:
    """A tab is no indentation, so a rebuild writes the comment with spaces."""
    doc = yamlrocks.loads(b"k:\n  a: 1\n\t# c1\n  b: 2\n", option=RT)
    assert reemit.emit_from_tree(doc) == b"k:\n  a: 1\n  # c1\n  b: 2\n"


def test_a_comment_stays_out_of_a_block_that_moved_below_it() -> None:
    """A comment left of the block above it stays out of one that is less far in."""
    source = b"f:\n  g: 1\nk:\n    a: 1\n  # c1\nz: 2\n"
    doc = yamlrocks.loads(source, option=RT)
    assert reemit.emit_from_tree(doc) == source

    # The new mapping goes two columns in, as the first one of the document.
    doc["k"] = {"a": 3}
    expected = b"f:\n  g: 1\nk:\n  a: 3\n# c1\nz: 2\n"
    assert reemit.emit_from_tree(doc) == expected


@pytest.mark.parametrize("chomping", ["", "-", "+"])
@pytest.mark.parametrize("column", range(7))
@pytest.mark.parametrize(
    "above", [b"", b"\n", b"# x\n"], ids=["none", "blank", "comment"]
)
def test_a_comment_near_a_block_scalar_never_becomes_its_text(
    above: bytes, column: int, chomping: str
) -> None:
    """Whatever column a line below a block scalar is in, the text stays the same."""
    for style in "|>":
        header = f"  a: {style}{chomping}\n".encode()
        line = b" " * column + b"# c1\n"
        source = b"k:\n" + header + b"    t\n" + above + line + b"  b: 2\n"

        doc = yamlrocks.loads(source, option=RT)
        output = reemit.emit_from_tree(doc)
        assert reemit.data_of(output) == reemit.data_of(source)
        assert output.count(b"# c1") == 1


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"a: 1\n    # c1\n# c2\nb: 2\n",
            lambda doc: doc.__setitem__("a", 3),
            b"a: 3\n    # c1\n# c2\nb: 2\n",
            id="replace-the-value-above",
        ),
        pytest.param(
            b"k:\n  a: 1\n    # c1\n# c2\n  b: 2\n",
            lambda doc: doc["k"].__setitem__("b", 3),
            b"k:\n  a: 1\n    # c1\n# c2\n  b: 3\n",
            id="replace-the-value-below",
        ),
        pytest.param(
            b"a: 1\n    # c1\n  # c2\nb: 2\n",
            lambda doc: doc.__setitem__("a", "x\ny\n"),
            b"a: |\n  x\n  y\n# c1\n# c2\nb: 2\n",
            id="block-scalar-above",
        ),
        pytest.param(
            b"a: 1\n    # c1\n# c2\n    # c3\nb: 2\n",
            lambda doc: doc.__setitem__("a", "x\ny\n"),
            b"a: |\n  x\n  y\n# c1\n# c2\n    # c3\nb: 2\n",
            id="block-scalar-above-mixed-columns",
        ),
        pytest.param(
            b"- 1\n    # c1\n- 2\n",
            lambda doc: doc.__setitem__(0, "x\ny\n"),
            b"- |\n  x\n  y\n# c1\n- 2\n",
            id="block-scalar-item-above",
        ),
        pytest.param(
            b"k:\n  a: 1\n    # c1\nz: 2\n",
            lambda doc: doc["k"].__setitem__("a", "x\ny\n"),
            b"k:\n  a: |\n    x\n    y\n  # c1\nz: 2\n",
            id="block-scalar-above-the-end-of-a-block",
        ),
        pytest.param(
            b"a: 1\n    # c1\nb: 2\n",
            lambda doc: doc.__setitem__("a", {"n": 1}),
            b"a:\n  n: 1\n# c1\nb: 2\n",
            id="mapping-above",
        ),
        pytest.param(
            b"a: 1\n    # c1\nb: 2\n",
            lambda doc: doc.__setitem__("a", [1]),
            b"a:\n- 1\n# c1\nb: 2\n",
            id="list-above",
        ),
        pytest.param(
            b"k:\n  a: 1\n   # c1\nz: 2\n",
            lambda doc: doc.__setitem__("k", {"n": 1}),
            b"k:\n  n: 1\n   # c1\nz: 2\n",
            id="another-block-in-the-place-of-the-one-it-ends",
        ),
        pytest.param(
            b"k:\n  a: 1\n   # c1\nz: 2\n",
            lambda doc: doc.__setitem__("k", {"n": "x\ny\n"}),
            b"k:\n  n: |\n    x\n    y\n  # c1\nz: 2\n",
            id="another-block-that-ends-in-a-block-scalar",
        ),
        pytest.param(
            b"a: 1\nb: 2\n    # c1\nc: 3\n",
            lambda doc: doc.__delitem__("b"),
            b"a: 1\n    # c1\nc: 3\n",
            id="delete-above",
        ),
        pytest.param(
            b"a: |\n  x\nb: 2\n    # c1\nc: 3\n",
            lambda doc: doc.__delitem__("b"),
            b"a: |\n  x\n# c1\nc: 3\n",
            id="delete-between-a-block-scalar-and-a-comment",
        ),
        pytest.param(
            b"a:\n  x: 1\nb: 2\n    # c1\nc: 3\n",
            lambda doc: doc.__delitem__("b"),
            b"a:\n  x: 1\n# c1\nc: 3\n",
            id="delete-between-a-block-and-a-comment",
        ),
        pytest.param(
            b"a: 1\n    # c1\nb: 2\n",
            lambda doc: doc.__delitem__("b"),
            b"a: 1\n",
            id="delete-below",
        ),
        pytest.param(
            b"k:\n  a: 1\n    # c1\nz: 2\n",
            lambda doc: doc["k"].__setitem__("b", 3),
            b"k:\n  a: 1\n  b: 3\n    # c1\nz: 2\n",
            id="add-above-the-end-of-a-block",
        ),
        pytest.param(
            b"k:\n  a: 1\n    # c1\nz: 2\n",
            lambda doc: doc["k"].__setitem__("b", "x\ny\n"),
            b"k:\n  a: 1\n  b: |\n    x\n    y\n  # c1\nz: 2\n",
            id="add-a-block-scalar-above-the-end-of-a-block",
        ),
        pytest.param(
            b"k:\n- 1\n  # c1\n- 2\n",
            lambda doc: doc["k"].insert(1, "x\ny\n"),
            b"k:\n- 1\n- |\n  x\n  y\n# c1\n- 2\n",
            id="insert-a-block-scalar-item",
        ),
        pytest.param(
            b"a: 1\n    # c1\nb: 2\n",
            lambda doc: setattr(doc.node["b"], "comment_before", "new"),
            b"a: 1\n# new\nb: 2\n",
            id="set-a-comment",
        ),
        pytest.param(
            b"k:\n  a: 1\n    # c1\nz: 2\n",
            lambda doc: setattr(doc.node["k"], "comment_after", "new"),
            b"k:\n  a: 1\n  # new\nz: 2\n",
            id="set-a-closing-comment",
        ),
        pytest.param(
            b"a: 1\n    # c1\nb: 2\n",
            lambda doc: setattr(doc.node["b"], "comment_before", None),
            b"a: 1\nb: 2\n",
            id="clear-a-comment",
        ),
        pytest.param(
            b"k:\n  a: 1\n    # c1\nz: 2\n",
            lambda doc: setattr(doc.node["k"], "comment_after", None),
            b"k:\n  a: 1\nz: 2\n",
            id="clear-a-closing-comment",
        ),
    ],
)
@pytest.mark.parametrize("line_break", [b"\n", b"\r\n"], ids=["lf", "crlf"])
def test_an_edit_and_the_columns_of_comments(
    source: bytes, edit: Callable[[Any], None], expected: bytes, line_break: bytes
) -> None:
    """Comments keep their columns next to an edit, unless that would hand them to what is above."""
    doc = yamlrocks.loads(source.replace(b"\n", line_break), option=RT)

    edit(doc)

    output = reemit.emit_both_ways(doc)
    assert output == expected.replace(b"\n", line_break)
    assert yamlrocks.loads(output) == doc.to_dict()


def test_comments_set_back_get_their_columns_back() -> None:
    """Setting changed comment lines back to their loaded text restores their columns."""
    source = b"k:\n  a: 1\n# c1\n      # c2\n  b: 2\n    # c3\nz: 1\n"
    doc = yamlrocks.loads(source, option=RT)
    above, block = doc.node["k"]["b"], doc.node["k"]

    above.comment_before = "new"
    block.comment_after = None
    assert reemit.emit_from_tree(doc) == b"k:\n  a: 1\n  # new\n  b: 2\nz: 1\n"

    above.comment_before = "c1\nc2"
    block.comment_after = "c3"
    assert reemit.emit_both_ways(doc) == source


def test_a_new_value_can_part_a_comment_from_its_column() -> None:
    """Where a value of another kind takes a list's place, only the rebuild moves the comment along."""
    doc = yamlrocks.loads(b"k:\n  # c1\n- 1\n", option=RT)

    doc["k"] = 2

    assert doc.to_yaml() == b"k:\n  # c1\n  2\n"
    assert reemit.emit_from_tree(doc) == b"k:\n    # c1\n  2\n"


def test_includes_keep_the_columns_of_comments(tmp_path: pathlib.Path) -> None:
    """The comments around a directive and those in the file it reads keep their columns."""
    child = b"  # c1\nk:\n    # c2\n  a: 1\n# c3\n  b: 2\n   # c4\n"
    (tmp_path / "x.yaml").write_bytes(child)
    source = b"a:\n    # c5\n  !include x.yaml\n  # c6\nl:\n  - !include x.yaml\n    # c7\n  - 1\n"
    doc = yamlrocks.loads(
        source, option=RT | yamlrocks.OPT_INCLUDES, include_dir=str(tmp_path)
    )

    assert reemit.emit_from_tree(doc) == source
    assert list(reemit.emit_includes_from_tree(doc).values()) == [child]


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"k:\n  ? a\n  # c\n  :\n    v\n",
            b"k:\n  ? a\n  # c\n  : v\n",
            id="in-line-with-the-colon",
        ),
        pytest.param(
            b"k:\n  ? a\n    # c\n  :\n    v\n",
            b"k:\n  ? a\n    # c\n  : v\n",
            id="deeper-than-the-colon",
        ),
        pytest.param(b"? a\n# c\n:\n  v\n", b"? a\n# c\n: v\n", id="at-the-root"),
    ],
)
def test_a_comment_above_a_colon_of_its_own_line_keeps_its_column(
    source: bytes, expected: bytes
) -> None:
    """A comment above the `:` of a `? key` pair is counted from that `:`, not from the value below it."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == expected


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"k:\n  ? a\n    # c\n  :\n    b: 1\n",
            b"k:\n  ? a\n  :\n    # c\n    b: 1\n",
            id="mapping-in-line-with-its-keys",
        ),
        pytest.param(
            b"k:\n  ? a\n  # c\n  :\n    b: 1\n",
            b"k:\n  ? a\n  :\n  # c\n    b: 1\n",
            id="mapping-in-line-with-the-colon",
        ),
        pytest.param(
            b"k:\n  ? a\n    # c\n  :\n    - 1\n",
            b"k:\n  ? a\n  :\n    # c\n    - 1\n",
            id="list-in-line-with-its-items",
        ),
        pytest.param(
            b"k:\n  ? a\n  # c\n  :\n    - 1\n",
            b"k:\n  ? a\n  :\n  # c\n    - 1\n",
            id="list-in-line-with-the-colon",
        ),
        pytest.param(
            b"k:\n  ? a\n    # c\n  : b: 1\n",
            b"k:\n  ? a\n  :\n    # c\n    b: 1\n",
            id="mapping-on-the-line-of-the-colon",
        ),
    ],
)
def test_a_comment_above_a_colon_with_a_block_collection_keeps_its_column(
    source: bytes, expected: bytes
) -> None:
    """A comment above the `:` of a `? key` pair is written below it for a block collection, at its own column."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == expected


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"k:\n  ?\n  # c\n    a\n  : v\n",
            b"k:\n  # c\n  ? a\n  : v\n",
            id="scalar-in-line-with-the-question-mark",
        ),
        pytest.param(
            b"k:\n  ?\n    # c\n    a\n  : v\n",
            b"k:\n    # c\n  ? a\n  : v\n",
            id="scalar-in-line-with-the-key",
        ),
        pytest.param(
            b"k:\n  ?\n    # c\n    - a\n  : v\n",
            b"k:\n    # c\n  ?\n    - a\n  : v\n",
            id="list-in-line-with-its-items",
        ),
    ],
)
def test_a_comment_below_a_question_mark_of_its_own_line_keeps_its_column(
    source: bytes, expected: bytes
) -> None:
    """A comment between a `?` and its key is written above the `?`, at its own column."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == expected


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"?\n  # c\n:\n  b: 1\n",
            b"?\n:\n  # c\n  b: 1\n",
            id="mapping-in-line-with-its-keys",
        ),
        pytest.param(
            b"?\n# c\n:\n  b: 1\n",
            b"?\n:\n# c\n  b: 1\n",
            id="mapping-in-line-with-the-colon",
        ),
        pytest.param(
            b"k:\n  ?\n    # c\n  :\n    - 1\n",
            b"k:\n  ?\n  :\n    # c\n    - 1\n",
            id="list-in-line-with-its-items",
        ),
        pytest.param(b"?\n  # c\n: v\n", b"?\n  # c\n: v\n", id="scalar"),
    ],
)
def test_a_comment_below_an_empty_explicit_key_keeps_its_column(
    source: bytes, expected: bytes
) -> None:
    """A comment below a `?` without a key belongs to the value, and is counted as one above its `:`."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == expected


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"k:\n  ? a\n  :\n  # c\n    v\n",
            b"k:\n  ? a\n  # c\n  : v\n",
            id="below-the-colon-in-line-with-it",
        ),
        pytest.param(
            b"k:\n  ? a\n  :\n    # c\n    v\n",
            b"k:\n  ? a\n    # c\n  : v\n",
            id="below-the-colon-in-line-with-the-value",
        ),
        pytest.param(
            b"k:\n  x: 1\n  # c\n  ?\n    - a\n  : v\n",
            b"k:\n  x: 1\n  # c\n  ?\n    - a\n  : v\n",
            id="above-the-question-mark-of-a-list-key",
        ),
        pytest.param(
            b"- ?\n  # c\n    a\n  : v\n",
            b"-\n  # c\n  ? a\n  : v\n",
            id="below-a-question-mark-behind-a-dash",
        ),
        pytest.param(
            b"? ?\n  # c\n    a\n  : v\n: z\n",
            b"?\n  # c\n  ? a\n  : v\n: z\n",
            id="below-a-question-mark-behind-a-question-mark",
        ),
        pytest.param(
            b"? outer\n: ?\n  # c\n    a\n  : v\n",
            b"? outer\n:\n  # c\n  ? a\n  : v\n",
            id="below-a-question-mark-behind-a-colon",
        ),
        pytest.param(
            b"- : ?\n    # c\n      a\n    : v\n",
            b"- :\n    # c\n    ? a\n    : v\n",
            id="below-a-question-mark-behind-a-colon-without-a-key",
        ),
        pytest.param(
            b"- ? # n\n  # c\n    a\n  : v\n",
            b"-\n  # n\n  # c\n  ? a\n  : v\n",
            id="below-a-question-mark-with-a-comment-behind-a-dash",
        ),
        pytest.param(
            b"k:\n  ? a\n  : &y # n\n    # c\n    v\n",
            b"k:\n  ? a\n  # n\n    # c\n  : &y v\n",
            id="below-a-colon-with-an-anchor-and-a-comment",
        ),
    ],
)
def test_a_comment_at_a_marker_of_its_own_line_keeps_its_column(
    source: bytes, expected: bytes
) -> None:
    """A comment at a `?` or `:` on a line of its own is counted from that marker."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == expected


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"k:\n  ? &x\n  # c\n    a\n  : v\n",
            b"k:\n  # c\n  ? &x a\n  : v\n",
            id="below-a-question-mark-with-an-anchor",
        ),
        pytest.param(
            b"k:\n  ? a\n  : !!str\n  # c\n    v\n",
            b"k:\n  ? a\n  # c\n  : !!str v\n",
            id="below-a-colon-with-a-tag",
        ),
        pytest.param(
            b"k:\n  ?\n    &x\n  # c\n    a\n  : v\n",
            b"k:\n  # c\n  ? &x a\n  : v\n",
            id="below-an-anchor-on-the-line-below-a-question-mark",
        ),
        pytest.param(
            b"k:\n  ? a\n  :\n    !!str\n  # c\n    v\n",
            b"k:\n  ? a\n  # c\n  : !!str v\n",
            id="below-a-tag-on-the-line-below-a-colon",
        ),
        pytest.param(
            b"k:\n  ? a\n  : !!str &y\n    # c\n    v\n",
            b"k:\n  ? a\n    # c\n  : !!str &y v\n",
            id="below-a-colon-with-a-tag-and-an-anchor",
        ),
    ],
)
def test_a_comment_at_a_marker_with_properties_keeps_its_column(
    source: bytes, expected: bytes
) -> None:
    """A comment below a `?` or `:` with only an anchor or a tag behind it is counted from that marker."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == expected


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(
            b"k:\n  a: |\n    ?\n  # c\n  b: 1\n", id="question-mark-in-a-literal"
        ),
        pytest.param(
            b"k:\n  a:\n    ?&x\n  # c\n  b: 2\n",
            id="plain-scalar-like-a-question-mark",
        ),
        pytest.param(b"k:\n  ? |\n    :\n  # c\n  : v\n", id="colon-in-a-literal-key"),
        pytest.param(b"k:\n  ? :!x\n  # c\n  : v\n", id="plain-key-like-a-colon"),
    ],
)
def test_a_marker_in_the_text_of_a_scalar_is_no_marker(source: bytes) -> None:
    """A `?` or `:` in the text of a scalar above a comment does not change what the comment is counted from."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(
            b"a:\n  b:\n    - x\n  #c:\n    #- y\n  #d: 1\nz: 1\n",
            id="commented-out-entry-with-a-list",
        ),
        pytest.param(
            b"a:\n  - x\n  # - y\n    # k: 1\n  # - z\nb: 1\n",
            id="commented-out-item-with-a-key",
        ),
        pytest.param(
            b"a:\n  b: 1\n\n#c:\n  #d: 1\n  #e: 2\n",
            id="at-the-end-of-the-file",
        ),
        pytest.param(
            b"a:\n  b:\n    c: 1\n    # x\n  # y\n      # z\n# w\n    # v\nq: 1\n",
            id="in-and-out-over-three-levels",
        ),
        pytest.param(
            b"a:\n  b:\n    c: |\n      text\n  # y\n      # z\nq: 1\n",
            id="below-a-block-scalar",
        ),
        pytest.param(
            b"  a:\n  - x\n# outer\n  # continuation\n",
            id="left-of-an-indented-root",
        ),
    ],
)
def test_comments_below_an_outdented_one_keep_their_order(source: bytes) -> None:
    """A comment indented below a less indented one is written below it again."""
    doc = yamlrocks.loads(source, option=RT)

    output = reemit.emit_from_tree(doc)

    assert output == source
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == source


def test_a_comment_below_an_outdented_one_is_read_with_it() -> None:
    """Both lines are the `comment_after` of the collection the first one closes."""
    doc = yamlrocks.loads(b"a:\n  b:\n    - x\n  #c:\n    #- y\nz: 1\n", option=RT)

    assert doc.node["a"].comment_after == "c:\n- y"
    assert doc.node["a"]["b"].comment_after is None


def test_an_entry_added_above_such_comments_leaves_them_in_order() -> None:
    """An item appended to the list above lands above both comment lines."""
    doc = yamlrocks.loads(b"a:\n  b:\n    - x\n  #c:\n    #- y\nz: 1\n", option=RT)

    doc["a"]["b"].append("new")

    expected = b"a:\n  b:\n    - x\n    - new\n  #c:\n    #- y\nz: 1\n"
    assert reemit.emit_both_ways(doc) == expected


def test_a_comment_behind_a_tab_stays_left_of_an_indented_root() -> None:
    """Rebuilt and read again, the root still holds both comment lines."""
    source = b"  a:\n  - x\n\t# outer\n    # continuation\n"
    doc = yamlrocks.loads(source, option=RT)

    again = yamlrocks.loads(reemit.emit_from_tree(doc), option=RT)

    assert doc.node.comment_after == "outer\ncontinuation"
    assert again.node.comment_after == "outer\ncontinuation"
    assert again.node["a"].comment_after is None


def _comments_in(text: bytes) -> list[bytes]:
    """Every numbered comment of `text`, in no particular order."""
    return sorted(COMMENT.findall(text))


def _edit_both_ways(source: bytes, edit: Callable[[Any], Any]) -> tuple[bytes, bytes]:
    """`source` after `edit`, as written in place and as rebuilt from the tree."""
    doc = yamlrocks.loads(source, option=RT)

    edit(doc)

    in_place, rebuilt = doc.to_yaml(), reemit.emit_from_tree(doc)
    data = doc.to_dict()
    for output in (in_place, rebuilt):
        assert yamlrocks.loads(output) == data
        assert not re.search(r"c\d", repr(data))
    return in_place, rebuilt


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"-\n  &a # c1\n  v\n- 1\n",
            lambda doc: doc.__setitem__(0, None),
            b"# c1\n-\n  &a\n- 1\n",
            id="item-left-empty",
        ),
        pytest.param(
            b"- &a\n  !t # c1\n  v\n- 1\n",
            lambda doc: doc.__setitem__(0, None),
            b"# c1\n- &a\n  !t\n- 1\n",
            id="item-left-empty-with-a-tag-below",
        ),
        pytest.param(
            b"? k\n:\n  &a # c1\n  v\nz: 1\n",
            lambda doc: doc.__setitem__("k", None),
            b"? k\n# c1\n:\n  &a\nz: 1\n",
            id="explicit-key-left-empty",
        ),
        pytest.param(
            b"? k\n:\n  &a # c1\n  v\nz: 1\n",
            lambda doc: doc.__setitem__("k", 5),
            b"? k\n# c1\n: &a 5\nz: 1\n",
            id="explicit-key-given-a-number",
        ),
        pytest.param(
            b"? k\n:\n  &a # c1\n  v\nz: 1\n",
            lambda doc: doc.__setitem__("k", "a\nb\n"),
            b"? k\n# c1\n: &a |\n  a\n  b\nz: 1\n",
            id="explicit-key-given-text-over-lines",
        ),
        pytest.param(
            b"? k # c1\n: v\nz: 1\n",
            lambda doc: doc.__setitem__("k", [1, 2]),
            b"? k\n:\n# c1\n- 1\n- 2\nz: 1\n",
            id="comment-behind-the-key-goes-above-a-new-list",
        ),
        pytest.param(
            b"? k # c1\n: v\nz: 1\n",
            lambda doc: doc.__setitem__("k", {"n": 1}),
            b"? k\n:\n  # c1\n  n: 1\nz: 1\n",
            id="comment-behind-the-key-goes-above-a-new-mapping",
        ),
        pytest.param(
            b"k: [1,\n  # gone\n  2, 3,\n  4]\n",
            lambda doc: doc["k"].pop(1),
            b"k: [1,\n  3,\n  4]\n",
            id="comment-above-a-flow-item-goes-with-it",
        ),
        pytest.param(
            b"k: [1, 2,\n  3 # gone\n  ]\n",
            lambda doc: doc["k"].pop(2),
            b"k: [1, 2\n  ]\n",
            id="comment-behind-the-last-flow-item-goes-with-it",
        ),
    ],
)
def test_an_edit_keeps_every_comment_once(
    source: bytes, edit: Callable[[Any], Any], expected: bytes
) -> None:
    """A comment the new value has no room for moves, and is not lost or doubled."""
    in_place, rebuilt = _edit_both_ways(source, edit)

    assert in_place == rebuilt == expected
    assert _comments_in(in_place) == _comments_in(source)
    assert b"gone" not in in_place


def _copy(target: Any, source: Any) -> Callable[[Any], Any]:
    """An edit that writes the node at path `source` over the entry at `target`."""

    def edit(doc: Any) -> None:
        node = doc.node
        for step in source:
            node = node[step]
        container = doc
        for step in target[:-1]:
            container = container[step]
        container[target[-1]] = node

    return edit


@pytest.mark.parametrize(
    ("source", "edit", "expected", "copied"),
    [
        pytest.param(
            b"l:\n- # c1\n  v # c2\nf: [1, 2]\n",
            _copy(("f", 0), ("l", 0)),
            b"l:\n- # c1\n  # c2\n  v\nf: [\n    # c2\n    v,\n    2\n  ]\n",
            [b"c2"],
            id="into-a-flow-list",
        ),
        pytest.param(
            b"# c1\n? k # c2\n:\n? e\n: 1\n",
            _copy(("e",), ("k",)),
            b"# c1\n? k\n# c2\n:\n? e\n# c2\n:\n",
            [b"c2"],
            id="to-an-explicit-key",
        ),
        pytest.param(
            b"q:\n  - 1\n  # c1\nl:\n- 2\n# c2\n",
            _copy(("l",), ("q",)),
            b"q:\n  - 1\n  # c1\nl:\n  - 1\n  # c1\n  # c2\n",
            [b"c1"],
            id="over-a-list-with-a-comment-below",
        ),
        pytest.param(
            b"k: # c1\n  | # c2\n  t\nq:\n- # c3\n  2\n- 3\n",
            _copy(("q", 0), ("k",)),
            b"k: # c1\n  | # c2\n  t\nq:\n- # c3\n  | # c2\n  t\n- 3\n",
            [b"c2"],
            id="comment-behind-a-block-scalar-header",
        ),
    ],
)
def test_a_copy_brings_every_comment_once(
    source: bytes,
    edit: Callable[[Any], Any],
    expected: bytes,
    copied: list[bytes],
) -> None:
    """A copy adds its own comments to the ones in the file, each of them once."""
    in_place, rebuilt = _edit_both_ways(source, edit)

    assert in_place == rebuilt == expected
    assert _comments_in(in_place) == sorted(_comments_in(source) + copied)


@pytest.mark.parametrize(
    ("source", "deleted", "in_place", "rebuilt"),
    [
        pytest.param(
            b"k: [ # c1\n  1,\n  2\n  ]\nz: 1\n",
            [0],
            b"k: [ # c1\n  2\n  ]\nz: 1\n",
            b"k: [\n    # c1\n    2\n  ]\nz: 1\n",
            id="list",
        ),
        pytest.param(
            b"k: [ # c1\n  # c2\n  1, 2, 3]\nz: 1\n",
            [0, 0],
            b"k: [ # c1\n  # c2\n  3]\nz: 1\n",
            b"k: [\n    # c1\n    # c2\n    3\n  ]\nz: 1\n",
            id="list-twice",
        ),
        pytest.param(
            b"k: [ # c1\n  1,\n  # c2\n  2\n  ]\nz: 1\n",
            [0],
            b"k: [ # c1\n  # c2\n  2\n  ]\nz: 1\n",
            b"k: [\n    # c1\n    # c2\n    2\n  ]\nz: 1\n",
            id="above-the-comments-of-the-next-item",
        ),
        pytest.param(
            b"k: { # c1\n  a: 1,\n  b: 2\n  }\nz: 1\n",
            ["a"],
            b"k: {\n    # c1\n    b: 2\n  }\nz: 1\n",
            b"k: {\n    # c1\n    b: 2\n  }\nz: 1\n",
            id="mapping",
        ),
        pytest.param(
            b"k: {\n  # c1\n  a: 1, b: 2}\nz: 1\n",
            ["a"],
            b"k: {\n    # c1\n    b: 2\n  }\nz: 1\n",
            b"k: {\n    # c1\n    b: 2\n  }\nz: 1\n",
            id="mapping-on-one-line",
        ),
    ],
)
def test_the_comments_that_open_a_flow_collection_stay_with_it(
    source: bytes, deleted: list[Any], in_place: bytes, rebuilt: bytes
) -> None:
    """Deleting the first entry leaves the comments above it to the next one."""

    def edit(doc: Any) -> None:
        for key in deleted:
            del doc["k"][key]

    assert _edit_both_ways(source, edit) == (in_place, rebuilt)


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda items: (
                items.append(8),
                items.append(9),
                items.pop(0),
                items.pop(0),
            ),
            [8, 9],
            id="two-added-behind-it",
        ),
        pytest.param(
            lambda items: (items.insert(1, 9), items.pop(0)),
            [9, 2],
            id="one-added-behind-it",
        ),
        pytest.param(
            lambda items: (items.insert(1, 9), items.pop(0), items.pop(1)),
            [9],
            id="one-added-behind-it-and-the-next-deleted",
        ),
        pytest.param(
            lambda items: (items.insert(0, 9), items.pop(1)),
            [9, 2],
            id="one-added-in-front-of-it",
        ),
    ],
)
def test_the_comments_that_open_a_flow_list_go_to_an_added_item(
    edit: Callable[[Any], Any], expected: list[int]
) -> None:
    """An item an edit added takes the opening comments over when it is first."""
    in_place, rebuilt = _edit_both_ways(
        b"k: [ # c1\n  1,\n  2\n  ]\nz: 1\n", lambda doc: edit(doc["k"])
    )

    items = [b"%d" % item for item in expected]
    assert in_place == b"k: [ # c1\n  " + b",\n  ".join(items) + b"\n  ]\nz: 1\n"
    assert (
        rebuilt == b"k: [\n    # c1\n    " + b",\n    ".join(items) + b"\n  ]\nz: 1\n"
    )


@pytest.mark.parametrize(
    ("source", "data", "expected"),
    [
        pytest.param(
            b"k: [ # c1\n  !include child.yaml, 2]\n",
            {"k": ["v", 2]},
            b"k: [\n    # c1\n    2\n  ]\n",
            id="deleted",
        ),
        pytest.param(
            b"k: [ # c1\n  1, !include child.yaml]\n",
            {"k": [1, "v"]},
            b"k: [\n    # c1\n    !include child.yaml\n  ]\n",
            id="next",
        ),
    ],
)
def test_the_comments_that_open_a_flow_list_stay_around_an_include(
    tmp_path: pathlib.Path, source: bytes, data: dict[str, Any], expected: bytes
) -> None:
    """An included item hands over and takes the comments of the file it is in."""
    (tmp_path / "child.yaml").write_bytes(b"# c9\nv\n")
    doc = yamlrocks.loads(
        source,
        option=RT | yamlrocks.OPT_INCLUDES,
        root_path=tmp_path / "root.yaml",
        include_dir=tmp_path,
    )
    assert doc.to_dict() == data

    del doc["k"][0]

    assert doc.to_yaml() == reemit.emit_from_tree(doc) == expected


def test_a_comment_set_on_an_included_first_flow_item_goes_with_it(
    tmp_path: pathlib.Path,
) -> None:
    """A comment an edit set above an include is that item's, and no opening one."""
    (tmp_path / "child.yaml").write_bytes(b"# c9\nv\n")
    doc = yamlrocks.loads(
        b"k: [ # c1\n  !include child.yaml, 2]\n",
        option=RT | yamlrocks.OPT_INCLUDES,
        root_path=tmp_path / "root.yaml",
        include_dir=tmp_path,
    )

    doc.node["k"][0].comment_before = "mine"
    del doc["k"][0]

    assert doc.node["k"][0].comment_before is None
    assert doc.to_yaml() == reemit.emit_from_tree(doc) == b"k: [\n  2]\n"


def test_a_new_first_flow_item_goes_below_the_comments_that_open_its_list() -> None:
    """A new first item takes the opening comments over, in place and rebuilt."""
    in_place, rebuilt = _edit_both_ways(
        b"k: [ # c1\n  # c2\n  1,\n  2\n  ]\nz: 1\n", lambda doc: doc["k"].insert(0, 9)
    )

    assert in_place == b"k: [ # c1\n  # c2\n  9,\n  1,\n  2\n  ]\nz: 1\n"
    assert rebuilt == b"k: [\n    # c1\n    # c2\n    9,\n    1,\n    2\n  ]\nz: 1\n"


def test_a_deleted_flow_item_behind_a_new_first_one_takes_its_comment_along() -> None:
    """Only the first item's comments open the list, whatever was added in front."""

    def edit(doc: Any) -> None:
        doc["k"].insert(0, 9)
        doc["k"].pop(1)
        doc["k"].pop(1)

    in_place, rebuilt = _edit_both_ways(
        b"k: [ # c1\n  1,\n  # c2\n  2, 3]\nz: 1\n", edit
    )

    assert in_place == rebuilt == b"k: [\n    # c1\n    9,\n    3\n  ]\nz: 1\n"


_COPY_INTO_FLOW = b"k: [ # open\n  1,\n  2\n  ]\ns:\n  # c\n  - x\n  - y\n"


def test_a_copied_first_flow_item_takes_its_own_comment_along() -> None:
    """A copy put first and deleted again leaves the list as it was."""

    def edit(doc: Any) -> None:
        doc["k"].insert(0, doc.node["s"][0])
        doc["k"].pop(0)

    in_place, rebuilt = _edit_both_ways(_COPY_INTO_FLOW, edit)

    assert in_place == _COPY_INTO_FLOW
    assert rebuilt == b"k: [\n    # open\n    1,\n    2\n  ]\ns:\n  # c\n  - x\n  - y\n"


def test_a_copied_flow_item_that_moves_up_keeps_its_own_comment() -> None:
    """A copy that becomes the first item brings its comment, and loses it again."""

    def edit(doc: Any) -> None:
        doc["k"].insert(1, doc.node["s"][0])
        doc["k"].pop(0)

    document = yamlrocks.loads(_COPY_INTO_FLOW, option=yamlrocks.OPT_ROUND_TRIP)
    edit(document)

    assert document.to_yaml() == (
        b"k: [\n    # open\n    # c\n    x,\n    2\n  ]\ns:\n  # c\n  - x\n  - y\n"
    )

    document["k"].pop(0)

    assert document.to_yaml() == b"k: [ # open\n  2\n  ]\ns:\n  # c\n  - x\n  - y\n"


def test_a_copy_assigned_to_a_flow_key_takes_its_own_comment_along() -> None:
    """A copy set under a new key, moved up and deleted, leaves no comment behind."""
    source = b"k: {a: 1}\ns:\n  # copied\n  - x\n  - y\n"

    def edit(doc: Any) -> None:
        doc["k"]["b"] = doc.node["s"][0]
        doc["k"]["c"] = 3
        del doc["k"]["a"]
        del doc["k"]["b"]

    in_place, rebuilt = _edit_both_ways(source, edit)

    assert in_place == rebuilt == b"k: {c: 3}\ns:\n  # copied\n  - x\n  - y\n"


def test_a_copy_that_replaces_a_flow_item_leaves_the_opening_comment() -> None:
    """A copy set in place of an item, moved up and deleted, takes only its own."""

    def edit(doc: Any) -> None:
        doc["k"][1] = doc.node["s"][0]
        doc["k"].pop(0)
        doc["k"].pop(0)

    document = yamlrocks.loads(_COPY_INTO_FLOW, option=yamlrocks.OPT_ROUND_TRIP)
    document["k"].append(3)
    edit(document)

    assert [node.comment_before for node in document.node["k"]] == ["open"]


def _anchor_the_list(doc: Any) -> None:
    """Set an anchor on `k`, then put a new first item without comment and drop it."""
    doc.node["k"].anchor = "a"
    doc["k"].insert(0, 9)
    doc.node["k"][0].comment_before = None
    doc["k"].pop(0)


def _anchor_the_first_item(doc: Any) -> None:
    """As `_anchor_the_list`, with the anchor on the item that is first again."""
    doc["k"].insert(0, 9)
    doc.node["k"][1].anchor = "a"
    doc.node["k"][0].comment_before = None
    doc["k"].pop(0)


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(_anchor_the_list, b"k: &a [\n  1,\n  2\n  ]\n", id="list"),
        pytest.param(_anchor_the_first_item, b"k: [\n  &a 1,\n  2\n  ]\n", id="item"),
    ],
)
def test_a_cleared_opening_comment_stays_gone_next_to_a_new_anchor(
    edit: Callable[[Any], None], expected: bytes
) -> None:
    """An anchor edit on record does not bring back a comment an edit took off."""
    in_place, rebuilt = _edit_both_ways(b"k: [ # open\n  1,\n  2\n  ]\n", edit)

    assert in_place == rebuilt == expected


def _delete_all(doc: Any) -> None:
    """Delete every entry of `k`, the first one first."""
    entries = doc["k"]
    is_mapping = isinstance(doc.to_dict()["k"], dict)
    while len(entries):
        del entries[next(iter(entries)) if is_mapping else 0]


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"k: [ # c1\n  1\n  ]\nz: 1\n",
            b"k: [\n    # c1\n  ]\nz: 1\n",
            id="list",
        ),
        pytest.param(
            b"k: { # c1\n  a: 1\n  }\nz: 1\n",
            b"k: {\n    # c1\n  }\nz: 1\n",
            id="mapping",
        ),
        pytest.param(
            b"k: [ # c1\n  # c2\n  1, 2\n  ]\nz: 1\n",
            b"k: [\n    # c1\n    # c2\n  ]\nz: 1\n",
            id="two-lines",
        ),
        pytest.param(
            b"k: [ # c1\n  1, # c2\n  # c3\n  ]\nz: 1\n",
            b"k: [\n    # c1\n    # c3\n  ]\nz: 1\n",
            id="above-the-closing-comment",
        ),
        pytest.param(
            b"k: [ # c1\n  1\n  ] # c2\nz: 1\n",
            b"k: [\n    # c1\n  ] # c2\nz: 1\n",
            id="next-to-the-comment-behind-the-list",
        ),
        pytest.param(
            b"k: [ #c1\n  1, 2 ]\nz: 1\n",
            b"k: [\n    #c1\n  ]\nz: 1\n",
            id="without-a-blank-behind-the-sign",
        ),
        pytest.param(
            b"k: [1,\n  # c1\n  2]\nz: 1\n",
            b"k: [\n    # c1\n  ]\nz: 1\n",
            id="taken-over-from-a-later-item",
        ),
    ],
)
def test_the_comments_that_open_a_flow_collection_outlast_its_entries(
    source: bytes, expected: bytes
) -> None:
    """With every entry deleted, they stand above the closing bracket."""
    in_place, rebuilt = _edit_both_ways(source, _delete_all)

    assert in_place == rebuilt == expected
    reloaded = yamlrocks.loads(in_place, option=RT)
    assert reloaded.to_yaml() == in_place


def test_the_comments_of_an_emptied_flow_list_read_from_the_list() -> None:
    """They are the list's `comment_after`, as for a list loaded empty."""
    doc = yamlrocks.loads(b"k: [ # c1\n  # c2\n  1\n  ]\n", option=RT)

    del doc["k"][0]

    assert doc.node["k"].comment_after == "c1\nc2"
    reloaded = yamlrocks.loads(doc.to_yaml(), option=RT)
    assert reloaded.node["k"].comment_after == "c1\nc2"


def test_a_comment_set_on_the_last_flow_item_goes_with_it() -> None:
    """A comment an edit set on an item is its own, also on the last one."""

    def edit(doc: Any) -> None:
        doc.node["k"][0].comment_before = "mine"
        del doc["k"][0]

    in_place, rebuilt = _edit_both_ways(b"k: [1]\nz: 1\n", edit)

    assert in_place == rebuilt == b"k: []\nz: 1\n"


@pytest.mark.parametrize(
    "edit",
    [
        pytest.param(lambda doc: setattr(doc.node["k"][0], "anchor", "a"), id="anchor"),
        pytest.param(
            lambda doc: setattr(doc.node["k"][0], "comment", "new"), id="comment"
        ),
    ],
)
def test_an_emptied_flow_list_keeps_its_comments_next_to_another_edit(
    edit: Callable[[Any], None],
) -> None:
    """An edit on record for the last item does not take the comments along."""

    def edits(doc: Any) -> None:
        edit(doc)
        del doc["k"][0]

    in_place, rebuilt = _edit_both_ways(b"k: [ # c1\n  1]\nz: 1\n", edits)

    assert in_place == rebuilt == b"k: [\n    # c1\n  ]\nz: 1\n"


def test_a_new_item_in_an_emptied_flow_list_goes_above_its_comments() -> None:
    """The comments stay above the closing bracket when the list is filled again."""

    def edit(doc: Any) -> None:
        del doc["k"][0]
        doc["k"].append(2)

    in_place, rebuilt = _edit_both_ways(b"k: [ # c1\n  1\n  ]\nz: 1\n", edit)

    assert in_place == rebuilt == b"k: [\n    2,\n    # c1\n  ]\nz: 1\n"


@pytest.mark.parametrize(
    ("source", "index", "value", "in_place", "rebuilt"),
    [
        pytest.param(
            b"k: [a: 1, # c1\n  b]\n",
            0,
            7,
            b"k: [7, # c1\n  b]\n",
            b"k: [\n    7, # c1\n    b\n  ]\n",
            id="scalar",
        ),
        pytest.param(
            b"k: [a: 1, #c1\n  b]\n",
            0,
            {"n": 1},
            b"k: [{n: 1}, #c1\n  b]\n",
            b"k: [\n    {n: 1}, #c1\n    b\n  ]\n",
            id="mapping-behind-an-unspaced-comment",
        ),
        pytest.param(
            b"k: [a: 1 # c1\n  , b]\n",
            0,
            [1],
            b"k: [[1] # c1\n  , b]\n",
            b"k: [\n    [1], # c1\n    b\n  ]\n",
            id="list-in-front-of-the-comma",
        ),
        pytest.param(
            b"k: [x, a: 1 # c1\n  ]\n",
            1,
            7,
            b"k: [x, 7 # c1\n  ]\n",
            b"k: [\n    x,\n    7 # c1\n  ]\n",
            id="last-item",
        ),
        pytest.param(
            b"k: [? a : 1, # c1\n  b]\n",
            0,
            7,
            b"k: [7, # c1\n  b]\n",
            b"k: [\n    7, # c1\n    b\n  ]\n",
            id="explicit-key",
        ),
        pytest.param(
            b"k: [: 1, # c1\n  b]\n",
            0,
            7,
            b"k: [7, # c1\n  b]\n",
            b"k: [\n    7, # c1\n    b\n  ]\n",
            id="empty-key",
        ),
        pytest.param(
            b"k: [? , # c1\n  b]\n",
            0,
            7,
            b"k: [7 , # c1\n  b]\n",
            b"k: [\n    7, # c1\n    b\n  ]\n",
            id="empty-key-and-value",
        ),
    ],
)
def test_the_comment_behind_a_pair_without_braces_stays_when_it_is_replaced(
    source: bytes, index: int, value: Any, in_place: bytes, rebuilt: bytes
) -> None:
    """The comment behind `[a: 1, # note` is the item's, whatever is set there."""
    written, from_tree = _edit_both_ways(
        source, lambda doc: doc["k"].__setitem__(index, value)
    )

    assert written == in_place
    assert from_tree == rebuilt


@pytest.mark.parametrize(
    ("source", "in_place", "rebuilt"),
    [
        pytest.param(
            b"k: [a: !include child.yaml, # c1\n  b]\n",
            b"k: [7, # c1\n  b]\n",
            b"k: [\n    7, # c1\n    b\n  ]\n",
            id="comment-behind-the-directive",
        ),
        pytest.param(
            b"k: [a: !include child.yaml,\n  b]\n",
            b"k: [7,\n  b]\n",
            b"k: [7,\n  b]\n",
            id="no-comment-behind-the-directive",
        ),
    ],
)
def test_a_replaced_pair_takes_no_comment_from_an_included_file(
    tmp_path: pathlib.Path, source: bytes, in_place: bytes, rebuilt: bytes
) -> None:
    """The comment behind the pair is the directive's, not the included value's."""
    (tmp_path / "child.yaml").write_bytes(b"v # c9\n")
    doc = yamlrocks.loads(
        source,
        option=RT | yamlrocks.OPT_INCLUDES,
        root_path=tmp_path / "root.yaml",
        include_dir=tmp_path,
    )
    assert doc.to_dict() == {"k": [{"a": "v"}, "b"]}

    doc["k"][0] = 7

    assert doc.to_yaml() == in_place
    assert reemit.emit_from_tree(doc) == rebuilt


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        pytest.param(
            lambda value: [value],
            b"k: [[\n    1 # c1\n  ],\n  b]\n",
            id="list",
        ),
        pytest.param(
            lambda value: {"w": value},
            b"k: [{\n    w: 1 # c1\n  },\n  b]\n",
            id="mapping",
        ),
    ],
)
def test_a_wrapped_value_of_a_pair_without_braces_has_its_comment_once(
    value: Callable[[Any], Any], expected: bytes
) -> None:
    """A copy of the pair's value inside the new item brings the comment itself."""
    in_place, rebuilt = _edit_both_ways(
        b"k: [a: 1, # c1\n  b]\n",
        lambda doc: doc["k"].__setitem__(0, value(doc.node["k"][0]["a"])),
    )

    assert in_place == rebuilt == expected


def test_a_replaced_pair_keeps_its_comment_next_to_one_that_reads_the_same() -> None:
    """A copy of another value with the same comment text does not stand in for it."""
    in_place, rebuilt = _edit_both_ways(
        b"k: [a: 1, # c1\n  b]\nother: 2 # c1\n",
        lambda doc: doc["k"].__setitem__(0, [doc.node["other"]]),
    )

    expected = b"k: [\n    [\n      2 # c1\n    ], # c1\n    b\n  ]\nother: 2 # c1\n"
    assert in_place == rebuilt == expected


def test_a_replaced_pair_keeps_its_comment_next_to_a_copied_include(
    tmp_path: pathlib.Path,
) -> None:
    """A comment inside an included file says nothing about the one behind the pair."""
    (tmp_path / "child.yaml").write_bytes(b"x: 2 # c1\n")
    doc = yamlrocks.loads(
        b"k: [a: 1, # c1\n  b]\ninc: !include child.yaml\n",
        option=RT | yamlrocks.OPT_INCLUDES,
        root_path=tmp_path / "root.yaml",
        include_dir=tmp_path,
    )

    doc["k"][0] = [doc.node["inc"]]

    assert doc.to_yaml() == (
        b"k: [[!include child.yaml], # c1\n  b]\ninc: !include child.yaml\n"
    )
    assert reemit.emit_from_tree(doc) == (
        b"k: [\n    [!include child.yaml], # c1\n    b\n  ]\ninc: !include child.yaml\n"
    )


def test_a_wrapped_pair_without_braces_takes_its_comment_along() -> None:
    """Set inside a new list, the pair keeps its comment, which is written once."""
    in_place, rebuilt = _edit_both_ways(
        b"k: [a: 1, # c1\n  b]\n",
        lambda doc: doc["k"].__setitem__(0, [doc.node["k"][0]]),
    )

    assert in_place == rebuilt == b"k: [[{\n    a: 1 # c1\n  }],\n  b]\n"


def _set_first_comment(comment: str | None) -> Callable[[Any], None]:
    """An edit that sets the comment above the first item of `k`."""
    return lambda doc: setattr(doc.node["k"][0], "comment_before", comment)


@pytest.mark.parametrize(
    ("source", "edits", "in_place", "comment"),
    [
        pytest.param(
            b"k: [ # c1\n  1,\n  2\n  ]\n",
            [lambda doc: doc["k"].insert(0, 9), lambda doc: doc["k"].pop(0)],
            b"k: [ # c1\n  1,\n  2\n  ]\n",
            "c1",
            id="added-and-deleted",
        ),
        pytest.param(
            b"k: [ # c1\n  1,\n  2\n  ]\n",
            [
                lambda doc: doc["k"].insert(0, 9),
                _set_first_comment("changed"),
                lambda doc: doc["k"].pop(0),
            ],
            b"k: [\n  1,\n  2\n  ]\n",
            None,
            id="added-changed-and-deleted",
        ),
        pytest.param(
            b"k: [ # c1\n  1,\n  2\n  ]\n",
            [lambda doc: doc["k"].insert(0, 9), _set_first_comment(None)],
            b"k: [\n  9,\n  1,\n  2\n  ]\n",
            None,
            id="added-and-taken-off",
        ),
        pytest.param(
            b"k: [ #  c1\n  1,\n  2\n  ]\n",
            [lambda doc: doc["k"].insert(0, 9), _set_first_comment("c1")],
            b"k: [\n    # c1\n    9,\n    1,\n    2\n  ]\n",
            "c1",
            id="added-and-set-without-its-blank",
        ),
        pytest.param(
            b"k: [ # c1\n  1,\n  2,\n  3\n  ]\n",
            [
                lambda doc: setattr(doc.node["k"][1], "comment", "own"),
                lambda doc: doc["k"].pop(0),
                lambda doc: doc["k"].pop(0),
            ],
            b"k: [ # c1\n  3\n  ]\n",
            "c1",
            id="through-an-item-with-an-edited-comment-behind-it",
        ),
        pytest.param(
            b"k: [ # c1\n  1,\n  2,\n  3\n  ]\n",
            [
                lambda doc: setattr(doc.node["k"][1], "comment_before", "mine"),
                lambda doc: doc["k"].pop(0),
                lambda doc: doc["k"].pop(0),
            ],
            b"k: [ # c1\n  3\n  ]\n",
            "c1",
            id="through-an-item-with-a-comment-of-its-own",
        ),
        pytest.param(
            b"k: [ # c1\n  1,\n  2,\n  3\n  ]\n",
            [
                lambda doc: setattr(doc.node["k"][1], "anchor", "a"),
                lambda doc: doc["k"].pop(0),
                lambda doc: doc["k"].pop(0),
            ],
            b"k: [ # c1\n  3\n  ]\n",
            "c1",
            id="through-an-item-with-a-new-anchor",
        ),
        pytest.param(
            b"k: [ # c1\n  1,\n  2\n  ]\n",
            [_set_first_comment("mine"), lambda doc: doc["k"].pop(0)],
            b"k: [\n  2\n  ]\n",
            None,
            id="set-on-the-first-item-and-deleted",
        ),
    ],
)
def test_the_first_flow_item_reads_back_with_the_comments_it_has(
    source: bytes,
    edits: list[Callable[[Any], Any]],
    in_place: bytes,
    comment: str | None,
) -> None:
    """What is written in place has the opening comments the first item holds."""
    doc = yamlrocks.loads(source, option=RT)

    for edit in edits:
        edit(doc)

    assert doc.node["k"][0].comment_before == comment
    assert doc.to_yaml() == in_place
    for output in (in_place, reemit.emit_from_tree(doc)):
        assert yamlrocks.loads(output, option=RT).node["k"][0].comment_before == comment


def test_the_next_flow_item_holds_the_comments_that_open_its_list() -> None:
    """After the first item is deleted, the comments above it read from the next."""
    doc = yamlrocks.loads(b"k: [ # open\n  1,\n  # own\n  2\n  ]\n", option=RT)

    del doc["k"][0]

    assert doc.node["k"][0].comment_before == "open\nown"


@pytest.mark.parametrize("comment", [None, "other"], ids=["taken-off", "replaced"])
def test_a_comment_taken_off_a_flow_item_does_not_come_back(
    comment: str | None,
) -> None:
    """Deleting the first item leaves no comment an edit had taken off it."""

    def edit(doc: Any) -> None:
        doc.node["k"][0].comment_before = comment
        del doc["k"][0]

    source = b"k: [ # c1\n  # c2\n  1,\n  # c3\n  2\n  ]\nz: 1\n"
    in_place, rebuilt = _edit_both_ways(source, edit)

    assert in_place == rebuilt == b"k: [\n    # c3\n    2\n  ]\nz: 1\n"


# A comment above the first entry of a block collection, and every cursor that
# stands on that line. `note` is the one comment in each source.
FIRST_ENTRIES = {
    "item-below-key": (b"k:\n  # note\n  - 1\n  - 2\n", ("k", 0)),
    "item-at-root": (b"# note\n- 1\n- 2\n", (0,)),
    "item-below-key-comment": (b"k: # in\n  # note\n  - 1\n", ("k", 0)),
    "item-below-dash-comment": (b"- # dash\n  # note\n  - 1\n", (0, 0)),
    "item-of-an-item": (b"- x\n# note\n- - 1\n  - 2\n", (1, 0)),
    "item-of-a-first-item": (b"k:\n  # note\n  - - 1\n", ("k", 0, 0)),
    "key-of-a-first-item": (b"k:\n  # note\n  - a: 1\n    b: 2\n", ("k", 0, "a")),
    "mapping-as-first-item": (b"k:\n  # note\n  - a: 1\n    b: 2\n", ("k", 0)),
}


def _cursor(doc: Any, path: tuple[Any, ...]) -> Any:
    """The node cursor at `path`."""
    node = doc.node
    for step in path:
        node = node[step]
    return node


def _tree_node(doc: Any, path: tuple[Any, ...]) -> Any:
    """The node of the `to_tree()` snapshot at `path`."""
    node = doc.to_tree()
    for step in path:
        if node.kind == "sequence":
            node = node.value[step]
        else:
            node = next(value for key, value in node.value if key.value == step)
    return node


@pytest.mark.parametrize("name", sorted(FIRST_ENTRIES))
def test_the_first_entry_of_a_block_collection_reads_the_comment_above_it(
    name: str,
) -> None:
    """The comment above the first entry reads from it, by cursor and in the tree."""
    source, path = FIRST_ENTRIES[name]
    doc = yamlrocks.loads(source, option=RT)

    assert _cursor(doc, path).comment_before == "note"
    assert _tree_node(doc, path).comment_before == "note"


@pytest.mark.parametrize("name", sorted(FIRST_ENTRIES))
@pytest.mark.parametrize(
    ("comment", "written"),
    [("new", b"# new\n"), ("one\ntwo", b"# one\n{indent}# two\n"), (None, b"")],
    ids=["replaced", "two-lines", "taken-off"],
)
def test_a_comment_set_on_a_first_entry_replaces_the_one_above_it(
    name: str, comment: str | None, written: bytes
) -> None:
    """Setting `comment_before` on a first entry replaces the comment above it."""
    source, path = FIRST_ENTRIES[name]
    indent = re.search(rb"( *)# note\n", source)[1]
    expected = source.replace(
        indent + b"# note\n",
        (indent + written.replace(b"{indent}", indent)) if written else b"",
    )

    in_place, rebuilt = _edit_both_ways(
        source, lambda doc: setattr(_cursor(doc, path), "comment_before", comment)
    )

    assert in_place == rebuilt == expected
    assert _cursor(yamlrocks.loads(in_place, option=RT), path).comment_before == comment


def test_a_comment_set_on_a_first_item_without_one_reads_back() -> None:
    """A comment set above the first item of a list reads back after a reload."""
    doc = yamlrocks.loads(b"k:\n  - 1\n  - 2\n", option=RT)

    doc.node["k"][0].comment_before = "new"

    assert doc.node["k"][0].comment_before == "new"
    assert reemit.emit_both_ways(doc) == b"k:\n  # new\n  - 1\n  - 2\n"
    reloaded = yamlrocks.loads(doc.to_yaml(), option=RT)
    assert reloaded.node["k"][0].comment_before == "new"


@pytest.mark.parametrize(
    ("source", "first", "path"),
    [
        (b"k:\n  # one\n  - 1\n  # two\n  - 2\n", 0, ("k", 0)),
        (b"k:\n  # one\n  a: 1\n  # two\n  b: 2\n", "a", ("k", "b")),
        (b"# one\n- 1\n# two\n- 2\n", 0, (0,)),
        (b"# one\n- 1\n# two\n- 2\n", 0, ()),
        (b"# one\na: 1\n# two\nb: 2\n", "a", ()),
    ],
    ids=["item", "key", "root-item", "root-of-list", "root-of-mapping"],
)
def test_the_entry_that_becomes_first_reads_every_comment_above_it(
    source: bytes, first: Any, path: tuple[Any, ...]
) -> None:
    """After the first entry is deleted, the next reads the lines now above it."""
    doc = yamlrocks.loads(source, option=RT)
    parent = doc["k"] if source.startswith(b"k:") else doc

    del parent[first]

    assert _cursor(doc, path).comment_before == "one\ntwo"
    assert _tree_node(doc, path).comment_before == "one\ntwo"
    for output in (doc.to_yaml(), reemit.emit_from_tree(doc)):
        reloaded = yamlrocks.loads(output, option=RT)
        assert _cursor(reloaded, path).comment_before == "one\ntwo"

    _cursor(doc, path).comment_before = "new"

    assert b"one" not in doc.to_yaml() and b"two" not in doc.to_yaml()
    assert doc.to_yaml() == reemit.emit_from_tree(doc)
    reloaded = yamlrocks.loads(doc.to_yaml(), option=RT)
    assert _cursor(reloaded, path).comment_before == "new"


def test_the_comment_of_a_value_divides_the_lines_once_it_is_a_collection() -> None:
    """A comment kept behind a dash divides the lines above it from the ones below."""
    doc = yamlrocks.loads(b"- 1\n# top\n- 2 # kept\n", option=RT)

    doc[1] = {"y": 2}

    assert reemit.emit_both_ways(doc) == b"- 1\n# top\n- # kept\n  y: 2\n"
    assert doc.node[1].comment_before == "top"
    assert doc.node[1]["y"].comment_before is None


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        (b"- a\n- !If\n  - x\n", (1, 0), b"- a\n- !If\n  # new\n  - x\n"),
        (b"k:\n  - &a\n    - x\n", ("k", 0, 0), b"k:\n  - &a\n    # new\n    - x\n"),
        (b"-\n  - 1\n", (0, 0), b"-\n  # new\n  - 1\n"),
        (b"- - 1\n", (0, 0), b"# new\n- - 1\n"),
        (b"- !If\n  - a: 1\n", (0, 0, "a"), b"- !If\n  # new\n  - a: 1\n"),
        (
            b"k:\n  - - !t\n      - - a: 1\n",
            ("k", 0, 0, 0, 0, "a"),
            b"k:\n  - - !t\n      # new\n      - - a: 1\n",
        ),
        (b"- - a: 1\n", (0, 0, "a"), b"# new\n- - a: 1\n"),
    ],
    ids=[
        "below-tag",
        "below-anchor",
        "below-bare-dash",
        "on-the-dash",
        "first-key-below-tag",
        "deeper-first-key-below-tag",
        "first-key-on-the-dash",
    ],
)
def test_a_first_comment_lands_right_above_the_first_item(
    source: bytes, path: tuple[Any, ...], expected: bytes
) -> None:
    """A first comment for a first item goes on the line above it, and reads back."""
    in_place, rebuilt = _edit_both_ways(
        source, lambda doc: setattr(_cursor(doc, path), "comment_before", "new")
    )

    assert in_place == rebuilt == expected
    assert _cursor(yamlrocks.loads(in_place, option=RT), path).comment_before == "new"


def test_first_entries_of_a_stream_document_read_the_comment_above_them() -> None:
    """In a later document of a stream the first entries read and set it too."""
    stream = b"# a\n- 1\n---\n# b\n- - 2\n  - 3\n"
    documents = yamlrocks.loads_all(stream, option=RT)

    assert documents[1].node[0][0].comment_before == "b"

    documents[1].node[0][0].comment_before = "new"

    assert documents[0].to_yaml() == b"# a\n- 1\n"
    assert documents[1].to_yaml() == b"---\n# new\n- - 2\n  - 3\n"


def test_the_nodes_on_one_line_share_the_comment_in_a_snapshot() -> None:
    """A snapshot holds one string for a comment every node on a line reads."""
    depth = 500
    source = b"# " + b"x" * 1000 + b"\n" + b"- " * depth + b"1\n"
    node = yamlrocks.loads(source, option=RT).to_tree().value[0]

    # A copy for each would take the size of the comment times the depth.
    comment = node.comment_before
    assert comment == "x" * 1000
    for _ in range(depth - 1):
        node = node.value[0]
        assert node.comment_before is comment


def test_an_included_root_keeps_the_comments_of_its_file(
    tmp_path: pathlib.Path,
) -> None:
    """The root of a document that is an include does not read the file's comments."""
    (tmp_path / "child.yaml").write_bytes(b"a: 1\n# child\nb: 2\n")
    doc = yamlrocks.loads(
        b"!include child.yaml\n",
        option=RT | yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )

    del doc["a"]

    assert doc.node["b"].comment_before == "child"
    assert doc.node.comment_before is None
    assert doc.to_tree().comment_before is None


@pytest.mark.parametrize(
    ("source", "first", "path", "expected"),
    [
        (b"a: 1\n# c\n\nb: 2\n", "a", ("b",), b"# new\n\nb: 2\n"),
        (b"- 1\n# c\n\n- 2\n", 0, (0,), b"# new\n\n- 2\n"),
    ],
    ids=["key", "item"],
)
def test_a_comment_set_on_an_entry_that_became_first_keeps_the_blank_line(
    source: bytes, first: Any, path: tuple[Any, ...], expected: bytes
) -> None:
    """The blank line below a replaced comment stays below the new one."""

    def edit(doc: Any) -> None:
        del doc[first]
        _cursor(doc, path).comment_before = "new"

    in_place, rebuilt = _edit_both_ways(source, edit)

    assert in_place == rebuilt == expected


def test_a_comment_below_the_dash_of_a_nested_first_item_stays_there() -> None:
    """A new text for the comment below an inner bare dash lands in its place."""
    source = b"- -\n    # note\n    7\n"
    in_place, rebuilt = _edit_both_ways(
        source, lambda doc: setattr(doc.node[0][0], "comment_before", "new")
    )

    assert in_place == rebuilt == b"- -\n    # new\n    7\n"


@pytest.mark.parametrize("property_name", ["anchor", "tag"])
def test_a_list_moved_below_its_dash_keeps_its_comment_to_itself(
    property_name: str,
) -> None:
    """Below the dash of a list with an anchor or tag, a comment is not the root's."""
    doc = yamlrocks.loads(b"- - 1\n  # note\n  - 2\n", option=RT)

    setattr(doc.node[0], property_name, "a" if property_name == "anchor" else "!a")
    del doc[0][0]

    output = reemit.emit_both_ways(doc)
    assert b"\n  # note\n  - 2\n" in output
    assert doc.node.comment_before is None
    assert doc.to_tree().comment_before is None
    assert doc.node[0][0].comment_before == "note"
    reloaded = yamlrocks.loads(output, option=RT)
    assert reloaded.node.comment_before is None
    assert reloaded.node[0][0].comment_before == "note"


def test_the_nodes_around_an_entry_that_became_first_share_its_comment() -> None:
    """A snapshot holds one string for the comment of a nested item that became first."""
    depth = 200
    inner = b"  " * (depth - 1)
    source = (
        b"- " * depth + b"1\n" + inner + b"# " + b"x" * 1000 + b"\n" + inner + b"- 2\n"
    )
    doc = yamlrocks.loads(source, option=RT)
    innermost = doc
    for _ in range(depth - 1):
        innermost = innermost[0]

    del innermost[0]

    node = doc.to_tree().value[0]
    comment = node.comment_before
    assert comment == "x" * 1000
    # Every list on the line shares it; the item that holds it has its own.
    for _ in range(depth - 2):
        node = node.value[0]
        assert node.comment_before is comment
    assert node.value[0].comment_before == comment


@pytest.mark.parametrize(
    ("source", "edit", "written"),
    [
        (
            b"- 0\n# top\n-\n  - 1\n",
            lambda doc: setattr(doc.node[1], "comment", "kept"),
            b"- 0\n# top\n- # kept\n  - 1\n",
        ),
        (
            b"s:\n  - 1\nk:\n  - 0\n  # top\n  - 2 # kept\n",
            lambda doc: doc["k"].__setitem__(1, doc.node["s"]),
            b"s:\n  - 1\nk:\n  - 0\n  # top\n  - # kept\n    - 1\n",
        ),
    ],
    ids=["comment-set", "copy-assigned"],
)
def test_a_comment_an_edit_put_on_a_dash_divides_the_lines(
    source: bytes, edit: Callable[[Any], Any], written: bytes
) -> None:
    """Below a dash that got its comment from an edit, the first item reads nothing."""
    doc = yamlrocks.loads(source, option=RT)
    path = (1, 0) if source.startswith(b"-") else ("k", 1, 0)

    edit(doc)

    assert reemit.emit_both_ways(doc) == written
    assert _cursor(doc, path).comment_before is None
    assert _tree_node(doc, path).comment_before is None
    assert _cursor(doc, path[:-1]).comment_before == "top"


def test_a_dash_without_its_comment_divides_nothing() -> None:
    """Once the comment on a dash is taken off, the item reads the lines below it."""
    doc = yamlrocks.loads(b"- # dash\n  # note\n  a: 1\n", option=RT)

    doc.node[0].comment = None

    output = reemit.emit_both_ways(doc)
    assert output == b"-\n  # note\n  a: 1\n"
    assert doc.node[0].comment_before == "note"
    assert yamlrocks.loads(output, option=RT).node[0].comment_before == "note"


def test_a_list_put_in_a_flow_collection_leaves_the_comment_to_its_place() -> None:
    """The first item of a list assigned inside brackets does not read the place's comment."""
    doc = yamlrocks.loads(b"k: [\n  # top\n  1\n  ]\n", option=RT)

    doc["k"][0] = [2]

    assert doc.node["k"][0].comment_before == "top"
    assert doc.node["k"][0][0].comment_before is None
    assert _tree_node(doc, ("k", 0, 0)).comment_before is None
    reloaded = yamlrocks.loads(doc.to_yaml(), option=RT)
    assert reloaded.node["k"][0].comment_before == "top"
    assert reloaded.node["k"][0][0].comment_before is None


@pytest.mark.parametrize(
    ("attribute", "value", "expected"),
    [
        ("anchor", "a", b"- &a\n  # new\n  - 1\n"),
        ("tag", "!t", b"- !t\n  # new\n  - 1\n"),
    ],
)
def test_a_first_comment_follows_a_list_an_edit_moved_below_its_dash(
    attribute: str, value: str, expected: bytes
) -> None:
    """An anchor or tag set on a list moves it below its dash, and the comment with it."""

    def edit(doc: Any) -> None:
        setattr(doc.node[0], attribute, value)
        doc.node[0][0].comment_before = "new"

    in_place, rebuilt = _edit_both_ways(b"- - 1\n", edit)

    assert in_place == rebuilt == expected
    assert yamlrocks.loads(in_place, option=RT).node[0][0].comment_before == "new"


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        (b"- - 1\n", (0,), b"- # note\n  - 1\n"),
        (b"- - - 1\n", (0, 0), b"- - # note\n    - 1\n"),
        (b"- - - 1\n", (0,), b"- # note\n  - - 1\n"),
        (b"k:\n- - 1\n  - 2\n- 3\n", ("k", 0), b"k:\n- # note\n  - 1\n  - 2\n- 3\n"),
        (b"-   - 1\n    - 2\n", (0,), b"- # note\n    - 1\n    - 2\n"),
        (b"- - 1 # kept\n", (0,), b"- # note\n  - 1 # kept\n"),
    ],
    ids=[
        "list",
        "inner-list",
        "outer-list",
        "below-a-key",
        "wide",
        "with-item-comment",
    ],
)
def test_a_comment_set_on_a_list_on_its_dash_moves_the_list_below_it(
    source: bytes, path: tuple[Any, ...], expected: bytes
) -> None:
    """A list on the line of its dash makes room for a comment set on it, and back."""
    doc = yamlrocks.loads(source, option=RT)

    _cursor(doc, path).comment = "note"

    assert reemit.emit_both_ways(doc) == expected
    reloaded = yamlrocks.loads(expected, option=RT)
    assert _cursor(reloaded, path).comment == "note"
    assert reloaded.to_dict() == yamlrocks.loads(source)

    _cursor(doc, path).comment = None

    assert reemit.emit_both_ways(doc) == source


@pytest.mark.parametrize(
    "source",
    [b"a: 1\n", b"- 1\n", b"&a\n- 1\n", b"--- !t\na: 1\n"],
    ids=["mapping", "list", "anchored", "tagged"],
)
def test_a_comment_behind_a_block_collection_at_the_root_is_refused(
    source: bytes,
) -> None:
    """A block collection at the root has no line for a comment, so setting one raises."""
    doc = yamlrocks.loads(source, option=RT)

    with pytest.raises(ValueError, match="no line of its own"):
        doc.node.comment = "note"

    doc.node.comment = None

    assert doc.node.comment is None
    assert reemit.emit_both_ways(doc) == source


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (b"x\n", b"x # note\n"),
        (b"[1]\n", b"[1] # note\n"),
        (b"{}\n", b"{} # note\n"),
        (b"|\n  text\n", b"| # note\n  text\n"),
    ],
    ids=["scalar", "flow-list", "empty-mapping", "block-scalar"],
)
def test_a_comment_behind_a_root_with_a_line_of_its_own_is_written(
    source: bytes, expected: bytes
) -> None:
    """A root that is written on a line takes the comment behind it."""
    doc = yamlrocks.loads(source, option=RT)

    doc.node.comment = "note"

    assert reemit.emit_both_ways(doc) == expected
    assert yamlrocks.loads(expected, option=RT).node.comment == "note"


def test_a_comment_behind_an_included_root_goes_on_the_line_of_its_directive(
    tmp_path: pathlib.Path,
) -> None:
    """A root that an include resolved to is written as the directive, on a line."""
    (tmp_path / "part.yaml").write_bytes(b"a: 1\n")
    doc = yamlrocks.loads(
        b"!include part.yaml\n",
        option=RT | yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )

    doc.node.comment = "note"

    assert doc.to_yaml() == b"!include part.yaml # note\n"
    assert (tmp_path / "part.yaml").read_bytes() == b"a: 1\n"


def test_a_list_stays_below_its_dash_for_a_comment_set_there_since() -> None:
    """Taking the dash comment off keeps a comment that was set below the dash."""
    doc = yamlrocks.loads(b"- - 1\n", option=RT)
    doc.node[0].comment = "dash"
    doc.node[0][0].comment_before = "keep"

    doc.node[0].comment = None

    output = reemit.emit_both_ways(doc)
    assert output == b"-\n  # keep\n  - 1\n"
    assert yamlrocks.loads(output, option=RT).node[0][0].comment_before == "keep"


@pytest.mark.parametrize(
    ("directive", "member"),
    [("!include_dir_named", "a"), ("!include_dir_list", 0)],
)
def test_a_comment_behind_the_root_of_a_directory_member_is_refused(
    tmp_path: pathlib.Path, directive: str, member: Any
) -> None:
    """A block collection that is a whole included file has no line for a comment either."""
    (tmp_path / "parts").mkdir()
    (tmp_path / "parts" / "a.yaml").write_bytes(b"x: 1\n")
    doc = yamlrocks.loads(
        f"k: {directive} parts\n".encode(),
        option=RT | yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )

    with pytest.raises(ValueError, match="no line of its own"):
        doc.node["k"][member].comment = "note"

    assert doc.node["k"][member].comment is None
    assert list(reemit.emit_includes_from_tree(doc).values()) == [b"x: 1\n"]


@pytest.mark.parametrize("document", [0, 1])
def test_a_comment_behind_the_root_of_a_stream_document_is_refused(
    document: int,
) -> None:
    """Each document of a stream loaded as one has a root without a line as well."""
    source = b"a: 1\n---\nb: 2\n"
    doc = yamlrocks.loads(source, option=RT)

    with pytest.raises(ValueError, match="no line of its own"):
        doc[document].node.comment = "note"

    assert doc.to_yaml() == source


# The first value between braces: the comment above the `{` is the mapping's.

ABOVE_THE_BRACE = [
    pytest.param(b"# note\n{a: 1, b: 2}\n", ("a",), id="root"),
    pytest.param(b"k:\n  # note\n  {a: 1, b: 2}\n", ("k", "a"), id="below-a-key"),
    pytest.param(b"- 0\n# note\n- {a: 1}\n", (1, "a"), id="list-item"),
    pytest.param(b"k: [\n  # note\n  {a: 1}, 2]\n", ("k", 0, "a"), id="in-a-flow-list"),
]


def node_at(doc: Any, path: tuple[Any, ...]) -> Any:
    """The cursor at `path` of `doc`."""
    node = doc.node
    for step in path:
        node = node[step]
    return node


def snapshot_at(doc: Any, path: tuple[Any, ...]) -> Any:
    """The node at `path` of the `to_tree()` snapshot of `doc`."""
    node = doc.to_tree()
    for step in path:
        if node.kind == "mapping":
            node = next(value for key, value in node.value if key.value == step)
        else:
            node = node.value[step]
    return node


@pytest.mark.parametrize(("source", "path"), ABOVE_THE_BRACE)
def test_the_comment_above_a_brace_is_not_read_for_the_first_value_inside(
    source: bytes, path: tuple[Any, ...]
) -> None:
    """The first value between braces reads no comment from above the `{`."""
    doc = yamlrocks.loads(source, option=RT)

    assert node_at(doc, path).comment_before is None
    assert snapshot_at(doc, path).comment_before is None


@pytest.mark.parametrize(("source", "path"), ABOVE_THE_BRACE)
def test_a_comment_set_on_the_first_value_between_braces_goes_inside_them(
    source: bytes, path: tuple[Any, ...]
) -> None:
    """Setting and clearing a comment on the first value leaves the one above the `{` alone."""
    doc = yamlrocks.loads(source, option=RT)

    node_at(doc, path).comment_before = "new"

    for output in (doc.to_yaml(), reemit.emit_from_tree(doc)):
        reloaded = yamlrocks.loads(output, option=RT)
        assert node_at(reloaded, path).comment_before == "new"
        assert output.index(b"# note") < output.index(b"{") < output.index(b"# new")

    node_at(doc, path).comment_before = None

    assert doc.to_yaml() == source


def test_the_comment_below_a_brace_is_read_for_the_first_value() -> None:
    """The comment between the `{` and the first key is the one the first value reads."""
    source = b"k: {\n  # note\n  a: 1, b: 2}\n"
    doc = yamlrocks.loads(source, option=RT)

    assert doc.node["k"]["a"].comment_before == "note"
    assert snapshot_at(doc, ("k", "a")).comment_before == "note"

    doc.node["k"]["a"].comment_before = None

    assert doc.to_yaml() == b"k: {\n  a: 1, b: 2}\n"


def test_a_comment_set_on_a_first_value_between_braces_is_written() -> None:
    """A comment set on the first value of a flow mapping below a commented key is not lost."""
    doc = yamlrocks.loads(b"k: # c\n  {a: 1}\n", option=RT)

    doc.node["k"]["a"].comment_before = "new"

    assert reemit.emit_both_ways(doc) == b"k: # c\n  {\n    # new\n    a: 1\n  }\n"


def test_the_value_of_a_pair_without_braces_reads_the_comment_above_the_pair() -> None:
    """A pair without braces has no `{`, so its value reads the comment above it."""
    source = b"k: [\n  # note\n  a: 1, 2]\n"
    doc = yamlrocks.loads(source, option=RT)

    assert doc.node["k"][0]["a"].comment_before == "note"
    assert snapshot_at(doc, ("k", 0, "a")).comment_before == "note"
