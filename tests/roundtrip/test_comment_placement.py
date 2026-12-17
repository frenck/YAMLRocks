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
        b"a :  # note\nz: 1\n", ["z"], b"a:  # note\nz: 2\n", id="space-before-colon"
    ),
    pytest.param(
        b"a   :  # note\nz: 1\n", ["z"], b"a:  # note\nz: 2\n", id="spaces-before-colon"
    ),
    pytest.param(
        b"&x k: 1\n*x : # c\nz: 1\n",
        ["z"],
        b"&x k: 1\n*x : # c\nz: 2\n",
        id="alias-key",
    ),
    pytest.param(b"{a}: # c\nz: 1\n", ["z"], b"{a: }: # c\nz: 2\n", id="flow-key"),
    pytest.param(
        b"a :  # note\n  v\nz: 1\n",
        ["z"],
        b"a:  # note\n  v\nz: 2\n",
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
            b"x: 1\nq: {a, # note\n  b: 1}\n", b"    a: # note\n", id="key-only"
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
    assert b": # note" in reemit.emit_from_tree(doc)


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
