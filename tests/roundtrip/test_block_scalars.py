"""Block scalars (``|`` literal and ``>`` folded) across a re-emit.

A block scalar is written one of two ways. An unmodified one replays its source,
which keeps the author's layout, but only where that source still reads back as
its value: its body lines stay at their source columns, and what they mean
depends on how deep the scalar sits. Everywhere else, and for a modified one,
the emitter writes it from its value, with the indentation indicator, chomping
indicator and folded line breaks that value needs.
"""

from __future__ import annotations

import random
from pathlib import Path

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP
SUITE = Path(__file__).parent.parent / "data" / "yaml_test_suite" / "cases"


def test_modified_folded_scalar_keeps_its_line_breaks():
    """A folded scalar rewritten after a comment edit keeps its line breaks."""
    doc = yamlrocks.loads("a: 1\nb: >\n  ab\n\n  cd\n", option=RT)
    doc.node["b"].comment = "t"
    out = doc.to_yaml()
    assert out == b"a: 1\nb: > # t\n  ab\n\n  cd\n"
    assert yamlrocks.loads(out) == {"a": 1, "b": "ab\ncd\n"}


def test_anchored_folded_scalar_keeps_its_line_breaks():
    """A folded scalar rewritten after an anchor edit keeps its line breaks."""
    doc = yamlrocks.loads("a: 1\nb: >\n  ab\n\n  cd\n", option=RT)
    doc.node["b"].anchor = "x"
    out = doc.to_yaml()
    assert out == b"a: 1\nb: &x >\n  ab\n\n  cd\n"
    assert yamlrocks.loads(out) == {"a": 1, "b": "ab\ncd\n"}


def test_modified_scalar_keeps_its_indentation_indicator():
    """A rewritten block scalar whose first line starts with a space keeps ``|2``."""
    doc = yamlrocks.loads("a: 1\nb: |2\n   x\n  y\n", option=RT)
    doc.node["b"].comment = "t"
    out = doc.to_yaml()
    assert out == b"a: 1\nb: |2 # t\n   x\n  y\n"
    assert yamlrocks.loads(out) == {"a": 1, "b": " x\ny\n"}


# The first mapping of a document says how far in a copy goes. The one copied
# below stands one column in, so the copy of it moves.
IN_STEPS_OF_TWO = "first:\n  k: 1\n"


def test_reindented_block_scalar_is_rewritten():
    """A block scalar whose source no longer sits past its moved key is rewritten."""
    doc = yamlrocks.loads(IN_STEPS_OF_TWO + "a: &a\n b: |\n  x\nz: *a\n", option=RT)
    doc.node["z"].detach()
    out = reemit.emit_both_ways(doc)
    assert out.endswith(b"a: &a\n b: |\n  x\nz:\n  b: |\n    x\n")
    assert yamlrocks.loads(out)["z"] == {"b": "x\n"}


def test_reindented_indentation_indicator_is_recounted():
    """A moved block scalar with ``|1`` gets the indicator its new parent needs."""
    src = IN_STEPS_OF_TWO + "a: &a\n b: |1\n   x\nz: *a\n"
    doc = yamlrocks.loads(src, option=RT)
    doc.node["z"].detach()
    out = reemit.emit_both_ways(doc)
    assert out.endswith(b"a: &a\n b: |1\n   x\nz:\n  b: |2\n     x\n")
    assert yamlrocks.loads(out)["z"] == {"b": " x\n"}


def test_unmodified_block_scalar_replays_where_it_still_fits():
    """A block scalar the emitter moves keeps its source if it still reads back."""
    src = IN_STEPS_OF_TWO + "a: &a\n b: >\n   folded\n   text\nz: *a\n"
    doc = yamlrocks.loads(src, option=RT)
    doc.node["z"].detach()
    out = reemit.emit_both_ways(doc)
    assert out.endswith(b"z:\n  b: >\n   folded\n   text\n")


@pytest.mark.parametrize("case", ["K527", "93WF", "TS54", "F6MC"])
def test_suite_block_scalars_survive_a_modification(case: str):
    """Marking each block scalar of a suite case modified keeps the case's data."""
    path = SUITE / case / "in.yaml"
    if not path.exists():
        pytest.skip("YAML test suite submodule not checked out")

    src = path.read_text()
    expected = yamlrocks.loads(src)
    loaded = yamlrocks.loads(src, option=RT)
    paths = [
        node_path
        for node_path, _ in loaded.walk()
        if loaded.locate(node_path).style in ("literal", "folded")
    ]
    assert paths

    for node_path in paths:
        doc = yamlrocks.loads(src, option=RT)
        doc.locate(node_path).comment = "t"
        assert yamlrocks.loads(doc.to_yaml()) == expected


# -- The seeded property test --------------------------------------------------

LINE_KINDS = [
    lambda rng: "",
    lambda rng: rng.choice(["a", "word", "x y", "#hash", "---", "...", "--- x", "-"]),
    lambda rng: " " * rng.randint(1, 4) + rng.choice(["a", "b c", "#c", "- d"]),
    lambda rng: " " * rng.randint(1, 5),
    lambda rng: "\t" + rng.choice(["", "tab", " x"]),
    lambda rng: rng.choice(["end", "a b"]) + rng.choice([" ", "  ", "\t", " \t"]),
    lambda rng: " ".join(rng.choice(["lorem", "ipsum", "dolor"]) for _ in range(60)),
    lambda rng: "y" * rng.randint(100, 300),
]

EDGE_VALUES = [
    "",
    "\n",
    "\n\n\n",
    "x",
    " ",
    "  lead\nrest\n",
    "\n\n  indented after blanks\n",
    "text\n\n\n",
    "\n\nleading blanks\n",
    "a\n  more\nb\n",
    "trailing \nspaces  \n",
    "#a\n---\n...\n",
]


def generated_values(count: int, seed: int) -> list[str]:
    """Edge values plus ``count`` random multi-line strings from a fixed seed."""
    rng = random.Random(seed)
    values = list(EDGE_VALUES)
    for _ in range(count):
        lines = [rng.choice(LINE_KINDS)(rng) for _ in range(rng.randint(1, 6))]
        values.append(
            "\n" * rng.randint(0, 2) + "\n".join(lines) + "\n" * rng.randint(0, 3)
        )
    return values


VALUES = generated_values(500, seed=20261127)


class Block:
    """A placeholder the ``represent`` hook turns into a block scalar."""

    def __init__(self, value: str) -> None:
        self.value = value


def block_dumps(data: object, style: str, option: int = 0, **properties) -> bytes:
    """Dump ``data`` with every ``Block`` written in the block ``style``."""

    def represent(obj: object) -> object:
        if isinstance(obj, Block):
            return yamlrocks.YAMLRocksScalar(obj.value, style=style, **properties)
        return None

    return yamlrocks.dumps(data, option=option, represent=represent)


def unblock(data: object) -> object:
    """``data`` with every ``Block`` replaced by its value."""
    if isinstance(data, Block):
        return data.value
    if isinstance(data, dict):
        return {key: unblock(value) for key, value in data.items()}
    if isinstance(data, list):
        return [unblock(item) for item in data]
    return data


def positions(value: str) -> list[object]:
    """``value`` as a mapping value and a sequence item at several depths, as an
    item of a nested sequence, at the document root, and anchored and aliased.
    """
    shared = Block(value)
    return [
        {"k": Block(value)},
        {"a": {"b": {"c": Block(value)}}},
        [Block(value)],
        {"a": [{"b": [Block(value)]}]},
        [[Block(value)]],
        Block(value),
        {"k": shared, "j": shared},
    ]


@pytest.mark.parametrize("style", ["literal", "folded"])
@pytest.mark.parametrize(
    "option", [0, yamlrocks.OPT_INDENT_4], ids=["indent-2", "indent-4"]
)
@pytest.mark.parametrize(
    "properties",
    [{}, {"tag": "!t"}, {"comment": "note"}, {"tag": "!t", "comment": "note"}],
    ids=["bare", "tag", "comment", "tag-and-comment"],
)
def test_written_block_scalars_read_back(style: str, option: int, properties: dict):
    """Every generated string written as a block scalar reads back unchanged."""
    for value in VALUES:
        for data in positions(value):
            out = block_dumps(data, style, option, **properties)
            assert yamlrocks.loads(out) == unblock(data), (value, out)


def block_text(value: str, style: str, parent: int) -> str:
    """The header and body of ``value`` as a block scalar whose parent node sits
    at column ``parent`` (body lines start ``parent + 2`` columns in).
    """
    text = block_dumps({"k": Block(value)}, style).decode()
    assert text.startswith("k: ")
    header, _, body = text[3:].partition("\n")
    lines = [" " * parent + line if line else line for line in body.split("\n")]
    return header + "\n" + "\n".join(lines)


# `(template, path to the scalar, parent column)`: a source with a block scalar
# placed where `{}` is, the path that reaches it (`None` for a key, which only
# takes the unrelated edit), and the column of the node that holds it.
TEMPLATES = [
    ("a: 1\nk: {}", ["k"], 0),
    ("a:\n  b:\n    k: {}", ["a", "b", "k"], 4),
    ("- {}- x\n", [0], 0),
    ("- - {}  - x\n", [0, 0], 2),
    ("a:\n- - {}", ["a", 0, 0], 2),
    ("- k: {}", [0, "k"], 2),
    ("{}", [], 0),
    ("a: 1\nk: !t {}", ["k"], 0),
    ("k: &a {}j: *a\n", ["k"], 0),
    ("k: # note\n  {}", ["k"], 0),
    ("? {}: v\n", None, 0),
    # One-space indentation: the emitter moves these keys right on a re-emit.
    ("a:\n b: {}", ["a", "b"], 1),
    ("a:\n - {}", ["a", 0], 1),
    ("a:\n - - {}", ["a", 0, 0], 3),
]


def unrelated_edit(doc: object) -> None:
    """Change something the block scalar does not hold: add a top-level key, or
    replace the last item of a top-level sequence with more than one.
    """
    data = doc.to_dict() if hasattr(doc, "to_dict") else doc
    if isinstance(data, dict):
        doc["zz"] = 1
    elif isinstance(data, list) and len(data) > 1:
        doc[len(data) - 1] = "y"


@pytest.mark.parametrize("style", ["literal", "folded"])
def test_reemitted_block_scalars_read_back(style: str):
    """Every generated block scalar survives a re-emit in every position."""
    for value in VALUES:
        for template, path, parent in TEMPLATES:
            src = template.replace("{}", block_text(value, style, parent))
            expected = yamlrocks.loads(src)

            doc = yamlrocks.loads(src, option=RT)
            unrelated_edit(doc)
            edited = yamlrocks.loads(src)
            unrelated_edit(edited)
            # An added key is written into the source, and the rest stays.
            for out in (doc.to_yaml(), reemit.emit_from_tree(doc)):
                assert yamlrocks.loads(out) == edited, (value, src, out)

            if path is None:
                continue

            # The anchor is `a`, the name the aliased template already uses, so
            # its alias still resolves.
            # A comment is written into the source, and the rest stays.
            for attribute, setting in (("comment", "t"), ("anchor", "a")):
                doc = yamlrocks.loads(src, option=RT)
                setattr(doc.locate(path), attribute, setting)
                for out in (doc.to_yaml(), reemit.emit_from_tree(doc)):
                    assert yamlrocks.loads(out) == expected, (value, src, out)


@pytest.mark.parametrize(
    "src",
    [
        pytest.param("a: |+\r\r\rb: 1\n", id="lone-cr"),
        pytest.param("a: |+\r\n\r\n\r\nb: 1\n", id="crlf"),
        pytest.param("a: |+\n x\r\rb: 1\rc: 2\n", id="mixed"),
    ],
)
def test_keep_chomped_scalar_with_carriage_returns(src: str):
    """A ``|+`` scalar whose lines end in a lone ``\\r`` keeps its empty lines."""
    doc = yamlrocks.loads(src, option=RT)
    doc["b"] = 2
    assert yamlrocks.loads(reemit.emit_from_tree(doc)) == {
        **yamlrocks.loads(src),
        "b": 2,
    }


def test_comment_after_an_unindented_root_block_scalar():
    """A root block scalar at column 0 keeps the ``...`` that ends it before a comment."""
    src = "z: 0\n---\na: 1\n--- >\nfolded\ntext\n...\n# trailing\n"
    doc = yamlrocks.loads(src, option=RT)
    # Deleting a document rebuilds the stream from the tree; an edit would
    # leave the document holding the scalar as it was written.
    del doc[0]
    out = doc.to_yaml()
    assert out == b"---\na: 1\n--- >\nfolded\ntext\n...\n# trailing\n"
    assert yamlrocks.loads_all(out) == [{"a": 1}, "folded text\n"]


@pytest.mark.parametrize(
    "src",
    [
        pytest.param("- |+\n x\n- !t\n\n  y\n- z\n", id="tagged-item-below-its-dash"),
        pytest.param("- >+\n x\n- &a\n\n  y\n- z\n", id="anchored-item-below-its-dash"),
        pytest.param("- |+\n x\n-\n\n  y\n- z\n", id="item-below-its-dash"),
    ],
)
def test_keep_chomped_scalar_gains_no_blank_line(src: str):
    """No blank line lands after a ``|+`` scalar, where it would join the value."""
    doc = yamlrocks.loads(src, option=RT)
    doc[2] = "edited"
    expected = yamlrocks.loads(src)
    expected[2] = "edited"
    assert yamlrocks.loads(reemit.emit_from_tree(doc)) == expected


@pytest.mark.parametrize("line_break", ["\n", "\r\n"])
@pytest.mark.parametrize("text", ["x\n", "x\n\n", "x\n\n\n"])
@pytest.mark.parametrize(
    ("src", "edit", "expected"),
    [
        pytest.param(
            "a: 1\nb: 2\n\n",
            lambda doc, text: (doc.__delitem__("b"), doc.__setitem__("a", text)),
            lambda text: {"a": text},
            id="last-pair-removed",
        ),
        pytest.param(
            "a: 1\nb: 2\nc: 3\n\n\n",
            lambda doc, text: (
                doc.__setitem__("a", text),
                doc.__delitem__("b"),
                doc.__delitem__("c"),
            ),
            lambda text: {"a": text},
            id="pairs-below-removed",
        ),
        pytest.param(
            "- 1\n- 2\n\n",
            lambda doc, text: (doc.__delitem__(1), doc.__setitem__(0, text)),
            lambda text: [text],
            id="last-item-removed",
        ),
        pytest.param(
            "k:\n  a: 1\nb: 2\n\n",
            lambda doc, text: (doc["k"].__setitem__("a", text), doc.__delitem__("b")),
            lambda text: {"k": {"a": text}},
            id="pair-below-its-parent-removed",
        ),
        pytest.param(
            "a: 1\nb: 2\n\n",
            lambda doc, text: (
                doc.__setitem__("a", {"q": [1, text]}),
                doc.__delitem__("b"),
            ),
            lambda text: {"a": {"q": [1, text]}},
            id="inside-a-new-collection",
        ),
    ],
)
def test_a_new_block_scalar_takes_no_blank_lines_of_a_removed_entry(
    src: str, edit, expected, text: str, line_break: str
):
    """A value set to a block scalar keeps its text when the entries below it go.

    The blank lines that stood below the removed entries are right below the
    new text then, and would read as line breaks of its own.
    """
    doc = yamlrocks.loads(src.replace("\n", line_break), option=RT)

    edit(doc, text)

    assert yamlrocks.loads(doc.to_yaml()) == expected(text)
    assert yamlrocks.loads(reemit.emit_from_tree(doc)) == expected(text)


@pytest.mark.parametrize("line_break", ["\n", "\r\n", "\r"], ids=["lf", "crlf", "cr"])
@pytest.mark.parametrize(
    ("src", "path", "stays"),
    [
        pytest.param(
            "k:\n  m:\n    a: |\n      t\n  # c\n        # d\n",
            ["k"],
            False,
            id="deeper-than-the-text",
        ),
        pytest.param(
            "k:\n  m:\n    a: |\n      t\n  # c\n      # d\nz: 1\n",
            ["k"],
            False,
            id="as-deep-as-the-text",
        ),
        pytest.param(
            "k:\n  m:\n    a: |\n      t\n  # c\n      \t# d\nz: 1\n",
            ["k"],
            True,
            id="behind-spaces-and-a-tab",
        ),
        pytest.param(
            "k:\n- m:\n    a: |\n      t\n# c\n        # d\n",
            ["k"],
            False,
            id="below-a-list-at-the-column-of-its-key",
        ),
    ],
)
def test_a_removed_closing_comment_leaves_the_text_above_it_alone(
    src: str, path: list, stays: bool, line_break: str
):
    """A block scalar keeps its text when the comment that closed it off is removed.

    A comment line below the removed one that stays is right below the text
    then, and indented far enough to read as a line of it: the one behind a
    tab is the next entry's. One that is indented below the removed comment
    with spaces alone belongs with it, and goes with it.
    """
    source = src.replace("\n", line_break)
    doc = yamlrocks.loads(source, option=RT)
    node = doc.node
    for step in path:
        node = node[step]

    node.comment_after = None

    expected = yamlrocks.loads(source)
    for output in (doc.to_yaml(), reemit.emit_from_tree(doc)):
        assert yamlrocks.loads(output) == expected
        assert b"# c" not in output
        assert (b"# d" in output) is stays


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"? k\n: # c\n    m: 1\n   # d\n", id="mapping"),
        pytest.param(b"? k\n: # c\n    - 1\n   # d\n", id="list"),
        pytest.param(b"? k\n: # c\n    x\n   # d\n", id="text"),
        pytest.param(b"? k\n: # c\n    m: 1\n  # d\n", id="comment-at-the-text"),
        pytest.param(b"? k\n: # c\n    m: 1\n\n   # d\n", id="below-a-blank-line"),
        pytest.param(b"- ? k\n  : # c\n      m: 1\n    # d\n", id="in-a-list-item"),
    ],
)
@pytest.mark.parametrize("text", ["one\ntwo\n", "x\n\n"])
def test_a_text_set_behind_a_commented_colon_leaves_the_comment_below_it_out(
    source: bytes, text: str
) -> None:
    """A text over several lines set there does not take in the comment below it."""
    doc = yamlrocks.loads(source, option=RT)
    holder = doc[0] if source.startswith(b"-") else doc

    holder["k"] = text

    output = reemit.emit_both_ways(doc)
    assert yamlrocks.loads(output) == doc.to_dict()
    assert output.count(b"# c") == 1
    assert output.count(b"# d") == 1


@pytest.mark.parametrize("value", [[1], {"a": 1}, "x"], ids=["list", "mapping", "text"])
@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"? k\n: # c\n    m: 1\n", id="on-the-colon"),
        pytest.param(b"? k\n# h\n: # c\n    m: 1\n", id="above-and-on-the-colon"),
    ],
)
def test_a_comment_on_the_colon_of_an_explicit_key_is_written_once(
    source: bytes, value: object
) -> None:
    """A value set behind a commented `:` does not bring that comment a second time."""
    doc = yamlrocks.loads(source, option=RT)

    doc["k"] = value

    output = reemit.emit_both_ways(doc)
    assert yamlrocks.loads(output) == {"k": value}
    assert output.count(b"# c") == 1
    assert output.count(b"# h") == source.count(b"# h")


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"a:\n  # h\n  |+\n    t\n\nb: 1\n\n   # d\n",
            {"a": "t\n\n", "b": "t\n\n"},
            id="kept-line-breaks-above-a-blank-line",
        ),
        pytest.param(
            b"a:\n  # h\n  |\n    t\nb: 1\n\n      \n",
            {"a": "t\n", "b": "t\n"},
            id="line-of-blanks-further-in",
        ),
        pytest.param(
            b"a:\n  # h\n  |\n    t\nb:\n    m: 1\n   # d\n",
            {"a": "t\n", "b": "t\n"},
            id="comment-further-in",
        ),
        pytest.param(
            b"a:\n  # h\n  |+\n    t\n\nb: 1",
            {"a": "t\n\n", "b": "t\n\n"},
            id="kept-line-breaks-at-the-end-of-a-file-without-one",
        ),
        pytest.param(
            b"a:\n  # h\n  m: |+\n    t\n\nb: 1",
            {"a": {"m": "t\n\n"}, "b": {"m": "t\n\n"}},
            id="in-a-mapping-at-the-end-of-a-file-without-a-line-break",
        ),
        pytest.param(
            b"a:\n  # h\n  |-\n    t\nb: 1",
            {"a": "t", "b": "t"},
            id="stripped-at-the-end-of-a-file-without-a-line-break",
        ),
    ],
)
def test_a_copied_block_scalar_does_not_read_on_into_the_lines_below(
    source: bytes, expected: dict
) -> None:
    """A copy that brings comment lines above it still ends where its text ends."""
    doc = yamlrocks.loads(source, option=RT)

    doc["b"] = doc.node["a"]

    output = reemit.emit_both_ways(doc)
    assert yamlrocks.loads(output) == expected


@pytest.mark.parametrize("line_break", [b"\n", b"\r\n"], ids=["lf", "crlf"])
@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"a: |\n  t\n # c\nb: 1\n", id="literal"),
        pytest.param(b"a: >\n  t\n  u\n\n # c\nb: 1\n", id="folded-above-a-blank-line"),
        pytest.param(b"a: |-\n    t\n   # c\nb: 1\n", id="stripped-further-in"),
        pytest.param(b"a: |+\n  t\n\n # c\nb: 1\n", id="kept-line-breaks"),
        pytest.param(b"a: |\n\n  t\n # c\nb: 1\n", id="text-below-a-blank-line"),
        pytest.param(b"a: |\n   t\n     deep\n  # c\nb: 1\n", id="deeper-last-line"),
        pytest.param(b"a: |\n  t\n # c\n  # d\nb: 1\n", id="two-comment-lines"),
        pytest.param(b"a: | # h\n  t\n # c\nb: 1\n", id="comment-on-the-header"),
        pytest.param(b"a: |\n  t\n # c\n", id="at-the-end-of-the-file"),
        pytest.param(b"- |\n  t\n # c\n- 2\n", id="in-a-list"),
        pytest.param(b"k:\n  a: |\n      t\n   # c\n  b: 1\n", id="nested"),
        pytest.param(b"k:\n  - |\n      t\n     # c\n  - 2\n", id="nested-list"),
        pytest.param(b"- a: |\n      t\n   # c\n  b: 1\n", id="mapping-in-a-list"),
        pytest.param(b"a: |2\n    t\n # c\nb: 1\n", id="indentation-indicator"),
        pytest.param(b"k:\n  a: >2-\n     t\n   # c\n  b: 1\n", id="nested-indicator"),
    ],
)
def test_a_comment_left_of_a_text_keeps_its_column(
    source: bytes, line_break: bytes
) -> None:
    """A comment line between the column of a block scalar and that of its text stays there on a rebuild."""
    source = source.replace(b"\n", line_break)
    doc = yamlrocks.loads(source, option=RT)

    assert "# c" not in repr(doc.to_dict())
    output = reemit.emit_from_tree(doc)
    assert output == source
    assert yamlrocks.loads(output) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"a: |2\n\n # c\nb: 1\n",
            b"a: |2\n\n# c\nb: 1\n",
            id="indentation-indicator-without-text",
        ),
    ],
)
def test_a_comment_left_of_a_text_without_a_line_moves_out(
    source: bytes, expected: bytes
) -> None:
    """Below a text without a line that shows its column, the comment still moves out."""
    doc = yamlrocks.loads(source, option=RT)

    output = reemit.emit_from_tree(doc)
    assert output == expected
    assert yamlrocks.loads(output) == doc.to_dict()


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"a: |\n  t\n  # c\nb: 1\n", id="at-the-column-of-the-text"),
        pytest.param(b"a: |\n  t\n    # c\nb: 1\n", id="further-in"),
        pytest.param(b"a: |\n\n # c\nb: 1\n", id="first-line-of-the-text"),
    ],
)
def test_a_comment_like_line_of_a_text_stays_text(source: bytes) -> None:
    """A `#` line at the column of a block scalar's text or further in is text, and is written as such."""
    doc = yamlrocks.loads(source, option=RT)

    assert "# c" in doc["a"]
    assert reemit.emit_from_tree(doc) == source
