"""Round-trip edge cases, inspired by ruamel.yaml's round-trip test suite.

ruamel.yaml is the reference for comment- and formatting-preserving round-trips.
These cases stress the tricky scenarios its suite covers - comments in unusual
positions, blank lines, anchors and merge keys, flow collections, multiple
documents, and every scalar style - and assert yamlrocks reproduces them
**byte-for-byte** when the document is not modified.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

import pytest

import reemit
import yamlrocks

if TYPE_CHECKING:
    import pathlib
    from collections.abc import Callable

RT = yamlrocks.OPT_ROUND_TRIP


def rt(src: str) -> str:
    """Round-trip a string and return the emitted text."""
    return yamlrocks.loads(src.encode(), option=RT).to_yaml().decode()


def assert_identical(src: str) -> None:
    """Assert an unmodified round-trip is byte-for-byte identical."""
    assert yamlrocks.loads(src.encode(), option=RT).to_yaml() == src.encode()


# -- Comments in many positions ----------------------------------------------


@pytest.mark.parametrize(
    "src",
    [
        "# only a comment\n",
        "# leading\nkey: value\n",
        "key: value  # inline\n",
        "key: value\n# trailing\n",
        "a: 1\n# between a and b\nb: 2\n",
        "# c1\n# c2\n# c3\nkey: value\n",
        "list:\n  - a # first\n  - b # second\n",
        "map:\n  # about x\n  x: 1\n  # about y\n  y: 2\n",
        "outer:\n  inner:\n    # deep comment\n    deepest: 1\n",
        "key: value\n\n\n# comment after blank lines\n",
    ],
)
def test_comment_positions_byte_identical(src):
    """Comments in assorted positions survive a round-trip exactly."""
    assert_identical(src)


# -- Blank line preservation -------------------------------------------------


@pytest.mark.parametrize(
    "src",
    [
        "a: 1\n\nb: 2\n",
        "a: 1\n\n\n\nb: 2\n",
        "first:\n  x: 1\n\n  y: 2\n",
        "\n\nkey: value\n",
        "section1:\n  a: 1\n\nsection2:\n  b: 2\n",
    ],
)
def test_blank_lines_byte_identical(src):
    """Blank lines between entries are preserved exactly."""
    assert_identical(src)


# -- Anchors, aliases, merge keys --------------------------------------------


def test_anchor_names_preserved():
    """Anchor and alias names are kept verbatim on round-trip."""
    src = "defaults: &defaults\n  a: 1\nprod:\n  <<: *defaults\n  b: 2\n"
    assert_identical(src)


def test_merge_key_round_trips_source():
    """A merge key is preserved literally in round-trip mode."""
    src = "base: &b\n  x: 1\nderived:\n  <<: *b\n  y: 2\n"
    out = rt(src)
    assert "<<: *b" in out
    assert out == src


# -- Flow collections --------------------------------------------------------


@pytest.mark.parametrize(
    "src",
    [
        "flow: {a: 1, b: 2}\n",
        "list: [1, 2, 3]\n",
        "nested: {x: [1, 2], y: {z: 3}}\n",
        "spaced: {a: 1,  b: 2,   c: 3}\n",
        "empty_map: {}\nempty_list: []\n",
        "flow_comment: [1, 2]  # a list\n",
    ],
)
def test_flow_collections_byte_identical(src):
    """Flow-style collections keep their exact spacing and layout."""
    assert_identical(src)


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        ("[a: 1, b: 2]", [{"a": 1}, {"b": 2}]),
        ("[a: 1]", [{"a": 1}]),
        ("[plain, a: 1, last]", ["plain", {"a": 1}, "last"]),
        ("{a: [x: 1, y: 2]}", {"a": [{"x": 1}, {"y": 2}]}),
        ("[? a : b]", [{"a": "b"}]),
    ],
)
def test_flow_implicit_pairs_preserve_structure(src, expected):
    """A flow single-pair mapping (`[a: 1]` is `[{a: 1}]`) survives round-trip.

    The composer used to drop these entirely (the bare `Key` event looked like a
    terminator), corrupting the annotated and round-trip trees into empty or flat
    lists while the source cache hid it from `to_yaml`.
    """
    assert yamlrocks.loads(src) == expected
    assert yamlrocks.loads(src, option=RT).to_dict() == expected
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED) == expected
    assert_identical(src + "\n")


# -- Scalar styles -----------------------------------------------------------


@pytest.mark.parametrize(
    "src",
    [
        "single: 'quoted'\n",
        'double: "quoted"\n',
        "plain: unquoted\n",
        "literal: |\n  line one\n  line two\n",
        "folded: >\n  folded\n  text\n",
        "literal_strip: |-\n  no trailing newline\n",
        "literal_keep: |+\n  keep\n\n\n",
        'quoted_special: "a: b # c"\n',
        "single_with_quote: 'it''s'\n",
    ],
)
def test_scalar_styles_byte_identical(src):
    """Every scalar style is reproduced exactly on round-trip."""
    assert_identical(src)


# -- Multiple documents ------------------------------------------------------


@pytest.mark.parametrize(
    "src",
    [
        "---\na: 1\n---\nb: 2\n",
        "# doc 1\n---\na: 1\n# doc 2\n---\nb: 2\n",
        "---\nfirst: 1\n...\n---\nsecond: 2\n",
    ],
)
def test_multi_document_byte_identical(src):
    """Multi-document streams (and their markers) round-trip exactly."""
    assert_identical(src)


# -- Indentation variations --------------------------------------------------


@pytest.mark.parametrize(
    "src",
    [
        "a:\n    b:\n        c: 1\n",  # 4-space indent
        "list:\n- a\n- b\n",  # sequence at key indent
        "list:\n  - a\n  - b\n",  # sequence indented
        "mixed:\n  - name: x\n    value: 1\n  - name: y\n    value: 2\n",
    ],
)
def test_indentation_byte_identical(src):
    """The document's own indentation is preserved, not normalized."""
    assert_identical(src)


# -- Editing keeps the rest intact -------------------------------------------


def test_edit_one_value_keeps_comments_and_layout():
    """Editing a single value preserves surrounding comments and structure."""
    src = (
        "# Application configuration\n"
        "name: my-app  # the app name\n"
        "\n"
        "database:\n"
        "  host: localhost  # db host\n"
        "  port: 5432\n"
    )
    doc = yamlrocks.loads(src.encode(), option=RT)
    doc["database"]["port"] = 5433
    out = reemit.emit_both_ways(doc).decode()
    assert "# Application configuration" in out
    assert "# the app name" in out
    assert "# db host" in out
    assert "port: 5433" in out


def test_edit_preserves_foot_comment():
    """Replacing a mapping value keeps a following (foot) comment."""
    doc = yamlrocks.loads(b"a: 1\n\n# foot\nb: 2\n", option=RT)
    doc["a"] = 99
    assert b"# foot" in yamlrocks.dumps(doc)


def test_explicit_question_mark_key_survives_edit():
    """An author's explicit `? key` survives a re-emit after an unrelated edit."""
    doc = yamlrocks.loads(b"? explicit\n: value\nother: 1\n", option=RT)
    doc["other"] = 2
    assert reemit.emit_both_ways(doc) == b"? explicit\n: value\nother: 2\n"


def test_implicit_key_does_not_gain_question_mark_on_edit():
    """An ordinary implicit key must not sprout a `?` when the document is edited."""
    doc = yamlrocks.loads(b"a: 1\nother: 1\n", option=RT)
    doc["other"] = 2
    assert reemit.emit_both_ways(doc) == b"a: 1\nother: 2\n"


def test_edit_preserves_sequence_item_comment():
    """Replacing a sequence item keeps the comment attached to it."""
    doc = yamlrocks.loads(b"- one  # first\n- two\n", option=RT)
    doc[0] = "ONE"
    assert b"# first" in yamlrocks.dumps(doc)


def test_edit_preserves_inline_comment_spacing_and_padding():
    """Editing a value keeps the alignment around it: the gap after the key's
    colon and the run of spaces before the inline `#` are both carried over, so
    only the value itself changes."""
    doc = yamlrocks.loads(b"port:    8080    # the listen port\nname: app\n", option=RT)
    doc["port"] = 9090
    assert (
        reemit.emit_both_ways(doc) == b"port:    9090    # the listen port\nname: app\n"
    )


@pytest.mark.parametrize(
    ("src", "edited"),
    [
        (b"k : 1\nb: 2\n", b"k: 1\nb: 3\n"),
        (b"!t k : 1\nb: 2\n", b"!t k: 1\nb: 3\n"),
        (b"&a k : 1\nb: 2\n", b"&a k: 1\nb: 3\n"),
        (b"!include leaf.yaml : 1\nb: 2\n", b"!include leaf.yaml: 1\nb: 3\n"),
        (b"k :   1\nb: 2\n", b"k:   1\nb: 3\n"),
        (b'"k":   1\nb: 2\n', b'"k":   1\nb: 3\n'),
    ],
    ids=["plain", "tagged", "anchored", "include", "padded", "quoted"],
)
def test_edit_measures_the_value_gap_from_the_colon(src, edited):
    """The gap kept after a key's colon is the one written after it, not the space in front of it."""
    doc = yamlrocks.loads(src, option=RT)
    doc["b"] = 3
    assert reemit.emit_from_tree(doc) == edited


def test_set_comment_via_api_uses_single_space():
    """A comment written through the API has no original spacing to keep, so it
    emits with a single space before the `#` (the one normalization)."""
    doc = yamlrocks.loads(b"a: 1\n", option=RT)
    doc.node["a"].comment = "added"
    assert doc.to_yaml() == b"a: 1 # added\n"


# -- The round-trip composer rejects malformed block structure --------------
# Mis-indented input that puts a block collection in mapping-key position, or a
# bare key with no `:`, is invalid YAML. The fast decoder (and PyYAML) reject it;
# the composer must too, rather than silently composing a nonsense complex key.


@pytest.mark.parametrize(
    "src",
    [
        b"deps:\n  - a: 1\n  b: 2\n",  # `b:` dedents to the dash column
        b"x:\n  - 1\n  k: 2\n",
    ],
)
def test_round_trip_rejects_block_collection_as_key(src):
    """A block collection reaching mapping-key position is rejected in round-trip
    mode, matching the fast path."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="cannot be a mapping key"):
        yamlrocks.loads(src, option=RT)


def test_round_trip_rejects_missing_colon():
    """A bare scalar key with no `:` in a block mapping is rejected in round-trip
    mode, matching the fast path."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="expected ':'"):
        yamlrocks.loads(b"a: 1\nbare\n", option=RT)


@pytest.mark.parametrize("src", [b"? [a, b]\n: c\n", b"{a, b}\n", b"[a: b]\n"])
def test_round_trip_keeps_valid_complex_and_flow_keys(src):
    """The validity check must not reject legitimate explicit `?` complex keys or
    flow mappings with bare keys; those still compose and round-trip."""
    assert yamlrocks.loads(src, option=RT).to_yaml() == src


# -- Editing a document quotes the edit by the document's schema --------------
# A scalar assigned into a round-trip document loaded under YAML 1.1 is quoted by
# 1.1's rules, so it stays the type it reads as. (Unmodified nodes keep their
# original text; only the edited value is re-quoted.)


@pytest.mark.parametrize("value", ["y", "10:20:30", "_5"])
def test_edit_in_a_1_1_document_is_quoted_1_1_safely(value):
    """An edit into a 1.1-loaded document is quoted so it re-reads as a string under 1.1."""
    doc = yamlrocks.loads(b"k: hello\n", option=RT | yamlrocks.OPT_YAML_1_1)
    doc["k"] = value
    out = reemit.emit_both_ways(doc)
    assert b'"' in out
    assert yamlrocks.loads(out, option=yamlrocks.OPT_YAML_1_1) == {"k": value}


def test_edit_in_a_default_document_stays_bare():
    """The same edit in a 1.2 document stays unquoted (1.2 reads `y` as a string)."""
    doc = yamlrocks.loads(b"k: hello\n", option=RT)
    doc["k"] = "y"
    assert reemit.emit_both_ways(doc) == b"k: y\n"


# -- Round-trip projection resolves under the document's loaded schema --------
# to_dict()/view access/walk() type scalars with the schema the document was
# loaded under, matching the fast loads() path, instead of always 1.2.


def test_round_trip_to_dict_resolves_under_the_loaded_1_1_schema():
    """Round-trip to_dict() under OPT_YAML_1_1 matches the fast path; default 1.2 keeps these scalars as strings."""
    src = b"a: yes\nb: 0777\nc: plain\n"
    fast = yamlrocks.loads(src, option=yamlrocks.OPT_YAML_1_1)
    rt = yamlrocks.loads(src, option=RT | yamlrocks.OPT_YAML_1_1).to_dict()
    assert rt == fast == {"a": True, "b": 511, "c": "plain"}
    assert yamlrocks.loads(src, option=RT).to_dict() == {
        "a": "yes",
        "b": "0777",
        "c": "plain",
    }


def test_round_trip_view_and_walk_resolve_under_1_1():
    """A nested view value and walk() honor the loaded 1.1 schema too."""
    doc = yamlrocks.loads(b"m:\n  k: yes\n", option=RT | yamlrocks.OPT_YAML_1_1)
    assert doc["m"]["k"] is True
    assert list(doc.walk()) == [(("m", "k"), True)]


def test_round_trip_access_matches_the_resolved_key_under_1_1():
    """Indexed access matches the resolved mapping key (a `yes:` key is `True`), so it stays consistent with keys()/walk()."""
    doc = yamlrocks.loads(b"yes: 1\nplain: 2\n", option=RT | yamlrocks.OPT_YAML_1_1)
    resolved_keys = list(doc.keys())
    assert resolved_keys == [True, "plain"]
    assert doc[True] == 1  # resolved key
    assert [doc[k] for k in resolved_keys] == [
        1,
        2,
    ]  # keys() round-trips through access
    with pytest.raises(KeyError):
        doc["yes"]  # the lexeme is not the key under 1.1


def test_round_trip_default_access_uses_the_string_key():
    """Under the 1.2 default the same key stays the string `yes`, so `doc['yes']` works."""
    doc = yamlrocks.loads(b"yes: 1\n", option=RT)
    assert list(doc.keys()) == ["yes"]
    assert doc["yes"] == 1


def test_round_trip_assign_by_resolved_key_updates_the_entry():
    """Assigning by the resolved key updates the matching entry in place; a new bool key emits a bool scalar."""
    doc = yamlrocks.loads(b"yes: 1\n", option=RT | yamlrocks.OPT_YAML_1_1)
    doc[True] = 9
    # The existing entry is updated, with its key as written.
    assert reemit.emit_both_ways(doc) == b"yes: 9\n"
    doc[False] = 7  # a new bool key
    assert yamlrocks.loads(doc.to_yaml(), option=yamlrocks.OPT_YAML_1_1) == {
        True: 9,
        False: 7,
    }


@pytest.mark.parametrize(
    "value",
    ["x,y", "arr[0]", "has, comma", "k: v", "a{b}c", "trailing:"],
)
def test_edit_into_flow_collection_quotes_indicators(value):
    """A value assigned into a flow collection (`[...]`/`{...}`) that contains a
    flow indicator (`,[]{}` or `: `) is quoted, so it round-trips as one string
    instead of splitting the entry or breaking the parse."""
    doc = yamlrocks.loads(b"seq: [1, 2]\nmap: {x: 1}\n", option=RT)
    doc["seq"][0] = value
    doc["map"]["x"] = value
    out = reemit.emit_both_ways(doc)
    reloaded = yamlrocks.loads(out)
    assert reloaded == {"seq": [value, 2], "map": {"x": value}}


# -- A file without a line break at its end ----------------------------------


LINE_BREAKS = [
    pytest.param("\n", id="lf"),
    pytest.param("\r\n", id="crlf"),
    pytest.param("\r", id="cr"),
]


@pytest.mark.parametrize("line_break", LINE_BREAKS)
@pytest.mark.parametrize(
    "src",
    [
        pytest.param("a: 1\nb: 2", id="mapping"),
        pytest.param("- 1\n- 2", id="sequence"),
        pytest.param("a: 1\nb: {x: 1, y: [2]}", id="flow"),
        pytest.param("a: 1\nb:\n  x: 1", id="nested"),
        pytest.param("a: 1\nb:", id="empty-value"),
        pytest.param("a: 1\nb: 2\n# end", id="comment-line"),
        pytest.param("a: 1\nb: 2  # end", id="inline-comment"),
        pytest.param("a: |\n  t\n# end", id="comment-below-a-block-scalar"),
        pytest.param("a: 1\nb: |\n  t\n  u", id="literal-clip"),
        pytest.param("a: 1\nb: |-\n  t\n  u", id="literal-strip"),
        pytest.param("a: 1\nb: |+\n  t\n  u", id="literal-keep"),
        pytest.param("a: 1\nb: >\n  t\n  u", id="folded"),
        pytest.param("a: 1\n---\nb: 2", id="two-documents"),
        pytest.param("a: 1\n---\n# end", id="empty-document-last"),
    ],
)
def test_a_rebuild_keeps_a_missing_last_line_break(src: str, line_break: str) -> None:
    """A stream that ends without a line break is rebuilt without one."""
    source = src.replace("\n", line_break).encode()
    doc = yamlrocks.loads(source, option=RT)
    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize("line_break", LINE_BREAKS)
@pytest.mark.parametrize(
    ("src", "edit", "expected"),
    [
        pytest.param(
            "a: 1\nb: 2",
            lambda doc: doc.__setitem__("b", 3),
            "a: 1\nb: 3",
            id="change-the-last-value",
        ),
        pytest.param(
            "a: 1\nb: 2",
            lambda doc: doc.__setitem__("c", 3),
            "a: 1\nb: 2\nc: 3",
            id="add-a-key",
        ),
        pytest.param(
            "- 1\n- 2",
            lambda doc: doc.append(3),
            "- 1\n- 2\n- 3",
            id="append-an-item",
        ),
        pytest.param(
            "a: 1\nb: 2",
            lambda doc: doc.__delitem__("b"),
            "a: 1",
            id="delete-the-last-key",
        ),
        pytest.param(
            "a: 1\n\nb: 2",
            lambda doc: doc.__delitem__("b"),
            "a: 1",
            id="delete-the-last-key-below-a-blank-line",
        ),
        pytest.param(
            "- 1\n- 2", lambda doc: doc.pop(), "- 1", id="delete-the-last-item"
        ),
        pytest.param(
            "a: 1\nb: 2",
            lambda doc: doc.__setitem__("b", {"x": 1}),
            "a: 1\nb:\n  x: 1",
            id="replace-with-a-mapping",
        ),
        pytest.param(
            "a: 1\nb: 2",
            lambda doc: doc.__setitem__("b", "x\ny"),
            "a: 1\nb: |-\n  x\n  y",
            id="replace-with-a-stripped-block",
        ),
        pytest.param(
            "a: 1\nb: 2",
            lambda doc: setattr(doc.node["a"], "comment", "n"),
            "a: 1 # n\nb: 2",
            id="comment-an-earlier-value",
        ),
        pytest.param(
            "a: 1\nb: 2",
            lambda doc: setattr(doc.node["b"], "comment", "n"),
            "a: 1\nb: 2 # n",
            id="comment-the-last-value",
        ),
        pytest.param(
            "a: 1\nb: |\n  t",
            lambda doc: setattr(doc.node["b"], "comment", "n"),
            "a: 1\nb: | # n\n  t",
            id="comment-the-last-block",
        ),
        pytest.param(
            "a: 1\n---\nb: 2",
            lambda doc: doc[1].__setitem__("b", 3),
            "a: 1\n---\nb: 3",
            id="edit-the-last-document",
        ),
        pytest.param(
            "a: 1\n---\nb: 2",
            lambda doc: doc.__delitem__(1),
            "a: 1",
            id="delete-the-last-document",
        ),
    ],
)
def test_an_edit_keeps_a_missing_last_line_break(
    src: str, edit: Callable[[Any], Any], expected: str, line_break: str
) -> None:
    """An edited stream that ended without a line break still does, however it is written."""
    # A first comment, so each source has a line break to follow.
    source = f"# top\n{src}".replace("\n", line_break).encode()
    doc = yamlrocks.loads(source, option=RT)
    edit(doc)

    output = reemit.emit_both_ways(doc)
    assert output == f"# top\n{expected}".replace("\n", line_break).encode()
    assert yamlrocks.loads(output, option=RT).to_dict() == doc.to_dict()


@pytest.mark.parametrize("line_break", LINE_BREAKS)
@pytest.mark.parametrize(
    ("src", "edit", "expected"),
    [
        pytest.param(
            "a: 1\nb: 2",
            lambda doc: doc.__setitem__("b", "x\ny\n"),
            "a: 1\nb: |\n  x\n  y\n",
            id="new-clipped-block",
        ),
        pytest.param(
            "a: 1\nb: 2",
            lambda doc: doc.__setitem__("b", "x\n\n"),
            "a: 1\nb: |+\n  x\n\n",
            id="new-kept-block",
        ),
        pytest.param(
            "a: 1\nb: 2",
            lambda doc: doc.__setitem__("b", {"x": "x\ny\n"}),
            "a: 1\nb:\n  x: |\n    x\n    y\n",
            id="new-block-in-a-mapping",
        ),
        pytest.param(
            "a: |\n  t\nb: 2",
            lambda doc: doc.__delitem__("b"),
            "a: |\n  t\n",
            id="clipped-block-now-last",
        ),
        pytest.param(
            "a: |+\n  t\n\nb: 2",
            lambda doc: doc.__delitem__("b"),
            "a: |+\n  t\n\n",
            id="kept-block-now-last",
        ),
    ],
)
def test_a_block_scalar_keeps_its_own_last_line_break(
    src: str, edit: Callable[[Any], Any], expected: str, line_break: str
) -> None:
    """A last line break that is part of a block scalar's value is never dropped."""
    doc = yamlrocks.loads(src.replace("\n", line_break).encode(), option=RT)
    edit(doc)

    output = reemit.emit_both_ways(doc)
    assert output == expected.replace("\n", line_break).encode()
    assert yamlrocks.loads(output) == doc.to_dict()


def test_a_block_scalar_key_keeps_its_last_line_break() -> None:
    """A key that ends the output in place, its `:` left out, keeps the line break of its text."""
    doc = yamlrocks.loads(b"a:\n  ? |\n    t\nb: 2", option=RT)
    del doc["b"]
    assert doc.to_yaml() == b"a:\n  ? |\n    t\n"
    # A rebuild writes the `:`, which ends in none.
    assert reemit.emit_from_tree(doc) == b"a:\n  ? |\n    t\n  :"


def test_a_document_of_load_all_ends_like_its_part_of_the_stream() -> None:
    """Only the last document of a stream can end without a line break."""
    first, last = yamlrocks.loads_all(b"a: 1\n---\nb: 2", option=RT)
    assert reemit.emit_from_tree(first) == b"a: 1\n"
    assert reemit.emit_from_tree(last) == b"---\nb: 2"

    first["c"] = 3
    last["c"] = 3
    assert reemit.emit_both_ways(first) == b"a: 1\nc: 3\n"
    assert reemit.emit_both_ways(last) == b"---\nb: 2\nc: 3"


@pytest.mark.parametrize(
    ("src", "edit"),
    [
        pytest.param(
            b'a: "x\n  y\\n\\n"',
            lambda doc: setattr(doc.node["a"], "style", "literal"),
            id="quoted-text-restyled-to-a-block",
        ),
        pytest.param(
            b"a:\n ? |+\n  :\nb: 2",
            lambda doc: doc.__delitem__("b"),
            id="block-key-whose-text-is-a-colon",
        ),
        pytest.param(
            b"? |\n  : x\n:\nb: 2",
            lambda doc: doc.__delitem__("b"),
            id="block-key-whose-text-starts-with-a-colon",
        ),
        pytest.param(
            b"a:\n ? >+\n  alpha\n  :\nb: 2",
            lambda doc: doc.__delitem__("b"),
            id="folded-block-key-with-a-colon-on-its-last-line",
        ),
        pytest.param(
            b"a:\n ? - |+\n    :\nb: 2",
            lambda doc: doc.__delitem__("b"),
            id="list-key-that-ends-in-a-block-with-a-colon",
        ),
        pytest.param(
            b"a:\n ? k: |+\n     :\nb: 2",
            lambda doc: doc.__delitem__("b"),
            id="mapping-key-that-ends-in-a-block-with-a-colon",
        ),
    ],
)
def test_a_missing_last_line_break_never_costs_a_value_its_own(
    src: bytes, edit: Callable[[Any], None]
) -> None:
    """A line break that is part of the last value stays, on both output paths."""
    doc = yamlrocks.loads(src, option=RT)
    edit(doc)
    expected = doc.to_dict()

    assert yamlrocks.loads(doc.to_yaml()) == expected
    assert yamlrocks.loads(reemit.emit_from_tree(doc)) == expected


def test_a_commented_colon_below_a_block_key_ends_a_file_without_a_line_break() -> None:
    """The `:` of an explicit key with a comment behind it is no text of the key."""
    source = b"? |\n  text\n: # end"
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


# -- Blank lines at the end of a file ----------------------------------------


@pytest.mark.parametrize("line_break", LINE_BREAKS)
@pytest.mark.parametrize(
    "src",
    [
        pytest.param("a: 1\n\n", id="one-blank-line"),
        pytest.param("a: 1\n\n\n\n", id="three-blank-lines"),
        pytest.param("a: 1\n  \n", id="blanks-on-the-line"),
        pytest.param("a: 1\n\t\n\n", id="tab-on-the-line"),
        pytest.param("a: 1\n\n  ", id="blanks-without-a-line-break"),
        pytest.param("a: 1\n# end\n\n", id="below-a-comment"),
        pytest.param("a: 1 # end\n\n", id="below-an-inline-comment"),
        pytest.param("a:\n  - 1\n\n\n", id="below-a-nested-list"),
        pytest.param("[1, 2]\n\n", id="below-a-flow-list"),
        pytest.param("a:\n\n", id="below-an-empty-value"),
        pytest.param("a: 1\n---\nb: 2\n\n", id="below-the-last-document"),
        pytest.param("a: |\n  t\n\n", id="below-a-clipped-block"),
        pytest.param("a: |-\n  t\n\n\n", id="below-a-stripped-block"),
        pytest.param("a: |+\n  t\n\n", id="in-a-kept-block"),
    ],
)
def test_a_rebuild_keeps_the_blank_lines_at_the_end(src: str, line_break: str) -> None:
    """The blank lines a stream ends in are rebuilt as they were written."""
    source = src.replace("\n", line_break).encode()
    doc = yamlrocks.loads(source, option=RT)
    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize("line_break", LINE_BREAKS)
@pytest.mark.parametrize("ending", ["\n\n\n", "\n  \n", "\n# end\n\n"])
@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda doc: doc.__setitem__("b", 3), "a: 1\nb: 3", id="change-the-last"
        ),
        pytest.param(
            lambda doc: doc.__setitem__("c", 3), "a: 1\nb: 2\nc: 3", id="add-a-key"
        ),
        pytest.param(lambda doc: doc.__delitem__("b"), "a: 1", id="delete-the-last"),
        pytest.param(
            lambda doc: doc.__setitem__("b", {"x": 1}),
            "a: 1\nb:\n  x: 1",
            id="replace-with-a-mapping",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["a"], "comment", "n"),
            "a: 1 # n\nb: 2",
            id="comment-an-earlier-value",
        ),
    ],
)
def test_an_edit_keeps_the_blank_lines_at_the_end(
    edit: Callable[[Any], None], expected: str, ending: str, line_break: str
) -> None:
    """An edit leaves the blank lines at the end of the file, on both output paths."""
    source = ("a: 1\nb: 2" + ending).replace("\n", line_break).encode()
    doc = yamlrocks.loads(source, option=RT)

    edit(doc)

    wanted = (expected + ending).replace("\n", line_break).encode()
    assert reemit.emit_both_ways(doc) == wanted


@pytest.mark.parametrize(
    ("src", "value"),
    [
        pytest.param("a: 1\n\n\n", "x\ny\n", id="clipped-block-below-blank-lines"),
        pytest.param("a: 1\n\n\n", "x\n\n", id="kept-block-below-blank-lines"),
        pytest.param("a: 1\n\n  ", "x\ny", id="stripped-block-below-a-line-of-blanks"),
        pytest.param("a: 1\n  \n", "x\ny", id="stripped-block-below-blanks"),
    ],
)
def test_blank_lines_at_the_end_never_join_a_new_block_scalar(
    src: str, value: str
) -> None:
    """A block scalar added at the end reads back as it was set, on both output paths."""
    doc = yamlrocks.loads(src.encode(), option=RT)

    doc["z"] = value

    assert yamlrocks.loads(doc.to_yaml()) == {"a": 1, "z": value}
    assert yamlrocks.loads(reemit.emit_from_tree(doc)) == {"a": 1, "z": value}


def test_blank_lines_below_a_block_scalar_at_the_end_are_written_once() -> None:
    """A key added below a block scalar that ends the file leaves its blank lines as they are."""
    source = b"k:\n  a: |\n    t\n  \n"
    doc = yamlrocks.loads(source, option=RT)

    doc["k"]["z"] = 3

    assert reemit.emit_both_ways(doc) == b"k:\n  a: |\n    t\n  \n  z: 3\n"


# -- Blanks at the end of a line ---------------------------------------------


@pytest.mark.parametrize("line_break", LINE_BREAKS)
@pytest.mark.parametrize(
    "src",
    [
        # Behind a value.
        pytest.param("a: 1   \nb: 2\n", id="plain-value"),
        pytest.param("a: 1\t\nb: 2\n", id="tab"),
        pytest.param("a: 1 \t \nb: 2\n", id="spaces-and-tab"),
        pytest.param("a: 1  ", id="without-a-last-line-break"),
        pytest.param("a: 1  \n\nb: 2  \n\n\n", id="above-blank-lines"),
        pytest.param("a: 'x'  \nb: \"y\"\t\n", id="quoted-values"),
        pytest.param("a: ''  \nb: 2\n", id="empty-text"),
        pytest.param("a: one\n  two  \nb: 2\n", id="plain-over-lines"),
        pytest.param("a: 'one\n  two'  \nb: 2\n", id="single-quoted-over-lines"),
        pytest.param('a: "one\n  two"  \nb: 2\n', id="double-quoted-over-lines"),
        pytest.param("a: &x 1  \nb: *x  \n", id="anchored-value-and-alias"),
        pytest.param("a: [1, 2]  \nb: {c: 3}\t\n", id="flow-collections"),
        pytest.param("a:\n  1  \nb: 2\n", id="value-below-its-key"),
        pytest.param("- 1  \n- 'x'\t\n- [y]  \n", id="items"),
        pytest.param("- - 1  \n  - 2  \n- 3\n", id="items-of-a-compact-list"),
        pytest.param("- a: 1  \n  b: 2  \n", id="mapping-on-a-dash"),
        pytest.param("? a  \n: 1  \n", id="explicit-key"),
        pytest.param("1  \n", id="plain-root"),
        pytest.param("'x'\t\n", id="quoted-root"),
        pytest.param("[1, 2]  \n", id="flow-root"),
        # Behind an introducer.
        pytest.param("a:  \n  b: 1\nc: 2\n", id="key-of-a-mapping"),
        pytest.param("a:\t\n  - 1\nc: 2\n", id="tab-behind-a-key"),
        pytest.param("a:  \n- 1\nc: 2\n", id="key-of-a-flush-list"),
        pytest.param("a:  \n\n  b: 1\n", id="key-above-a-blank-line"),
        pytest.param("a:  \n  # n\n  b: 1\n", id="key-above-a-comment"),
        pytest.param("a:  \n  1  \nb: 2\n", id="key-of-a-scalar-below"),
        pytest.param("a:  \nb:  \n", id="keys-without-a-value"),
        pytest.param("-  \n  a: 1\n-  \n  - 2\n-  \n  3\n", id="bare-dashes"),
        pytest.param("- 1\n-  \n", id="dash-without-an-item"),
        pytest.param("a: &x  \n  b: 1\nc: !t  \n  - 2\n", id="properties"),
        pytest.param("a: !t &x  \n  b: 1\n", id="tag-and-anchor"),
        pytest.param("a: !t  \nb: &x  \n", id="properties-without-a-value"),
        pytest.param("- !t  \n  a: 1\n- &x  \n  - 2\n", id="properties-on-a-dash"),
        pytest.param("a:  \n  !t  \n  b: 1\n", id="properties-on-their-own-line"),
        pytest.param("!t  \na: 1\n", id="properties-above-a-root"),
        pytest.param("\ufeff!t  \na: 1\n", id="properties-above-a-root-with-a-bom"),
        pytest.param("? !t  \n: 1\n? &x\t\n: 2\n", id="properties-as-explicit-keys"),
        pytest.param("? a\n:  \n  - 1\n", id="value-of-an-explicit-key"),
        pytest.param(
            "? a\n: !<tag:example.com,2000:x#y>  \n  - 1\n",
            id="tag-with-a-hash-on-an-explicit-key",
        ),
        # Behind a comment.
        pytest.param("# h  \n# i\t\na: 1\n", id="comments-above"),
        pytest.param("#  \n# \n#\na: 1\n", id="comments-without-text"),
        pytest.param("a: 1 # n  \nb: 2\n", id="inline-comment"),
        pytest.param("a: 1 #  \nb: 2\n", id="inline-comment-without-text"),
        pytest.param("a: # n  \n  b: 1\n", id="comment-behind-a-key"),
        pytest.param("a: # n  \n  1  \nb: 2\n", id="comment-behind-a-key-and-value"),
        pytest.param("a: |  # n  \n  t\nb: 1\n", id="comment-behind-a-block-header"),
        pytest.param("a:\n  b: 1\n  # f  \nc: 2\n# g  \n", id="comments-below"),
        # Behind a document marker.
        pytest.param("---  \na: 1\n---\t\nb: 2\n", id="document-markers"),
    ],
)
def test_a_rebuild_keeps_the_blanks_at_line_ends(src: str, line_break: str) -> None:
    """The spaces and tabs a line ends in are rebuilt as they were written."""
    source = src.replace("\n", line_break).encode()
    doc = yamlrocks.loads(source, option=RT)
    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize("line_break", LINE_BREAKS)
@pytest.mark.parametrize(
    ("src", "edit", "expected"),
    [
        pytest.param(
            "a: 1  \nb: 2  \n",
            lambda doc: doc.__setitem__("a", 3),
            "a: 3  \nb: 2  \n",
            id="replace-a-value",
        ),
        pytest.param(
            "a: 1  \nb: 2  \n",
            lambda doc: doc.__setitem__("a", {"x": 1}),
            "a:\n  x: 1\nb: 2  \n",
            id="replace-a-value-with-a-mapping",
        ),
        pytest.param(
            "a: 1  \nb: 2  \n",
            lambda doc: doc.__setitem__("a", None),
            "a:\nb: 2  \n",
            id="replace-a-value-with-nothing",
        ),
        pytest.param(
            "a: 1  \nb: 2  \n",
            lambda doc: doc.__setitem__("c", 3),
            "a: 1  \nb: 2  \nc: 3\n",
            id="add-a-key",
        ),
        pytest.param(
            "a: 1  \nb: 2  \n",
            lambda doc: doc.__delitem__("a"),
            "b: 2  \n",
            id="delete-an-entry",
        ),
        pytest.param(
            "a: 1  \nb: 2  \n",
            lambda doc: setattr(doc.node["a"], "comment", "n"),
            "a: 1 # n\nb: 2  \n",
            id="set-a-comment",
        ),
        pytest.param(
            "a: 1  \nb: 2  \n",
            lambda doc: setattr(doc.node["a"], "anchor", "x"),
            "a: &x 1  \nb: 2  \n",
            id="set-an-anchor",
        ),
        pytest.param(
            "a: x  \nb: 2\n",
            lambda doc: setattr(doc.node["a"], "style", "double"),
            'a: "x"  \nb: 2\n',
            id="restyle-a-value",
        ),
        pytest.param(
            "a: x  \nb: 2\n",
            lambda doc: setattr(doc.node["a"], "style", "literal"),
            "a: |-\n  x\nb: 2\n",
            id="restyle-a-value-as-a-block",
        ),
        pytest.param(
            "a: 1 # n  \nb: 2\n",
            lambda doc: doc.__setitem__("a", 3),
            "a: 3 # n  \nb: 2\n",
            id="replace-a-commented-value",
        ),
        pytest.param(
            "a: 1 # n  \nb: 2\n",
            lambda doc: setattr(doc.node["a"], "comment", "m"),
            "a: 1 # m\nb: 2\n",
            id="change-a-comment",
        ),
        pytest.param(
            "a: 1 # n  \nb: 2\n",
            lambda doc: setattr(doc.node["a"], "comment", None),
            "a: 1\nb: 2\n",
            id="remove-a-comment",
        ),
        pytest.param(
            "# h  \na: 1\nb: 2\n",
            lambda doc: setattr(doc.node["a"], "comment_before", "i"),
            "# i\na: 1\nb: 2\n",
            id="change-a-comment-above",
        ),
        pytest.param(
            "a:  \n  x: 1\nb: 2\n",
            lambda doc: doc.__setitem__("a", {"y": 2}),
            "a:  \n  y: 2\nb: 2\n",
            id="replace-a-mapping",
        ),
        pytest.param(
            "a:  \n  x: 1\nb: 2\n",
            lambda doc: doc.__setitem__("a", 3),
            "a: 3\nb: 2\n",
            id="replace-a-mapping-with-a-value",
        ),
        pytest.param(
            "a:  \n  x: 1\nb: 2\n",
            lambda doc: setattr(doc.node["a"], "comment", "n"),
            "a: # n\n  x: 1\nb: 2\n",
            id="set-a-comment-behind-a-key",
        ),
        pytest.param(
            "a: !t  \n  x: 1\nb: 2\n",
            lambda doc: setattr(doc.node["a"], "tag", None),
            "a:  \n  x: 1\nb: 2\n",
            id="remove-a-tag",
        ),
        pytest.param(
            "a:  \nb: 2\n",
            lambda doc: setattr(doc.node["a"], "tag", "!t"),
            "a: !t\nb: 2\n",
            id="set-a-tag-on-an-empty-value",
        ),
        pytest.param(
            "a:  \nb: 2\n",
            lambda doc: doc.__setitem__("a", 3),
            "a: 3\nb: 2\n",
            id="fill-an-empty-value",
        ),
        pytest.param(
            "-  \n- [1]  \n",
            lambda doc: doc.__setitem__(0, {"x": 1}),
            "- x: 1\n- [1]  \n",
            id="fill-an-empty-item",
        ),
        pytest.param(
            "a: [1]  \nb: 2\n",
            lambda doc: doc["a"].append(2),
            "a: [1, 2]  \nb: 2\n",
            id="append-to-a-flow-list",
        ),
    ],
)
def test_an_edit_and_the_blanks_at_line_ends(
    src: str, edit: Callable[[Any], None], expected: str, line_break: str
) -> None:
    """The blanks behind a value go with it, and all others stay, on both output paths."""
    doc = yamlrocks.loads(src.replace("\n", line_break).encode(), option=RT)

    edit(doc)

    wanted = expected.replace("\n", line_break).encode()
    assert reemit.emit_both_ways(doc) == wanted


def test_a_detached_alias_keeps_the_blanks_of_its_own_line() -> None:
    """A copy that takes the place of an alias ends its line as the alias did."""
    doc = yamlrocks.loads(b"a: &x 1  \nb: *x\t\n", option=RT)

    doc.node["b"].detach()

    assert reemit.emit_both_ways(doc) == b"a: &x 1  \nb: 1\t\n"


def test_a_detached_alias_leaves_the_blanks_behind_the_anchor_there() -> None:
    """A copy of a block mapping does not take the blanks behind the key it was anchored at."""
    doc = yamlrocks.loads(b"a: &x  \n  k: 1\nb: *x\n", option=RT)

    doc.node["b"].detach()

    assert reemit.emit_both_ways(doc) == b"a: &x  \n  k: 1\nb:\n  k: 1\n"


def test_a_comment_set_back_gets_its_blanks_back() -> None:
    """Setting a changed comment back to its loaded text restores the whole line."""
    source = b"# h  \na: 1 # n  \n"
    doc = yamlrocks.loads(source, option=RT)
    node = doc.node["a"]

    node.comment = "m"
    node.comment = "n"
    node.comment_before = "i"
    node.comment_before = "h"

    assert reemit.emit_both_ways(doc) == source


def test_a_comment_set_with_blanks_at_its_end_keeps_them() -> None:
    """The blanks at the end of a comment a caller sets are part of its text."""
    doc = yamlrocks.loads(b"a: 1\n", option=RT)

    doc.node["a"].comment = "n  "

    assert doc.node["a"].comment == "n  "
    assert reemit.emit_both_ways(doc) == b"a: 1 # n  \n"


def test_includes_keep_the_blanks_at_line_ends(tmp_path: pathlib.Path) -> None:
    """A directive's line and the lines of the file it reads each keep their own blanks."""
    child = b"---  \nk: 1  \nl:  \n  - 2  \n"
    (tmp_path / "x.yaml").write_bytes(child)
    source = b"a: !include x.yaml   \nb:  \n  !include x.yaml\t\n"
    doc = yamlrocks.loads(
        source, option=RT | yamlrocks.OPT_INCLUDES, include_dir=str(tmp_path)
    )

    assert reemit.emit_from_tree(doc) == source
    assert list(reemit.emit_includes_from_tree(doc).values()) == [child]


def test_a_replaced_root_include_leaves_the_blanks_of_its_file_there(
    tmp_path: pathlib.Path,
) -> None:
    """The blanks behind the `---` of an included file do not move to the document that includes it."""
    (tmp_path / "x.yaml").write_bytes(b"---\t\na: 1\n")
    doc = yamlrocks.loads(
        b"---\n!include x.yaml\n",
        option=RT | yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )

    doc.node.value = "new"

    assert reemit.emit_both_ways(doc) == b"---\nnew\n"


@pytest.mark.parametrize(
    "src",
    [
        # Inside the brackets.
        pytest.param("a: [ 1, 2 ]\n", id="padded-list"),
        pytest.param("a: { b: 1, c: 2 }\n", id="padded-mapping"),
        pytest.param("a: [ 1, 2]\nb: [1, 2  ]\n", id="padded-on-one-side"),
        pytest.param("a: [\t1\t]\n", id="padded-with-tabs"),
        pytest.param("a: [ ]\nb: { }\nc: [  ]\n", id="empty"),
        # Around a comma.
        pytest.param("a: [1,2]\nb: {c: 1,d: 2}\n", id="nothing-behind-a-comma"),
        pytest.param("a: [1,  2,\t3]\n", id="several-behind-a-comma"),
        pytest.param("a: [1 , 2\t,3]\nb: {c: 1 , d: 2}\n", id="before-a-comma"),
        # Around a colon.
        pytest.param("a: {b : 1, 'c'\t: 2}\n", id="before-a-colon"),
        pytest.param("a: {b:  1, c:\t2}\n", id="several-behind-a-colon"),
        pytest.param("a: {\"b\":1,'c':x,[d]:2}\n", id="nothing-behind-a-colon"),
        pytest.param("a: {b:[1], c:{d: 2}}\n", id="bracket-behind-a-colon"),
        pytest.param("a: {b:, c:  , d: }\n", id="values-left-out"),
        pytest.param("a: &x 1\nb: {*x : 1, *x  : 2}\n", id="alias-before-a-colon"),
        pytest.param("a: {!t b  : 1, : 2}\n", id="tagged-key-and-empty-key"),
        # Pairs without braces, explicit keys and properties.
        pytest.param("a: [ b: 1 ]\n", id="pair"),
        pytest.param('a: [b : 1 ,c:  2, "d":3]\n', id="pairs"),
        pytest.param("{ ? a : 1 }\n", id="explicit-key"),
        pytest.param("a: [ &x 1 , *x ,!t 2 ]\n", id="properties"),
        pytest.param("a: [ !t , 1 ]\n", id="tag-alone"),
        pytest.param("{?  : a}\n", id="blanks-behind-a-key-mark-alone"),
        # Where the collection is.
        pytest.param("a: [ [ 1 ], { b: [ 2,3 ] } ]\n", id="nested"),
        pytest.param("[ 1,2 ]\n", id="root-list"),
        pytest.param("{ a: 1,b: 2 }\n", id="root-mapping"),
        pytest.param("- [ 1 ]\n- { a : 1 }\n", id="items"),
        pytest.param("[ 1, 2 ]: x\n{ a: 1 }: y\n", id="keys"),
        pytest.param("? [ 1, 2 ]\n: { a: 1 }\n", id="explicit-key-in-a-block"),
        pytest.param("a: [ 1 ] # n\n", id="in-front-of-a-comment"),
    ],
)
def test_a_rebuild_keeps_the_blanks_in_a_flow_collection(src: str) -> None:
    """The spaces and tabs between the brackets of a line are rebuilt as written."""
    source = src.encode()
    doc = yamlrocks.loads(source, option=RT)
    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        pytest.param("a: [ 1,\n  2 ]\n", "a: [ 1, 2 ]\n", id="behind-a-comma"),
        pytest.param("a: [\n  1 ,2\n  ]\n", "a: [1 ,2]\n", id="inside-the-brackets"),
        pytest.param("a: {b :\n  1}\n", "a: {b : 1}\n", id="behind-a-colon"),
        pytest.param("a: [ 1, 2, ]\n", "a: [ 1, 2 ]\n", id="padded-trailing-comma"),
        pytest.param("a: [1, 2, ]\n", "a: [1, 2]\n", id="trailing-comma"),
        pytest.param(
            "a: [ 1 ,2 # n\n  ,3 ]\n",
            "a: [\n    1,\n    2, # n\n    3\n  ]\n",
            id="commented",
        ),
    ],
)
def test_a_rebuild_lays_out_a_gap_with_a_line_break_itself(
    src: str, expected: str
) -> None:
    """Only blanks within a line are kept, and a list with comments has a line per item."""
    doc = yamlrocks.loads(src.encode(), option=RT)
    rebuilt = reemit.emit_from_tree(doc)
    assert rebuilt == expected.encode()
    assert reemit.data_of(rebuilt) == reemit.data_of(src.encode())


@pytest.mark.parametrize(
    ("src", "edit", "expected"),
    [
        # A replaced value keeps the blanks of its place.
        pytest.param(
            "a: [ 1 ,2 ]\n",
            lambda doc: doc["a"].__setitem__(0, 9),
            "a: [ 9 ,2 ]\n",
            id="replace-an-item",
        ),
        pytest.param(
            "a: {b :  1 ,c: 2}\n",
            lambda doc: doc["a"].__setitem__("b", 9),
            "a: {b :  9 ,c: 2}\n",
            id="replace-a-value",
        ),
        pytest.param(
            "a: [ [ 1 ] ,2 ]\n",
            lambda doc: doc["a"].__setitem__(0, [3, 4]),
            "a: [ [3, 4] ,2 ]\n",
            id="replace-a-list-with-a-new-one",
        ),
        pytest.param(
            "a: [ !t ]\n",
            lambda doc: doc["a"].__setitem__(0, 5),
            "a: [ !t 5 ]\n",
            id="fill-a-tag-alone",
        ),
        # A new entry is parted from the others the way they are.
        pytest.param(
            "a: [1,2]\n", lambda doc: doc["a"].append(3), "a: [1,2,3]\n", id="append"
        ),
        pytest.param(
            "a: [ 1, 2 ]\n",
            lambda doc: doc["a"].append(3),
            "a: [ 1, 2, 3 ]\n",
            id="append-to-a-padded-list",
        ),
        pytest.param(
            "a: [ 1, 2 ]\n",
            lambda doc: doc["a"].insert(0, 0),
            "a: [ 0, 1, 2 ]\n",
            id="insert-in-front",
        ),
        pytest.param(
            "a: [1 , 2 , 3]\n",
            lambda doc: doc["a"].insert(1, 9),
            "a: [1 , 9 , 2 , 3]\n",
            id="insert-between",
        ),
        pytest.param(
            "a: [1,2,  3]\n",
            lambda doc: doc["a"].insert(2, 9),
            "a: [1,2,  9, 3]\n",
            id="insert-between-uneven-items",
        ),
        pytest.param(
            "a: [1,2]\n",
            lambda doc: (doc["a"].pop(), doc["a"].pop(), doc["a"].extend([3, 4])),
            "a: [3,4]\n",
            id="empty-and-fill",
        ),
        pytest.param(
            "a: { b: 1,c: 2 }\n",
            lambda doc: doc["a"].__setitem__("d", 3),
            "a: { b: 1,c: 2,d: 3 }\n",
            id="add-a-key",
        ),
        # A removed entry goes with the blanks on one side of it.
        pytest.param(
            "a: [ 1, 2 ]\n",
            lambda doc: doc["a"].__delitem__(0),
            "a: [ 2 ]\n",
            id="delete-the-first-item",
        ),
        pytest.param(
            "a: [ 1 , 2 ]\n",
            lambda doc: doc["a"].__delitem__(1),
            "a: [ 1 ]\n",
            id="delete-the-last-item",
        ),
        pytest.param(
            "a: [1,  2, 3,4]\n",
            lambda doc: (doc["a"].__delitem__(2), doc["a"].__delitem__(1)),
            "a: [1,  4]\n",
            id="delete-items-between",
        ),
        pytest.param(
            "a: { b: 1, c: 2 }\n",
            lambda doc: doc["a"].__delitem__("b"),
            "a: { c: 2 }\n",
            id="delete-the-first-key",
        ),
        pytest.param(
            "a: { b: 1, c: 2 }\n",
            lambda doc: doc["a"].__delitem__("c"),
            "a: { b: 1 }\n",
            id="delete-the-last-key",
        ),
        # An empty collection has the blanks of its brackets.
        pytest.param(
            "a: [ ]\n", lambda doc: doc["a"].append(1), "a: [ 1 ]\n", id="fill-a-list"
        ),
        pytest.param(
            "a: { }\n",
            lambda doc: doc["a"].__setitem__("b", 1),
            "a: { b: 1 }\n",
            id="fill-a-mapping",
        ),
        pytest.param(
            "a: [ 1 ]\n", lambda doc: doc["a"].pop(), "a: [ ]\n", id="empty-a-list"
        ),
        pytest.param(
            "a: { b: 1 }\n",
            lambda doc: doc["a"].__delitem__("b"),
            "a: { }\n",
            id="empty-a-mapping",
        ),
        # A copy keeps the blanks between its brackets, in the place it gets.
        pytest.param(
            "a: &x [ 1,2 ]\nb: [*x , 3]\n",
            lambda doc: doc.node["b"][0].detach(),
            "a: &x [ 1,2 ]\nb: [[ 1,2 ] , 3]\n",
            id="detach-an-alias",
        ),
        pytest.param(
            "a: [1 , &x 2 ,  3]\nb: *x\n",
            lambda doc: doc.node["b"].detach(),
            "a: [1 , &x 2 ,  3]\nb: 2\n",
            id="detach-an-alias-in-a-block",
        ),
        # Only a key that ends by itself can have its value touch the colon.
        pytest.param(
            'a: {"b":1}\n',
            lambda doc: doc["a"].__setitem__("b", 9),
            'a: {"b":9}\n',
            id="value-behind-a-quoted-key",
        ),
        pytest.param(
            'a: {"b" :1}\n',
            lambda doc: doc["a"].__setitem__("b", 9),
            'a: {"b" :9}\n',
            id="value-behind-a-quoted-key-and-a-blank",
        ),
        pytest.param(
            'a: {"b":1}\n',
            lambda doc: doc["a"].__setitem__("c", 2),
            'a: {"b":1, c: 2}\n',
            id="new-key-next-to-a-quoted-one",
        ),
        pytest.param(
            "a: {b:[1]}\n",
            lambda doc: doc["a"].__setitem__("b", 9),
            "a: {b: 9}\n",
            id="value-in-the-place-of-a-bracket",
        ),
        pytest.param(
            "a: {b:, c: 1}\n",
            lambda doc: doc["a"].__setitem__("b", 9),
            "a: {b: 9, c: 1}\n",
            id="value-in-the-place-of-none",
        ),
        pytest.param(
            '{&k "a":1}\n',
            lambda doc: setattr(doc.anchors["k"][0], "value", "b"),
            "{&k b: 1}\n",
            id="plain-key-in-the-place-of-a-quoted-one",
        ),
        pytest.param(
            '{"a":1, b:[2]}\n',
            lambda doc: (
                setattr(doc.node["a"], "anchor", "x"),
                setattr(doc.node["b"], "anchor", "y"),
            ),
            '{"a": &x 1, b: &y [2]}\n',
            id="anchor-set-on-a-value-that-touches-its-colon",
        ),
        pytest.param(
            '{"a":&x 1}\n',
            lambda doc: setattr(doc.node["a"], "anchor", "y"),
            '{"a":&y 1}\n',
            id="another-anchor-on-a-value-that-touches-its-colon",
        ),
        pytest.param(
            "a: [1,2,3]\n",
            lambda doc: (doc["a"].insert(0, 0), doc["a"].__delitem__(1)),
            "a: [0,2,3]\n",
            id="first-item-removed-behind-a-new-one",
        ),
        pytest.param(
            "a: [1,  2,3, 4]\n",
            lambda doc: (doc["a"].__delitem__(1), doc["a"].__delitem__(1)),
            "a: [1,  4]\n",
            id="two-items-removed-one-by-one",
        ),
        pytest.param(
            "[ &x:  ]\n",
            lambda doc: doc.__setitem__(0, 5),
            "[ &x: 5  ]\n",
            id="item-behind-an-anchor-that-ends-in-a-colon",
        ),
    ],
)
def test_an_edit_and_the_blanks_in_a_flow_collection(
    src: str, edit: Callable[[Any], None], expected: str
) -> None:
    """Blanks stay with the place they are in, on both output paths, and never change data."""
    doc = yamlrocks.loads(src.encode(), option=RT)

    edit(doc)

    output = reemit.emit_both_ways(doc)
    assert output == expected.encode()
    assert yamlrocks.loads(output, option=RT).to_dict() == doc.to_dict()


@pytest.mark.parametrize(
    "src",
    [
        pytest.param("{a}\n", id="one-key"),
        pytest.param("{a, b: 1, c}\n", id="next-to-a-pair"),
        pytest.param("{ a , b\t,c }\n", id="blanks-around-it"),
        pytest.param("name: {{ .Name }}\n", id="template-placeholder"),
        pytest.param("- {{ branch }}\n- { {{ a }}, b }\n", id="placeholders-in-a-list"),
        pytest.param("{'a', \"b\", [c], {d}}\n", id="quoted-and-collection-keys"),
        pytest.param("{&x a, !t b, !t, &y}\n", id="properties"),
        pytest.param("a: &x 1\nb: {*x, c}\n", id="alias"),
        pytest.param("{? a, ? b: 1}\n", id="explicit-key"),
        pytest.param("[? a, b]\n", id="explicit-key-in-a-list"),
        pytest.param("{a} # n\n", id="in-front-of-a-comment"),
        pytest.param("{" + "n" * 1100 + "}\n", id="longer-than-an-implicit-key"),
    ],
)
def test_a_rebuild_keeps_a_flow_key_without_its_colon(src: str) -> None:
    """A flow mapping key written without a `:` is rebuilt without one."""
    source = src.encode()
    doc = yamlrocks.loads(source, option=RT)
    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("src", "edit", "expected"),
    [
        pytest.param(
            "{ a , b }\n",
            lambda doc: doc.__setitem__("a", 1),
            "{ a: 1 , b }\n",
            id="value-set",
        ),
        pytest.param(
            "{a, b}\n",
            lambda doc: doc.__setitem__("b", None),
            "{a, b: null}\n",
            id="value-set-to-none",
        ),
        pytest.param(
            "a: &x 1\nb: {*x}\n",
            lambda doc: doc["b"].__setitem__(1, 2),
            "a: &x 1\nb: {*x : 2}\n",
            id="value-set-behind-an-alias",
        ),
        pytest.param(
            "{a, b}\n",
            lambda doc: setattr(doc.node["a"], "tag", "!t"),
            "{a: !t , b}\n",
            id="tag-set-on-the-value",
        ),
        pytest.param(
            "{a, b}\n",
            lambda doc: setattr(doc.node["b"], "anchor", "n"),
            "{a, b: &n }\n",
            id="anchor-set-on-the-value",
        ),
        pytest.param(
            "{a, b, c}\n",
            lambda doc: doc.__delitem__("b"),
            "{a, c}\n",
            id="key-removed",
        ),
        pytest.param(
            "{a, b}\n",
            lambda doc: doc.__setitem__("c", 1),
            "{a, b, c: 1}\n",
            id="pair-added",
        ),
        pytest.param(
            "{a, b}\n",
            lambda doc: setattr(doc.node["a"], "comment", "n"),
            "{\n    a, # n\n    b\n  }\n",
            id="comment-set",
        ),
        pytest.param(
            "k: {{ name }}\n",
            lambda doc: doc.__setitem__("other", 1),
            "k: {{ name }}\nother: 1\n",
            id="key-added-next-to-a-placeholder",
        ),
    ],
)
def test_an_edit_and_a_flow_key_without_its_colon(
    src: str, edit: Callable[[Any], None], expected: str
) -> None:
    """Only the key that gets a value gets a `:`, on both output paths."""
    doc = yamlrocks.loads(src.encode(), option=RT)

    edit(doc)

    output = reemit.emit_both_ways(doc)
    assert output == expected.encode()
    assert yamlrocks.loads(output, option=RT).to_dict() == doc.to_dict()


def test_a_replaced_key_of_a_pair_without_braces_stays_a_pair() -> None:
    """Without its `?` and without a `:`, the key would read back as an item."""
    doc = yamlrocks.loads(b"[? &k a, b]\n", option=RT)

    doc.anchors["k"][0].value = "c"

    output = reemit.emit_from_tree(doc)
    assert output == b"[&k c: , b]\n"
    assert yamlrocks.loads(output) == [{"c": None}, "b"]


def test_a_key_set_to_what_needs_its_colon_gets_one() -> None:
    """A plain `-` reads as a key only with its `:` right behind it."""
    doc = yamlrocks.loads(b"{&k a, b}\n", option=RT)

    doc.anchors["k"][0].value = "-"

    output = reemit.emit_from_tree(doc)
    assert yamlrocks.loads(output) == {"-": None, "b": None}


def test_a_key_set_to_a_lone_dash_touches_its_colon() -> None:
    """A blank in front of its `:` would make a plain `-` an indicator."""
    doc = yamlrocks.loads(b"{&k a : 1}\n", option=RT)

    doc.anchors["k"][0].value = "-"

    output = reemit.emit_from_tree(doc)
    assert yamlrocks.loads(output) == {"-": 1}


def test_includes_keep_the_blanks_in_a_flow_collection(tmp_path: pathlib.Path) -> None:
    """A directive keeps the blanks around it, and the file it reads those inside."""
    child = b"[ 1 ,2 ]\n"
    (tmp_path / "x.yaml").write_bytes(child)
    source = b"a: [ 0 ,  !include x.yaml , 3 ]\n"
    doc = yamlrocks.loads(
        source, option=RT | yamlrocks.OPT_INCLUDES, include_dir=str(tmp_path)
    )

    assert reemit.emit_from_tree(doc) == source
    assert list(reemit.emit_includes_from_tree(doc).values()) == [child]


# -- The space behind the `#` of a comment -----------------------------------


@pytest.mark.parametrize("line_break", LINE_BREAKS)
@pytest.mark.parametrize(
    "src",
    [
        # What can stand right behind the `#`.
        pytest.param("#note\na: 1\n", id="text"),
        pytest.param("###\na: 1\n", id="signs"),
        pytest.param("#\ta\na: 1 #\tb\n", id="tab"),
        pytest.param("#!shebang\na: 1\n", id="shebang"),
        pytest.param("#a  \na: 1 #b\t\n#c \n", id="blanks-at-the-end"),
        pytest.param("# a\n#b\n#   c\n#\n# \n##\na: 1\n", id="mixed-lines"),
        pytest.param("a: 1 #n # m\nb: 2 # n #m\n", id="more-signs-in-the-text"),
        # Where the comment is.
        pytest.param("a: 1\n\n#x\n\n#y\nb: 2\n", id="above-a-key"),
        pytest.param("#x\n- 1\n# y\n#z\n- 2\n", id="above-an-item"),
        pytest.param("a: 1 #x\nb: 'c'   #y\nc: [d] #z\n", id="behind-a-value"),
        pytest.param("- 1 #x\n- #y\n- 3\n", id="behind-an-item"),
        pytest.param("a: #x\n  b: 1\n", id="behind-the-key-of-a-mapping"),
        pytest.param("a: #x\n  #y\n  1\n", id="behind-and-below-a-key"),
        pytest.param("- #x\n  #y\n  a: 1\n-\n  #z\n  - 2\n", id="around-a-dash"),
        pytest.param("a: &x #y\n  b: 1\n", id="behind-an-anchor"),
        pytest.param("a:\n  b: 1\n  #x\n  # y\nc: 2\n", id="below-the-last-entry"),
        pytest.param("a: 1\n#x\n\n#y\n", id="at-the-end"),
        pytest.param("a: 1\n#x", id="at-the-end-without-a-line-break"),
        pytest.param("a: [\n    1, #x\n    #y\n    2, #z\n    #v\n  ] #w\n", id="list"),
        pytest.param(
            "a: {\n    #x\n    b: 1, #y\n    c: 2,\n    #z\n  }\n", id="flow-map"
        ),
        pytest.param("a: | #x\n  t\nb: >-  #y\n  t\n", id="behind-a-block-header"),
        pytest.param("a: #x\n  | #y\n  t\nb: 1\n", id="behind-a-key-and-a-header"),
        pytest.param("#x\n? a\n#y\n: 1 #z\n", id="around-an-explicit-key"),
        pytest.param("#x\n1 #y\n#z\n", id="around-a-scalar-root"),
        # Around documents.
        pytest.param("---\n#x\na: 1\n---\n#y\n# z\nb: 2\n#v\n", id="between-documents"),
        pytest.param("#x\n---\n#y\n...\n---\na: 1\n", id="in-an-empty-document"),
    ],
)
def test_a_rebuild_keeps_the_space_behind_a_sign_as_written(
    src: str, line_break: str
) -> None:
    """A comment is rebuilt right behind its `#`, or a space behind it, as it was written."""
    source = src.replace("\n", line_break).encode()
    doc = yamlrocks.loads(source, option=RT)
    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize("line_break", LINE_BREAKS)
def test_a_comment_above_the_first_marker_keeps_its_sign(line_break: str) -> None:
    """A comment above the first `---` goes below it on a rebuild, written the same."""
    source = "#a\n# b\n---\nk: 1\n".replace("\n", line_break).encode()
    doc = yamlrocks.loads(source, option=RT)

    expected = "---\n#a\n# b\nk: 1\n".replace("\n", line_break).encode()
    assert reemit.emit_from_tree(doc) == expected


def test_a_comment_reads_the_same_with_and_without_the_space() -> None:
    """The text of a comment does not tell whether a space is behind the `#`."""
    for source in (b"#h\na: 1 #n\n#f\n", b"# h\na: 1 # n\n# f\n"):
        doc = yamlrocks.loads(source, option=RT)
        node = doc.node["a"]

        assert (node.comment_before, node.comment) == ("h", "n")
        assert doc.node.comment_after == "f"


@pytest.mark.parametrize("line_break", LINE_BREAKS)
@pytest.mark.parametrize(
    ("src", "edit", "expected"),
    [
        # Comments the edit does not touch.
        pytest.param(
            "#h\na: 1 #n\nb: 2 #m\n#f\n",
            lambda doc: doc.__setitem__("a", 3),
            "#h\na: 3 #n\nb: 2 #m\n#f\n",
            id="replace-a-value",
        ),
        pytest.param(
            "#h\na: 1 #n\nb: 2 #m\n",
            lambda doc: doc.__setitem__("a", {"x": 1}),
            "#h\na: #n\n  x: 1\nb: 2 #m\n",
            id="replace-a-value-with-a-mapping",
        ),
        pytest.param(
            "a: | #n\n  t\nb: 2\n",
            lambda doc: doc.__setitem__("a", 3),
            "a: 3 #n\nb: 2\n",
            id="replace-a-block-scalar",
        ),
        pytest.param(
            "a: 1 #n\n#h\nb: 2 #m\n",
            lambda doc: doc.__delitem__("a"),
            "#h\nb: 2 #m\n",
            id="delete-an-entry",
        ),
        pytest.param(
            "a: 1 #n\n#f\n",
            lambda doc: doc.__setitem__("b", 2),
            "a: 1 #n\nb: 2\n#f\n",
            id="add-a-key",
        ),
        pytest.param(
            "#h\n- 1 #n\n#i\n- 2 #m\n",
            lambda doc: doc.insert(1, 5),
            "#h\n- 1 #n\n- 5\n#i\n- 2 #m\n",
            id="insert-an-item",
        ),
        pytest.param(
            "#h\n- 1 #n\n",
            lambda doc: doc.append(5),
            "#h\n- 1 #n\n- 5\n",
            id="append-an-item",
        ),
        pytest.param(
            "#h\na: 1 #n\n",
            lambda doc: setattr(doc.node["a"], "anchor", "x"),
            "#h\na: &x 1 #n\n",
            id="set-an-anchor",
        ),
        pytest.param(
            "#h\na: 1 #n\n",
            lambda doc: setattr(doc.node["a"], "tag", "!t"),
            "#h\na: !t 1 #n\n",
            id="set-a-tag",
        ),
        # Comments it does.
        pytest.param(
            "#h\na: 1 #n\n#f\n",
            lambda doc: setattr(doc.node["a"], "comment", "m"),
            "#h\na: 1 # m\n#f\n",
            id="change-a-comment",
        ),
        pytest.param(
            "#h\na: 1 #n\n#f\n",
            lambda doc: setattr(doc.node["a"], "comment", None),
            "#h\na: 1\n#f\n",
            id="remove-a-comment",
        ),
        pytest.param(
            "#h\na: 1 #n\n#f\n",
            lambda doc: setattr(doc.node["a"], "comment", ""),
            "#h\na: 1 #\n#f\n",
            id="set-a-comment-without-text",
        ),
        pytest.param(
            "#h\na: 1 #\tn\n",
            lambda doc: setattr(doc.node["a"], "comment", "\tm"),
            "#h\na: 1 # \tm\n",
            id="set-a-comment-that-starts-with-a-tab",
        ),
        pytest.param(
            "#h\na: 1 #n\n#f\n",
            lambda doc: setattr(doc.node["a"], "comment_before", "i"),
            "# i\na: 1 #n\n#f\n",
            id="change-a-comment-above",
        ),
        pytest.param(
            "#h\n#i\na: 1 #n\n",
            lambda doc: setattr(doc.node["a"], "comment_before", "h\nj"),
            "# h\n# j\na: 1 #n\n",
            id="change-one-of-the-lines-above",
        ),
        pytest.param(
            "#h\na: 1 #n\n#f\n",
            lambda doc: setattr(doc.node, "comment_after", "g"),
            "#h\na: 1 #n\n# g\n",
            id="change-the-comment-at-the-end",
        ),
        pytest.param(
            "- 1\n#a\n- #n\n  #b\n  k: 1\n",
            lambda doc: setattr(doc.node[1], "comment_before", "c"),
            "- 1\n# c\n- #n\n  #b\n  k: 1\n",
            id="change-the-lines-above-a-dash",
        ),
    ],
)
def test_an_edit_and_the_space_behind_a_sign(
    src: str, edit: Callable[[Any], None], expected: str, line_break: str
) -> None:
    """Only a comment that is set anew gets the usual space, on both output paths."""
    doc = yamlrocks.loads(src.replace("\n", line_break).encode(), option=RT)

    edit(doc)

    wanted = expected.replace("\n", line_break).encode()
    assert reemit.emit_both_ways(doc) == wanted


def test_a_comment_set_back_goes_right_behind_its_sign_again() -> None:
    """Setting changed comments back to their loaded text restores how they were written."""
    source = b"#h\n# i\na: 1 #n\n#f\n"
    doc = yamlrocks.loads(source, option=RT)
    node = doc.node["a"]

    node.comment = "m"
    node.comment = "n"
    node.comment_before = "j"
    node.comment_before = "h\ni"
    doc.node.comment_after = "g"
    doc.node.comment_after = "f"
    # An edit that stays, so the lines above are not simply the source again.
    node.anchor = "x"

    assert reemit.emit_both_ways(doc) == b"#h\n# i\na: &x 1 #n\n#f\n"


def test_a_detached_copy_keeps_the_signs_of_its_comments() -> None:
    """Comments that come along with a copy of an anchored block are written the same there."""
    doc = yamlrocks.loads(b"a: &x #n\n  #h\n  k: 1 #m\nb: *x\n", option=RT)

    doc.node["b"].detach()

    expected = b"a: &x #n\n  #h\n  k: 1 #m\nb: #n\n  #h\n  k: 1 #m\n"
    assert reemit.emit_both_ways(doc) == expected


def test_includes_keep_the_space_behind_a_sign(tmp_path: pathlib.Path) -> None:
    """The comments around a directive and those in the file it reads keep their form."""
    child = b"#f\nk: 1 #g\n#e\n"
    (tmp_path / "x.yaml").write_bytes(child)
    source = b"#h\na: !include x.yaml #n\n#i\nb: #m\n  !include x.yaml\n"
    option = RT | yamlrocks.OPT_INCLUDES
    doc = yamlrocks.loads(source, option=option, include_dir=str(tmp_path))

    assert reemit.emit_from_tree(doc) == source
    assert list(reemit.emit_includes_from_tree(doc).values()) == [child]

    doc["a"] = 5
    assert reemit.emit_both_ways(doc) == source.replace(b"!include x.yaml #n", b"5 #n")


# -- Blank lines that hold spaces or tabs ------------------------------------


@pytest.mark.parametrize("line_break", LINE_BREAKS)
@pytest.mark.parametrize(
    "src",
    [
        # Between entries.
        pytest.param("a: 1\n  \nb: 2\n", id="between-keys"),
        pytest.param("a: 1\n\t\nb: 2\n", id="tab"),
        pytest.param("a: 1\n \t \nb: 2\n", id="spaces-and-tab"),
        pytest.param("a: 1\n  \n\n \nb: 2\n", id="empty-line-in-between"),
        pytest.param("a: 1\n\n\n  \n\nb: 2\n", id="empty-lines-around"),
        pytest.param("a: 1  \n  \nb: 2\n", id="below-a-line-that-ends-in-blanks"),
        pytest.param("- 1\n  \n- 2\n", id="between-items"),
        pytest.param("a:\n  b: 1\n    \n  c: 2\n", id="between-nested-keys"),
        pytest.param("a:\n- 1\n \n- 2\n  \nb: 1\n", id="between-items-below-a-key"),
        pytest.param("- - 1\n   \n  - 2\n \n- 3\n", id="items-of-a-compact-list"),
        pytest.param("- a: 1\n   \n  b: 2\n", id="mapping-on-a-dash"),
        pytest.param("a: [1]\n  \nb: {c: 3}\n\t\nd: 4\n", id="below-flow-collections"),
        pytest.param("? a\n: 1\n  \n? b\n: 2\n", id="between-explicit-keys"),
        pytest.param("a: &x 1\n  \nb: *x\n \nc: 2\n", id="around-an-alias"),
        pytest.param("a: 1\n---\nb: 2\n  \nc: 3\n", id="in-a-later-document"),
        # Below an introducer.
        pytest.param("a:\n  \n  b: 1\n", id="below-a-key"),
        pytest.param("a:  \n \n\n\t\n  b: 1\n", id="below-a-key-several"),
        pytest.param("a:\n   \n  x\n", id="below-the-key-of-a-scalar"),
        pytest.param("a:\n  \n  - 1\n", id="below-the-key-of-a-list"),
        pytest.param("a:\n  \n  |\n   t\n", id="below-the-key-of-a-block-scalar"),
        pytest.param("a: !t\n  \n  b: 1\n", id="below-a-tag"),
        pytest.param("a: # n\n  \n  b: 1\n", id="below-a-commented-key"),
        pytest.param("-\n  \n  b: 2\n", id="below-a-dash"),
        pytest.param("-\n \n  - 1\n-\n\t\n  x\n", id="below-dashes"),
        # Around comment lines.
        pytest.param("# c\n  \na: 1\n", id="below-a-comment"),
        pytest.param("# c\n  \n# d\n \n\n# e\na: 1\n", id="between-comments"),
        pytest.param("a: 1\n \n# c\n  \n# d\n   \nb: 2\n", id="around-comments"),
        pytest.param("a:\n  # c\n   \n  b: 1\n", id="below-a-comment-below-a-key"),
        pytest.param("-\n \n  # c\n  \n  b: 1\n", id="around-a-comment-below-a-dash"),
        pytest.param("a:\n  b: 1\n  \n  # f\n", id="above-a-foot-comment"),
        pytest.param(
            "a:\n  b: 1\n \n  # f\n  \n  # g\n   \nc: 1\n", id="around-foot-comments"
        ),
        pytest.param("a: 1\n  \n# f\n\t\n# g\n", id="above-comments-at-the-end"),
    ],
)
def test_a_rebuild_keeps_the_blanks_on_blank_lines(src: str, line_break: str) -> None:
    """A blank line that holds spaces or tabs is rebuilt with them."""
    source = src.replace("\n", line_break).encode()
    doc = yamlrocks.loads(source, option=RT)
    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize("line_break", LINE_BREAKS)
@pytest.mark.parametrize(
    ("src", "edit", "expected"),
    [
        pytest.param(
            "a: 1\n  \nb: 2\n",
            lambda doc: doc.__setitem__("a", 3),
            "a: 3\n  \nb: 2\n",
            id="replace-the-value-above",
        ),
        pytest.param(
            "a: 1\n  \nb: 2\n",
            lambda doc: doc.__setitem__("b", 3),
            "a: 1\n  \nb: 3\n",
            id="replace-the-value-below",
        ),
        pytest.param(
            "a: 1\n  \nb: 2\n",
            lambda doc: doc.__setitem__("b", {"x": 1}),
            "a: 1\n  \nb:\n  x: 1\n",
            id="replace-the-value-below-with-a-mapping",
        ),
        pytest.param(
            "- 1\n  \n- 2\n",
            lambda doc: doc.__setitem__(1, [3]),
            "- 1\n  \n-\n  - 3\n",
            id="replace-the-item-below",
        ),
        pytest.param(
            "a:\n  \n  x: 1\nb: 2\n",
            lambda doc: doc.__setitem__("a", {"y": 2}),
            "a:\n  \n  y: 2\nb: 2\n",
            id="replace-a-mapping-below-its-key",
        ),
        pytest.param(
            "a:\n  # n\n \n  x: 1\nb: 2\n",
            lambda doc: doc.__setitem__("a", {"y": 2}),
            "a:\n  # n\n \n  y: 2\nb: 2\n",
            id="replace-a-mapping-below-a-comment",
        ),
        pytest.param(
            "a:\n   \n  x\nb: 2\n",
            lambda doc: doc.__setitem__("a", "y"),
            "a:\n   \n  y\nb: 2\n",
            id="replace-a-value-below-its-key",
        ),
        pytest.param(
            "a: 1\n  \nb: 2\n   \nc: 3\n",
            lambda doc: doc.__delitem__("b"),
            "a: 1\n   \nc: 3\n",
            id="delete-an-entry",
        ),
        pytest.param(
            "a: 1\n  \nb: 2\n   \nc: 3\n",
            lambda doc: doc.__delitem__("a"),
            "b: 2\n   \nc: 3\n",
            id="delete-the-first-entry",
        ),
        pytest.param(
            "k:\n  # n\n \n  a: 1\n  \n  b: 2\n",
            lambda doc: doc["k"].__delitem__("a"),
            "k:\n  # n\n \n  b: 2\n",
            id="delete-the-first-entry-below-a-comment",
        ),
        pytest.param(
            "a: 1\n  \nb: 2\n",
            lambda doc: doc.insert("n", 3, after="a"),
            "a: 1\nn: 3\n  \nb: 2\n",
            id="insert-an-entry",
        ),
        pytest.param(
            "k:\n  # n\n \n  a: 1\n",
            lambda doc: doc["k"].insert("b", 2, before="a"),
            "k:\n  # n\n \n  b: 2\n  a: 1\n",
            id="insert-a-first-entry",
        ),
        pytest.param(
            "k:\n  # n\n \n  - 1\n",
            lambda doc: doc["k"].insert(0, 2),
            "k:\n  # n\n \n  - 2\n  - 1\n",
            id="insert-a-first-item",
        ),
        pytest.param(
            "k:\n- 1\n \n- 2\n  \nb: 1\n",
            lambda doc: doc["k"].append(3),
            "k:\n- 1\n \n- 2\n- 3\n  \nb: 1\n",
            id="append-an-item",
        ),
        pytest.param(
            "a: 1\n  \nb: 2\n",
            lambda doc: setattr(doc.node["b"], "comment_before", "n"),
            "a: 1\n  \n# n\nb: 2\n",
            id="set-a-comment-above",
        ),
        pytest.param(
            "a: 1\n \n# c\n  \nb: 2\n",
            lambda doc: setattr(doc.node["b"], "comment_before", "d\ne"),
            "a: 1\n \n# d\n# e\n  \nb: 2\n",
            id="change-a-comment-above",
        ),
        pytest.param(
            "a: 1\n \n# c\nb: 2\n",
            lambda doc: setattr(doc.node["b"], "comment_before", None),
            "a: 1\n \nb: 2\n",
            id="remove-a-comment-above",
        ),
        pytest.param(
            "a: 1\n  \nb: 2\n",
            lambda doc: setattr(doc.node["a"], "comment", "n"),
            "a: 1 # n\n  \nb: 2\n",
            id="set-a-comment-behind",
        ),
        pytest.param(
            "k:\n  a: 1\n \n  # f\n  \nb: 2\n",
            lambda doc: setattr(doc.node["k"], "comment_after", "g\nh"),
            "k:\n  a: 1\n \n  # g\n  # h\n  \nb: 2\n",
            id="change-a-foot-comment",
        ),
        pytest.param(
            "k:\n  a: 1\n \n  # f\n  \nb: 2\n",
            lambda doc: setattr(doc.node["k"], "comment_after", None),
            "k:\n  a: 1\n  \nb: 2\n",
            id="remove-a-foot-comment",
        ),
    ],
)
def test_an_edit_and_the_blanks_on_blank_lines(
    src: str, edit: Callable[[Any], None], expected: str, line_break: str
) -> None:
    """A blank line an edit leaves in place keeps its spaces and tabs, on both output paths."""
    doc = yamlrocks.loads(src.replace("\n", line_break).encode(), option=RT)

    edit(doc)

    wanted = expected.replace("\n", line_break).encode()
    assert reemit.emit_both_ways(doc) == wanted


@pytest.mark.parametrize(
    ("src", "edit", "expected"),
    [
        pytest.param(
            "a: 1\n      \nb: 2\n",
            lambda doc: doc.__setitem__("a", "x\ny\n"),
            "a: |\n  x\n  y\n\nb: 2\n",
            id="new-literal-above",
        ),
        pytest.param(
            "a: x\n      \nb: 2\n",
            lambda doc: setattr(doc.node["a"], "style", "folded"),
            "a: >-\n  x\n\nb: 2\n",
            id="restyled-as-folded",
        ),
        pytest.param(
            "a: 1\n      \nb: 2\n",
            lambda doc: doc.__setitem__("a", {"k": ["x\ny\n"]}),
            "a:\n  k:\n  - |\n    x\n    y\n\nb: 2\n",
            id="new-literal-at-the-end-of-a-new-mapping",
        ),
        pytest.param(
            "a: |\n  x\nc: 1\n      \nb: 2\n",
            lambda doc: doc.__delitem__("c"),
            "a: |\n  x\n\nb: 2\n",
            id="entry-in-between-deleted",
        ),
        pytest.param(
            "a: |+\n  x\nc: 1\n      \nb: 2\n",
            lambda doc: doc.__delitem__("c"),
            "a: |+\n  x\nb: 2\n",
            id="entry-below-a-kept-line-break-deleted",
        ),
        pytest.param(
            "k:\n  a: 1\n      \n  # f\nb: 2\n",
            lambda doc: doc["k"].__setitem__("a", "x\ny\n"),
            "k:\n  a: |\n    x\n    y\n\n  # f\nb: 2\n",
            id="new-literal-above-a-foot-comment",
        ),
    ],
)
def test_a_blank_line_that_comes_below_a_block_scalar_is_written_empty(
    src: str, edit: Callable[[Any], None], expected: str
) -> None:
    """Spaces on a blank line never become text of the block scalar an edit puts above it."""
    doc = yamlrocks.loads(src.encode(), option=RT)

    edit(doc)

    output = reemit.emit_both_ways(doc)
    assert output == expected.encode()
    assert yamlrocks.loads(output) == doc.to_dict()


def test_blank_lines_dropped_below_a_block_scalar_leave_later_blanks_alone() -> None:
    """Blank lines trimmed off a block scalar do not cost the entries below it their blanks."""
    src = b"a: |\n  x\n\n\n\n\n\n\n\n\nz: 0\n\nb: 2\n  \nc: 3\n"
    doc = yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP)

    del doc["z"]

    assert reemit.emit_both_ways(doc) == b"a: |\n  x\n\nb: 2\n  \nc: 3\n"


def test_a_comment_set_back_gets_the_blanks_on_its_blank_lines_back() -> None:
    """Setting changed comments back to their loaded text restores the blank lines around them."""
    source = b"# c\n  \n# d\n \nk:\n  a: 1\n \n  # f\n  \n  # g\n"
    doc = yamlrocks.loads(source, option=RT)

    doc.node["k"].comment_after = "h"
    doc.node["k"].comment_after = "f\ng"
    doc.node["k"].comment_before = "x"
    doc.node["k"].comment_before = "c\nd"

    assert reemit.emit_both_ways(doc) == source


def test_a_detached_alias_and_the_blanks_on_blank_lines() -> None:
    """A copy takes the blank lines of the alias, and brings those between its own entries."""
    source = b"a: &x\n  k: 1\n    \n  l: 2\n  \nb:\n \n  *x\n"
    doc = yamlrocks.loads(source, option=RT)

    doc.node["b"].detach()

    expected = b"a: &x\n  k: 1\n    \n  l: 2\n  \nb:\n \n  k: 1\n    \n  l: 2\n"
    assert reemit.emit_both_ways(doc) == expected


def test_includes_keep_the_blanks_on_blank_lines(tmp_path: pathlib.Path) -> None:
    """The blank lines around a directive and those in the file it reads keep their own blanks."""
    child = b"k: 1\n  \nl:\n \n  - 2\n"
    (tmp_path / "x.yaml").write_bytes(child)
    source = b"a: !include x.yaml\n   \nb:\n\t\n  !include x.yaml\n \nc: 1\n"
    option = RT | yamlrocks.OPT_INCLUDES
    doc = yamlrocks.loads(source, option=option, include_dir=str(tmp_path))

    assert reemit.emit_from_tree(doc) == source
    assert list(reemit.emit_includes_from_tree(doc).values()) == [child]

    doc["b"] = 5
    expected = b"a: !include x.yaml\n   \nb:\n\t\n  5\n \nc: 1\n"
    assert reemit.emit_both_ways(doc) == expected


# -- Blank lines at the edges of a document ----------------------------------


@pytest.mark.parametrize("line_break", LINE_BREAKS)
@pytest.mark.parametrize(
    "src",
    [
        # At the start of the file.
        pytest.param("\na: 1\n", id="start"),
        pytest.param("\n\n\na: 1\n", id="start-several"),
        pytest.param("  \n\n\t\na: 1\n", id="start-with-blanks"),
        pytest.param("\n# c\na: 1\n", id="start-above-a-comment"),
        pytest.param("\n# c\n\na: 1\n", id="start-around-a-comment"),
        pytest.param("\n- 1\n", id="start-above-a-list"),
        pytest.param("\nx\n", id="start-above-a-scalar"),
        pytest.param("\n|\n  x\n", id="start-above-a-block-scalar"),
        pytest.param("\n&x\na: 1\n", id="start-above-an-anchor"),
        pytest.param("\ufeff\na: 1\n", id="start-behind-a-byte-order-mark"),
        pytest.param("\n---\na: 1\n", id="start-above-a-marker"),
        pytest.param(" \n---\n\t\na: 1\n", id="around-the-first-marker"),
        pytest.param("\n%YAML 1.2\n---\n\na: 1\n", id="start-above-a-directive"),
        # Below a `---`.
        pytest.param("---\n\na: 1\n", id="below-a-marker"),
        pytest.param("---  \n \n\n\t\na: 1\n", id="below-a-marker-several"),
        pytest.param("---\n\n# c\na: 1\n", id="below-a-marker-above-a-comment"),
        pytest.param("---\n\n- 1\n", id="below-a-marker-above-a-list"),
        pytest.param("---\n\nx\n", id="below-a-marker-above-a-scalar"),
        pytest.param("---\n\n[1]\n", id="below-a-marker-above-a-flow-list"),
        pytest.param("---\n\n!t\na: 1\n", id="below-a-marker-above-a-tag"),
        pytest.param("---\n\n&x\n- 1\n", id="below-a-marker-above-an-anchor"),
        # Above the next `---`.
        pytest.param("a: 1\n\n---\nb: 2\n", id="above-a-marker"),
        pytest.param("a: 1\n\n  \n\n---\nb: 2\n", id="above-a-marker-several"),
        pytest.param("- 1\n\n---\n- 2\n", id="above-a-marker-below-a-list"),
        pytest.param("a:\n  b: 1\n\n---\nc: 2\n", id="above-a-marker-below-nested"),
        pytest.param("x\n\n---\ny\n", id="above-a-marker-below-a-scalar"),
        pytest.param("[1]\n\n---\n{}\n", id="above-a-marker-below-a-flow-list"),
        pytest.param("a: 1 # c\n\n---\nb: 2\n", id="above-a-marker-below-a-comment"),
        pytest.param("a:\n\n---\nb: 2\n", id="above-a-marker-below-an-empty-value"),
        pytest.param("a: 1\n\n---\n\nb: 2\n", id="around-a-marker"),
        pytest.param("a: 1\n  \n---\n\t\nb: 2\n", id="around-a-marker-with-blanks"),
        pytest.param(
            "\na: 1\n\n---\n\nb: 2\n\n\n---\n\n\nc: 3\n\n", id="three-documents"
        ),
        # Next to an empty document, which is written as its text.
        pytest.param("a: 1\n\n---\n\n---\n\nb: 2\n", id="around-an-empty-document"),
        pytest.param("\na: 1\n\n---\n\n", id="above-an-empty-document-at-the-end"),
        pytest.param("a: 1\n# c\n\n---\n", id="below-a-comment-at-the-end"),
        # Below a block scalar, whose text has the blank lines.
        pytest.param("a: |\n  x\n\n---\nb: 2\n", id="below-a-clipped-scalar"),
        pytest.param("a: |-\n  x\n\n\n---\nb: 2\n", id="below-a-stripped-scalar"),
        pytest.param("a: |+\n  x\n\n---\n\nb: 2\n", id="below-a-kept-scalar"),
        pytest.param(">\n  x\n\n---\n|+\n  y\n\n---\nz\n", id="below-root-scalars"),
    ],
)
def test_a_rebuild_keeps_the_blank_lines_at_the_edges_of_a_document(
    src: str, line_break: str
) -> None:
    """The blank lines at the start of a file and around a `---` are rebuilt."""
    source = src.replace("\n", line_break).encode()
    doc = yamlrocks.loads(source, option=RT)
    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        pytest.param("a: 1\n\n...\n", "a: 1\n", id="above-an-end-marker"),
        pytest.param(
            "a: 1\n...\n\n---\nb: 2\n", "a: 1\n---\nb: 2\n", id="below-an-end-marker"
        ),
        pytest.param(
            "a: 1\n# c\n\n---\nb: 2\n", "a: 1\n---\n# c\n\nb: 2\n", id="below-a-comment"
        ),
        pytest.param(
            "a: 1\n\n# c\n---\nb: 2\n", "a: 1\n---\n# c\nb: 2\n", id="above-a-comment"
        ),
        pytest.param(
            "--- # c\n\na: 1\n", "---\n# c\n\na: 1\n", id="below-a-commented-marker"
        ),
        pytest.param(
            "%YAML 1.2\n\n---\na: 1\n", "%YAML 1.2\n---\na: 1\n", id="below-a-directive"
        ),
    ],
)
def test_the_blank_lines_a_rebuild_does_not_keep(src: str, expected: str) -> None:
    """Next to a `...` or a comment that moves, a blank line is not written anywhere else."""
    doc = yamlrocks.loads(src.encode(), option=RT)
    assert reemit.emit_from_tree(doc) == expected.encode()


#: Edits to a mapping, each with what is left of `a: 1`, a blank line and `b: 2`.
EDGE_EDITS = [
    pytest.param(lambda doc: doc.__setitem__("a", 9), "a: 9\n\nb: 2\n", id="first"),
    pytest.param(lambda doc: doc.__setitem__("b", 9), "a: 1\n\nb: 9\n", id="last"),
    pytest.param(
        lambda doc: doc.__setitem__("b", [9]), "a: 1\n\nb:\n- 9\n", id="last-to-a-list"
    ),
    pytest.param(lambda doc: doc.__delitem__("a"), "b: 2\n", id="delete-first"),
    pytest.param(lambda doc: doc.__delitem__("b"), "a: 1\n", id="delete-last"),
    pytest.param(
        lambda doc: doc.insert("n", 9, before="a"),
        "n: 9\na: 1\n\nb: 2\n",
        id="insert-first",
    ),
    pytest.param(
        lambda doc: doc.__setitem__("n", 9), "a: 1\n\nb: 2\nn: 9\n", id="add-last"
    ),
    pytest.param(
        lambda doc: setattr(doc.node["a"], "comment_before", "c"),
        "# c\na: 1\n\nb: 2\n",
        id="comment-above-first",
    ),
    pytest.param(
        lambda doc: setattr(doc.node["b"], "comment", "c"),
        "a: 1\n\nb: 2 # c\n",
        id="comment-behind-last",
    ),
]


@pytest.mark.parametrize("line_break", LINE_BREAKS)
@pytest.mark.parametrize("position", [0, 1, 2])
@pytest.mark.parametrize(("edit", "expected"), EDGE_EDITS)
def test_an_edit_and_the_blank_lines_at_the_edges_of_its_document(
    edit: Callable[[Any], None], expected: str, position: int, line_break: str
) -> None:
    """The blank lines around the `---` markers stay with their document, on both output paths."""
    layout = "\n---\n \n{}\n---\n\n\n{}  \n\n---\n{}\n"
    documents = ["a: 1\n\nb: 2\n"] * 3
    source = layout.format(*documents).replace("\n", line_break)
    doc = yamlrocks.loads(source.encode(), option=RT)

    edit(doc[position])

    documents[position] = expected
    wanted = layout.format(*documents).replace("\n", line_break).encode()
    assert reemit.emit_both_ways(doc) == wanted


def test_an_edit_and_the_blank_lines_at_the_start_of_a_file() -> None:
    """The blank lines a file starts with stay above whatever comes first in it."""
    source = b"\n \n# c\na: 1\nb: 2\n"
    doc = yamlrocks.loads(source, option=RT)

    doc.node["a"].comment_before = None
    assert reemit.emit_both_ways(doc) == b"\n \na: 1\nb: 2\n"

    del doc["a"]
    assert reemit.emit_both_ways(doc) == b"\n \nb: 2\n"


@pytest.mark.parametrize("value", [9, [9], {"n": 9}, None], ids=repr)
@pytest.mark.parametrize("position", [0, 1, 2])
def test_a_replaced_root_keeps_the_blank_lines_of_its_document(
    value: object, position: int
) -> None:
    """A new root goes between the blank lines the old one had around it."""
    layout = "\n---\n\n{}\n---\n \n{}\n\n---\n\n{}"
    documents = ["a: 1\n", "- 1\n", "x\n"]
    doc = yamlrocks.loads(layout.format(*documents).encode(), option=RT)

    doc[position] = value

    documents[position] = yamlrocks.dumps(value).decode()
    assert reemit.emit_both_ways(doc) == layout.format(*documents).encode()


@pytest.mark.parametrize(
    ("position", "expected"),
    [
        pytest.param(0, "---\n\nb: 2\n\n\n---\nc: 3\n", id="first"),
        pytest.param(1, "\na: 1\n \n---\nc: 3\n", id="middle"),
        pytest.param(2, "\na: 1\n \n---\n\nb: 2\n", id="last"),
    ],
)
def test_a_deleted_document_takes_its_blank_lines_along(
    position: int, expected: str
) -> None:
    """The documents that are left keep their own blank lines, and the last ends the file."""
    source = b"\na: 1\n \n---\n\nb: 2\n\n\n---\nc: 3\n"
    doc = yamlrocks.loads(source, option=RT)

    del doc[position]

    assert reemit.emit_both_ways(doc) == expected.encode()


@pytest.mark.parametrize(
    ("src", "edit", "expected"),
    [
        pytest.param(
            "a: 1\n    \n---\nb: 2\n",
            lambda doc: doc[0].__setitem__("a", "x\ny\n"),
            "a: |\n  x\n  y\n\n---\nb: 2\n",
            id="new-clipped",
        ),
        pytest.param(
            "a: 1\n    \n---\nb: 2\n",
            lambda doc: doc[0].__setitem__("a", "x\ny"),
            "a: |-\n  x\n  y\n\n---\nb: 2\n",
            id="new-stripped",
        ),
        pytest.param(
            "a: 1\n    \n---\nb: 2\n",
            lambda doc: doc[0].__setitem__("a", "x\n\n"),
            "a: |+\n  x\n\n---\nb: 2\n",
            id="new-kept",
        ),
        pytest.param(
            "a: |\n  x\nb: 1\n    \n---\nc: 2\n",
            lambda doc: doc[0].__delitem__("b"),
            "a: |\n  x\n\n---\nc: 2\n",
            id="clipped-comes-last",
        ),
        pytest.param(
            "a: |+\n  x\nb: 1\n    \n---\nc: 2\n",
            lambda doc: doc[0].__delitem__("b"),
            "a: |+\n  x\n---\nc: 2\n",
            id="kept-comes-last",
        ),
        pytest.param(
            "a: |+\n  x\n\n---\nc: 2\n",
            lambda doc: doc[0].__setitem__("b", 1),
            "a: |+\n  x\n\nb: 1\n---\nc: 2\n",
            id="kept-no-longer-last",
        ),
    ],
)
def test_the_blank_lines_above_a_marker_never_join_a_block_scalar(
    src: str, edit: Callable[[Any], None], expected: str
) -> None:
    """A block scalar an edit puts at the end of a document keeps its value."""
    doc = yamlrocks.loads(src.encode(), option=RT)

    edit(doc)

    # The next document is rebuilt as well, below the text of the first.
    doc[1] = {"d": 3}

    wanted = expected[: expected.index("---\n")].encode() + b"---\nd: 3\n"
    output = doc.to_yaml()
    assert reemit.emit_from_tree(doc) == wanted
    assert yamlrocks.loads_all(output) == doc.to_dict()
    assert yamlrocks.loads_all(wanted) == doc.to_dict()


def test_includes_keep_the_blank_lines_at_the_edges_of_their_documents(
    tmp_path: pathlib.Path,
) -> None:
    """The blank lines around a directive that is a whole document are not those of its file."""
    child = b"\n\n---\n \nk: 1\n\n---\n\nl: 2\n"
    (tmp_path / "x.yaml").write_bytes(child)
    source = b"---\n\n\n!include x.yaml\n  \n---\n\na: 1\n"
    option = RT | yamlrocks.OPT_INCLUDES
    doc = yamlrocks.loads(source, option=option, include_dir=str(tmp_path))

    doc[0]["k"] = 5

    assert reemit.emit_from_tree(doc) == source
    written = child.replace(b"k: 1", b"k: 5")
    assert list(reemit.emit_includes_from_tree(doc).values()) == [written]

    doc[0] = 7
    assert reemit.emit_from_tree(doc) == source.replace(b"!include x.yaml", b"7")


def test_a_plus_in_a_restyled_text_keeps_the_blank_lines_below_it() -> None:
    """A plain text with a `+` in it, restyled into a block, is not read as keep-chomped."""
    src = b"a: x+y\n  z\n\n---\nb: 2\n"
    doc = yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP)

    doc[0].node["a"].style = "literal"
    doc[1] = {"c": 3}

    assert reemit.emit_both_ways(doc) == b"a: |-\n  x+y z\n\n---\nc: 3\n"
