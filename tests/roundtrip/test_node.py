"""The ``YAMLRocksNode`` handle: uniform metadata access in round-trip mode.

Item access (``doc["a"]``) returns plain values for scalars and live views for
containers, which leaves nowhere to hang a scalar's comment, line, or style.
``YAMLRocksDocument.node`` solves that: it returns a ``YAMLRocksNode`` cursor that yields another
``YAMLRocksNode`` for *every* child - scalars included - so comments, source location,
style, anchor, and tag stay reachable down to individual leaves.

Comment placement follows YAML's own rules: for a mapping pair the "before"
comment sits above the key while the inline comment trails the value, so
``comment_before`` targets the key and ``comment``/``comment_after`` the value.
"""

from __future__ import annotations

import os
import subprocess
import sys

import pytest

import deep
import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

CONFIG = b"""\
server:
  host: localhost
  port: 8080  # the http port
  tags: [web, edge]
ports:
  - 80   # http
  - 443  # https
"""


def load(src: bytes = CONFIG):
    return yamlrocks.loads(src, option=RT)


# -- Cursor and navigation ---------------------------------------------------


def test_node_is_returned_for_scalars():
    """Indexing a YAMLRocksNode yields a YAMLRocksNode even when the value is a scalar."""
    port = load().node["server"]["port"]
    assert type(port).__name__ == "YAMLRocksNode"
    assert port.value == 8080


def test_root_node_value_is_whole_document():
    """The root cursor's value is the resolved document."""
    doc = load()
    assert doc.node.value == doc.to_dict()


def test_sequence_indexing():
    """A YAMLRocksNode indexes into sequences by position."""
    assert load().node["ports"][1].value == 443


def test_missing_key_raises_keyerror():
    """Indexing an absent mapping key raises KeyError."""
    with pytest.raises(KeyError):
        load().node["server"]["nope"]


def test_indexing_a_scalar_raises():
    """A scalar has no children to index into."""
    with pytest.raises((KeyError, IndexError)):
        load().node["server"]["port"]["x"]


def test_view_exposes_node_cursor():
    """A YAMLRocksDocumentView bridges to a YAMLRocksNode at the same path via ``.node``."""
    doc = load()
    assert doc["server"].node["port"].value == 8080


# -- Source location ---------------------------------------------------------


def test_line_and_column_are_one_based():
    """``port: 8080`` sits on line 3; its value starts at column 9."""
    port = load().node["server"]["port"]
    assert port.line == 3
    assert port.column == 9


def test_file_is_none_without_includes():
    """A single-source document reports no per-node file."""
    assert load().node["server"]["port"].file is None


@pytest.mark.parametrize(
    "option", [yamlrocks.OPT_INCLUDES, yamlrocks.OPT_SECRETS, yamlrocks.OPT_ENV_VAR]
)
def test_file_is_none_for_a_node_in_a_string(tmp_path, option):
    """A string is no file, also when the load has a directory to read from."""
    reads_files = option != yamlrocks.OPT_ENV_VAR
    doc = yamlrocks.loads(
        CONFIG, option=RT | option, include_dir=str(tmp_path) if reads_files else None
    )
    assert doc.node["server"].file is None
    assert doc.node["server"]["port"].file is None


def test_what_a_string_includes_keeps_its_file(tmp_path):
    """Only what is in the string has no file, an edited value included."""
    sub = tmp_path / "sub.yaml"
    sub.write_bytes(b"port: 1\n")
    doc = yamlrocks.loads(
        b"name: app\nserver: !include sub.yaml\n",
        option=RT | yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )
    doc["name"] = "other"
    doc["server"]["port"] = 2
    assert doc.node["name"].file is None
    assert doc.node["server"]["port"].file == os.path.realpath(sub)


def test_file_is_the_root_path_of_the_text():
    """Text with a ``root_path`` came from that file, so its nodes name it."""
    doc = yamlrocks.loads(
        CONFIG, option=RT | yamlrocks.OPT_ENV_VAR, root_path="main.yaml"
    )
    assert doc.node["server"]["port"].file == "main.yaml"


def test_offset_and_end_offset_slice_exact_source():
    """`offset`/`end_offset` give a node's exact source byte range.

    The range is precise even for quoted scalars (the closing quote is included),
    where a position derived from the post-scan text would be off — so slicing
    `source[node.offset:node.end_offset]` reproduces the verbatim source token.
    """
    src = b'name: hello\nquoted: "two words"\nnum: 42\nitems:\n  - a\n  - bb\n'
    root = yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).node
    assert src[root["name"].offset : root["name"].end_offset] == b"hello"
    # The quoted scalar's extent spans both quotes (exact, not approximate).
    q = root["quoted"]
    assert src[q.offset : q.end_offset] == b'"two words"'
    assert src[root["num"].offset : root["num"].end_offset] == b"42"
    # A block collection ends with its last entry.
    items = root["items"]
    assert src[items.offset : items.end_offset] == b"- a\n  - bb"


@pytest.mark.parametrize(
    ("src", "path", "expected"),
    [
        pytest.param(b"a: [1, 2]\n", ("a",), b"[1, 2]", id="flow-sequence"),
        pytest.param(b"a: [1, 2, ] # x\n", ("a",), b"[1, 2, ]", id="trailing-comma"),
        pytest.param(b"a: {b: 1 }\n", ("a",), b"{b: 1 }", id="flow-mapping"),
        pytest.param(b"a: []\n", ("a",), b"[]", id="empty-flow-sequence"),
        pytest.param(b"a: [{b: [1]}]\n", ("a", 0), b"{b: [1]}", id="nested-flow"),
        pytest.param(b"a: [b: 1, c]\n", ("a", 0), b"b: 1", id="flow-pair"),
        pytest.param(b"a: [b: , c]\n", ("a", 0), b"b:", id="flow-pair-no-value"),
        pytest.param(b"{a: 1}: b\n", (), b"{a: 1}: b", id="flow-key-first"),
        pytest.param(b"r:\n  - a\n  -\nb: 1\n", ("r",), b"- a\n  -", id="empty-item"),
        pytest.param(b"r:\n  a: !t\n\nb: 1\n", ("r",), b"a: !t", id="tag-alone"),
        pytest.param(b"r:\n  a: &x\n\nb: 1\n", ("r",), b"a: &x", id="anchor-alone"),
        pytest.param(b"r:\n  ?\n\nb: 1\n", ("r",), b"?", id="empty-explicit-key"),
        pytest.param(
            b"r:\n  a: |\n    x\n  b: 1\n", ("r", "a"), b"|\n    x\n", id="block-scalar"
        ),
    ],
)
def test_range_covers_the_whole_node(
    src: bytes, path: tuple[str | int, ...], expected: bytes
) -> None:
    """A node's range holds its closing bracket, and nothing of what follows it."""
    node = yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).node
    for key in path:
        node = node[key]

    assert src[node.offset : node.end_offset] == expected


def test_alias_range_covers_its_name() -> None:
    """An alias ends past its name, in bytes and in characters."""
    src = "a: &é 1\nb: [*é, 2]\n".encode()
    alias = yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).node["b"][0]

    assert src[alias.offset : alias.end_offset] == "*é".encode()
    assert alias.range() == (2, 5, 2, 7)


def test_empty_value_with_a_tag_sits_after_the_tag() -> None:
    """A value that is only a tag is placed on its own line, not at the next key."""
    node = yamlrocks.loads(b"port: !t\n\nhost: 1\n", option=RT).node["port"]

    assert (node.line, node.column) == (1, 9)
    assert node.range() == (1, 9, 1, 9)


def test_file_tracks_included_source(tmp_path):
    """With includes, a node reports the file it was loaded from."""
    (tmp_path / "main.yaml").write_text("data: !include child.yaml\n")
    (tmp_path / "child.yaml").write_text("key: value\n")
    doc = yamlrocks.load(
        str(tmp_path / "main.yaml"), option=RT | yamlrocks.OPT_INCLUDES
    )
    assert doc.node["data"]["key"].file.endswith("child.yaml")


# -- Comments: reading -------------------------------------------------------


def test_read_inline_comment():
    """``comment`` is the inline comment trailing the value, bare of ``#``."""
    assert load().node["server"]["port"].comment == "the http port"


def test_inline_comment_absent_is_none():
    """A value with no inline comment reports None."""
    assert load().node["server"]["host"].comment is None


def test_read_sequence_item_comment():
    """Sequence items carry their own inline comment."""
    ports = load().node["ports"]
    assert ports[0].comment == "http"
    assert ports[1].comment == "https"


def test_comment_before_targets_the_key():
    """``comment_before`` reads the standalone comment above a mapping key."""
    doc = load(b"# leading note\nkey: value\n")
    assert doc.node["key"].comment_before == "leading note"


def test_comment_before_absent_is_none():
    """A key with no comment above it reports None."""
    assert load().node["server"]["host"].comment_before is None


def test_read_comment_on_a_block_mapping_value():
    """A comment after a key whose value is a block mapping is that node's.

    YAML has nowhere else to put it: the value starts on the next line, so the
    trailing comment sits on the key's line.
    """
    doc = load(b"server: # the http front end\n  host: localhost\n")
    assert doc.node["server"].comment == "the http front end"


def test_read_comment_on_a_block_sequence_value():
    """The same holds when the value is a block sequence."""
    doc = load(b"my_cool_list: # hey its a comment\n  - cool-thing\n  - other\n")
    assert doc.node["my_cool_list"].comment == "hey its a comment"


def test_key_line_comment_does_not_leak_to_the_first_child():
    """The comment belongs to the entry, not to the first key inside it.

    ``comment_before`` of a mapping's first key resolves to the mapping node, so
    a key-line comment filed as that mapping's head comment would surface as a
    comment above a child it was never written above.
    """
    doc = load(b"server: # the http front end\n  host: localhost\n")
    assert doc.node["server"]["host"].comment_before is None


def test_read_comment_on_a_sequence_item_written_below_its_dash():
    """A comment after a `-` belongs to that item, not to what follows it."""
    doc = load(b"- # the first one\n  a: 1\n- b: 2\n")
    assert doc.node[0].comment == "the first one"
    assert doc.node[0].comment_before is None
    assert doc.node[0]["a"].comment_before is None


def test_read_comment_on_a_value_written_below_its_key():
    """A plain scalar written under its key still reports the key-line comment."""
    doc = load(b"key: # explain\n  value\n")
    assert doc.node["key"].comment == "explain"


def test_standalone_comment_above_a_value_is_not_its_comment():
    """A comment on a line of its own stays a "before" comment, not a trailing one."""
    doc = load(b"server:\n  # about host\n  host: localhost\n")
    assert doc.node["server"].comment is None
    assert doc.node["server"]["host"].comment_before == "about host"


# -- Comments: writing -------------------------------------------------------


def test_set_inline_comment_round_trips():
    """Setting ``comment`` re-emits the value with the new trailing comment."""
    doc = load()
    doc.node["server"]["port"].comment = "now uses TLS"
    out = doc.to_yaml().decode()
    assert "port: 8080 # now uses TLS" in out
    assert "the http port" not in out


def test_clear_inline_comment():
    """Setting ``comment`` to None removes the trailing comment."""
    doc = load()
    doc.node["server"]["port"].comment = None
    assert "#" not in doc.to_yaml().decode().split("port: 8080")[1].splitlines()[0]


def test_set_comment_on_a_block_value_writes_it_on_the_key_line():
    """A comment set on a collection lands where YAML puts it: after the key."""
    doc = load(b"server:\n  host: localhost\n")
    doc.node["server"].comment = "the http front end"
    assert doc.to_yaml() == b"server: # the http front end\n  host: localhost\n"


def test_clear_comment_on_a_block_value():
    """Clearing it removes the comment and leaves the key bare."""
    doc = load(b"server: # the http front end\n  host: localhost\n")
    doc.node["server"].comment = None
    doc.node["server"]["host"].value = "127.0.0.1"
    assert doc.to_yaml() == b"server:\n  host: 127.0.0.1\n"


def test_set_comment_before_adds_a_line_above_the_key():
    """Setting ``comment_before`` emits a standalone comment above the key."""
    doc = load(b"key: value\n")
    doc.node["key"].comment_before = "explain the key"
    assert doc.to_yaml().decode() == "# explain the key\nkey: value\n"


def test_set_multiline_comment_before():
    """A multi-line string becomes one comment line per line."""
    doc = load(b"key: value\n")
    doc.node["key"].comment_before = "line one\nline two"
    assert doc.to_yaml().decode() == "# line one\n# line two\nkey: value\n"


def test_comment_before_on_an_item_is_the_block_above_its_dash():
    """A sequence item reports the comments above its `-`, not the ones inside it.

    A comment written below `- # note` sits in the entry's interior, and the
    setter writes above the dash, so reporting it here would make reading a
    comment and writing it straight back move it.
    """
    doc = load(b"- # inline\n  # below\n  value\n- x\n")
    assert doc.node[0].comment == "inline"
    assert doc.node[0].comment_before is None
    assert doc.node[1].comment_before is None


def test_setting_comment_before_keeps_an_item_interior_comment():
    """Writing the block above a dash leaves the comments below it alone."""
    doc = load(b"- # inline\n  # below\n  value\n- x\n")
    doc.node[0].comment_before = "section"
    assert doc.to_yaml() == b"# section\n- # inline\n  # below\n  value\n- x\n"


@pytest.mark.parametrize(
    ("src", "path", "attribute"),
    [
        (
            "parent: # note\n  # leading\n  first:   1\n",
            ("parent", "first"),
            "comment_before",
        ),
        ("- # dash\n  # below\n  k:   1\n", (0, "k"), "comment_before"),
        ("- 0\n# above\n- # dash\n  # below\n  v\n", (1,), "comment_before"),
        ("a:   1    #   note\n", ("a",), "comment"),
        ("a:\n  b:   1\n  # foot\nc: 2\n", ("a",), "comment_after"),
    ],
    ids=["key line comment", "below a dash", "above a dash", "inline", "foot"],
)
def test_setting_a_comment_to_its_own_value_leaves_the_file_alone(
    tmp_path, src, path, attribute
):
    """Assigning a comment the value it reads is no edit: save() writes nothing."""
    (tmp_path / "doc.yaml").write_bytes(src.encode())
    doc = yamlrocks.load(tmp_path / "doc.yaml", option=RT)
    node = doc.node
    for step in path:
        node = node[step]

    setattr(node, attribute, getattr(node, attribute))

    assert doc.save() == []
    assert doc.to_yaml() == src.encode()


def test_comment_before_round_trips_through_the_api():
    """Reading ``comment_before`` and writing it back changes nothing."""
    src = b"- a\n# above\n- # inline\n  # below\n  value\n"
    doc = load(src)
    assert doc.node[1].comment_before == "above"
    doc.node[1].comment_before = doc.node[1].comment_before
    doc.node[0].value = "a"
    assert doc.to_yaml() == src


def test_comment_before_on_first_key_replaces_leading_comment():
    """The leading comment lives above the first key; setting it replaces it."""
    doc = load(b"# old leading\nkey: value\nother: 2\n")
    assert doc.node["key"].comment_before == "old leading"
    doc.node["key"].comment_before = "new leading"
    assert doc.to_yaml().decode() == "# new leading\nkey: value\nother: 2\n"


# -- Foot comments (comment_after) -------------------------------------------


def test_set_comment_after_on_nested_mapping_indents_with_contents():
    """comment_after on a block mapping trails its last entry, at the key indent."""
    doc = load(b"parent:\n  a: 1\n  b: 2\nnext: 3\n")
    doc.node["parent"].comment_after = "end of parent"
    assert doc.to_yaml().decode() == (
        "parent:\n  a: 1\n  b: 2\n  # end of parent\nnext: 3\n"
    )


def test_set_comment_after_on_sequence_aligns_with_dashes():
    """comment_after on a block sequence trails its last item, multi-line aware."""
    doc = load(b"items:\n  - x\n  - y\n")
    doc.node["items"].comment_after = "line one\nline two"
    assert doc.to_yaml().decode() == (
        "items:\n  - x\n  - y\n  # line one\n  # line two\n"
    )


def test_set_comment_after_on_root_is_a_file_footer():
    """comment_after on the document root emits a trailing comment at column 0."""
    doc = load(b"a: 1\nb: 2\n")
    doc.node.comment_after = "end of file"
    assert doc.to_yaml().decode() == "a: 1\nb: 2\n# end of file\n"


def test_read_document_trailing_comment_as_root_comment_after():
    """A comment block at the end of the file reads back as the root's comment_after."""
    doc = load(b"a: 1\n# footer\n")
    assert doc.node.comment_after == "footer"


def test_nested_final_block_comment_reads_as_that_blocks_comment_after():
    """A trailing comment at the end of a nested final block is owned by that block,
    not dumped on the document root."""
    doc = load(b"parent:\n  a: 1\n  # end of parent\n")
    assert doc.node["parent"].comment_after == "end of parent"
    assert doc.node.comment_after is None


def test_multi_level_trailing_comments_route_to_their_blocks():
    """Trailing comments at different indents each attach to the block they sit in."""
    doc = load(
        b"parent:\n  child:\n    x: 1\n"
        b"    # foot of child\n  # foot of parent\n# foot of doc\n"
    )
    assert doc.node["parent"]["child"].comment_after == "foot of child"
    assert doc.node["parent"].comment_after == "foot of parent"
    assert doc.node.comment_after == "foot of doc"


def test_comment_after_absent_is_none():
    """A node with no trailing comment reports comment_after as None."""
    assert load(b"a: 1\n").node.comment_after is None


def test_clear_comment_after():
    """Setting comment_after to None removes the trailing comment block."""
    doc = load(b"a: 1\n# footer\n")
    doc.node.comment_after = None
    assert doc.to_yaml().decode() == "a: 1\n"


def test_comment_after_on_mapping_that_is_a_sequence_item():
    """comment_after renders on a block mapping nested as a sequence item."""
    doc = load(b"items:\n  - a: 1\n    b: 2\n")
    doc.node["items"][0].comment_after = "end of item"
    assert doc.to_yaml().decode() == ("items:\n  - a: 1\n    b: 2\n    # end of item\n")


def test_comment_after_on_sequence_that_is_a_sequence_item():
    """comment_after renders on a block sequence nested as a sequence item."""
    doc = load(b"outer:\n  - - 1\n    - 2\n")
    doc.node["outer"][0].comment_after = "end of inner"
    assert doc.to_yaml().decode() == ("outer:\n  - - 1\n    - 2\n    # end of inner\n")


def test_comment_after_on_scalar_is_rejected():
    """A foot comment has no rendered position on a scalar, so setting it raises."""
    doc = load(b"a: 1\nb: 2\n")
    with pytest.raises(ValueError, match="comment_after"):
        doc.node["a"].comment_after = "nowhere to go"
    # Clearing is always allowed, even on a scalar.
    doc.node["a"].comment_after = None


def test_comment_after_on_flow_collection():
    """comment_after on a flow collection goes above its closing bracket, and off again."""
    doc = load(b"tags: [web, edge]\nz: {}\n")
    doc.node["tags"].comment_after = "one\ntwo"
    doc.node["z"].comment_after = "empty"
    output = doc.to_yaml()
    assert output == (
        b"tags: [\n    web,\n    edge,\n    # one\n    # two\n  ]\n"
        b"z: {\n    # empty\n  }\n"
    )
    assert load(output).node["tags"].comment_after == "one\ntwo"

    doc.node["tags"].comment_after = None
    doc.node["z"].comment_after = None
    assert doc.to_yaml() == b"tags: [web, edge]\nz: {}\n"


def test_comment_after_on_a_flow_root_ends_the_document():
    """On a flow root it is read from both sides of the bracket, and set below it."""
    doc = load(b"[1,\n  # in\n]\n# after\n")
    assert doc.node.comment_after == "in\nafter"

    doc.node.comment_after = "end"
    assert doc.to_yaml() == b"[1,\n]\n# end\n"


# -- Value editing -----------------------------------------------------------


def test_set_value_writes_through():
    """Setting ``value`` updates the node in place."""
    doc = load()
    doc.node["server"]["port"].value = 8443
    assert doc.node["server"]["port"].value == 8443
    assert "port: 8443" in doc.to_yaml().decode()


def test_set_value_preserves_inline_comment():
    """Replacing a value keeps the comment that trailed it."""
    doc = load()
    doc.node["server"]["port"].value = 8443
    assert doc.node["server"]["port"].comment == "the http port"


def test_set_value_on_container():
    """A container value can be replaced wholesale."""
    doc = load()
    doc.node["server"].value = {"only": "this"}
    assert doc.node["server"].value == {"only": "this"}


# -- Style, anchor, tag ------------------------------------------------------


def test_scalar_style_names():
    """``style`` reports a scalar's quoting style."""
    doc = load(b"a: plain\nb: \"double\"\nc: 'single'\n")
    assert doc.node["a"].style == "plain"
    assert doc.node["b"].style == "double"
    assert doc.node["c"].style == "single"


def test_block_scalar_styles():
    """Literal and folded block scalars report their style."""
    doc = load(b"lit: |\n  hello\nfold: >\n  world\n")
    assert doc.node["lit"].style == "literal"
    assert doc.node["fold"].style == "folded"


def test_collection_styles():
    """Flow and block collections report their layout."""
    doc = load(b"flow: [1, 2]\nblock:\n  - 1\n  - 2\n")
    assert doc.node["flow"].style == "flow"
    assert doc.node["block"].style == "block"


def test_flow_style_survives_re_emit():
    """A flow collection stays flow after the document is re-emitted."""
    doc = load(b"tags: [web, edge]\nport: 8080\n")
    doc.node["port"].value = 9090
    assert b"[web, edge]" in doc.to_yaml()


def test_anchor_and_tag_are_readable():
    """``anchor`` and ``tag`` expose a node's markup."""
    doc = load(b"base: &b\n  x: 1\nref: *b\ntagged: !!str 5\n")
    assert doc.node["base"].anchor == "b"
    assert doc.node["tagged"].tag in ("!!str", "tag:yaml.org,2002:str")


def test_anchor_absent_is_none():
    """A node without an anchor reports None."""
    assert load().node["server"]["port"].anchor is None


# -- Anchors: discovery, navigation, detach ----------------------------------

ANCHORED = b"""\
defaults: &d
  retries: 3
  timeout: 30  # default
prod:
  <<: *d
  timeout: 60
staging: *d
"""


def test_document_anchors_lists_definitions():
    """``YAMLRocksDocument.anchors`` maps each anchor name to its defining YAMLRocksNodes."""
    anchors = load(ANCHORED).anchors
    assert set(anchors) == {"d"}
    assert anchors["d"][0].value == {"retries": 3, "timeout": 30}


def test_anchors_is_empty_without_anchors():
    """A document with no anchors has an empty mapping."""
    assert load(b"a: 1\n").anchors == {}


def test_anchors_includes_one_on_a_mapping_key():
    """An anchor on a mapping key is discoverable, like one on a value."""
    doc = load(b"&kanchor key: value\nother: &vanchor 1\n")
    assert set(doc.anchors) == {"kanchor", "vanchor"}
    # The key anchor's node is the key scalar itself.
    assert doc.anchors["kanchor"][0].value == "key"
    assert doc.anchors["kanchor"][0].anchor == "kanchor"


def test_aliases_of_a_key_anchor_are_found():
    """A key anchor's ``aliases`` list the ``*name`` nodes referencing it."""
    doc = load(b"&kanchor key: value\nuse: *kanchor\nalso: *kanchor\n")
    assert len(doc.anchors["kanchor"][0].aliases) == 2


def test_alias_to_a_key_anchor_resolves():
    """An alias pointing at a key anchor resolves to that key's value."""
    assert yamlrocks.loads(b"&kanchor key: value\nuse: *kanchor\n") == {
        "key": "value",
        "use": "key",
    }


def test_is_alias_detects_aliases():
    """``is_alias`` is True only for ``*name`` nodes."""
    doc = load(ANCHORED)
    assert doc.node["staging"].is_alias is True
    assert doc.node["defaults"].is_alias is False


def test_target_points_at_the_definition():
    """An alias's ``target`` is the anchor-defining YAMLRocksNode."""
    doc = load(ANCHORED)
    target = doc.node["staging"].target
    assert target is not None
    assert target.anchor == "d"
    assert target.value == {"retries": 3, "timeout": 30}


def test_target_is_none_for_non_alias():
    """A non-alias node has no target."""
    assert load(ANCHORED).node["defaults"].target is None


def test_aliases_finds_uses_of_a_definition():
    """A definition's ``aliases`` are the ``*name`` nodes referencing it."""
    doc = load(ANCHORED)
    uses = doc.node["defaults"].aliases
    assert len(uses) == 2  # the `<<: *d` merge and `staging: *d`
    assert all(node.is_alias for node in uses)


def test_aliases_empty_for_plain_node():
    """A node that defines no anchor has no aliases."""
    assert load(ANCHORED).node["prod"].aliases == []


def test_indexing_an_alias_follows_transparently():
    """Indexing an alias reaches into the anchor it points at."""
    assert load(ANCHORED).node["staging"]["retries"].value == 3


def test_edit_through_alias_hits_shared_definition():
    """A write through a followed alias changes the shared anchor."""
    doc = load(ANCHORED)
    doc.node["staging"]["retries"].value = 99
    assert doc.node["defaults"]["retries"].value == 99


def test_detach_makes_an_independent_copy():
    """``detach`` replaces an alias with a copy that edits independently."""
    doc = load(ANCHORED)
    doc.node["staging"].detach()
    assert doc.node["staging"].is_alias is False

    doc.node["staging"]["retries"].value = 7
    assert doc.node["staging"]["retries"].value == 7
    assert doc.node["defaults"]["retries"].value == 3  # original untouched


def test_detach_preserves_styles_and_comments():
    """A detached copy keeps the anchored node's comments and the anchor stays."""
    doc = load(ANCHORED)
    doc.node["staging"].detach()
    out = doc.to_yaml().decode()
    assert "defaults: &d" in out  # the definition keeps its anchor
    assert out.count("# default") == 2  # comment copied into the detached block
    assert "staging: *d" not in out  # the alias is gone


def test_detach_on_non_alias_raises():
    """``detach`` is only valid on an alias node."""
    with pytest.raises(TypeError, match="alias"):
        load(ANCHORED).node["defaults"].detach()


def test_detach_refuses_a_copy_nested_deeper_than_the_parser_reads():
    """A copy that would nest past 1,000 levels is refused, and the document stays as it was."""
    # Each anchor nests the one before, so the last nests 1,501 levels deep.
    lines = ["a0: &a0 [x]"] + [f"a{i}: &a{i} [*a{i - 1}]" for i in range(1, 1500)]
    doc = yamlrocks.loads("\n".join([*lines, "d: *a1499"]) + "\n", option=RT)
    before = doc.to_yaml()

    with pytest.raises(yamlrocks.YAMLRocksParseError, match="nesting depth"):
        doc.node["d"].detach()
    assert doc.to_yaml() == before
    assert doc.node["d"].is_alias


def test_detach_counts_the_nesting_around_the_alias():
    """A copy fits where its nesting plus that of the alias's place stays within 1,000 levels."""
    definition = "[" * 997 + "x" + "]" * 997
    source = f"a: &a {definition}\nb: *a\nc: [[*a]]\n"
    doc = yamlrocks.loads(source, option=RT)

    # `b` sits in the root mapping: 1 + 998 + the scalar is 1,000 levels.
    doc.node["b"].detach()
    assert deep.equal(yamlrocks.loads(doc.to_yaml()), yamlrocks.loads(source))
    # Two lists further in, the same copy is two levels too deep.
    with pytest.raises(yamlrocks.YAMLRocksParseError, match="nesting depth"):
        doc.node["c"][0][0].detach()


def test_detached_clone_expands_inner_aliases():
    """Aliases nested inside a detached block are expanded to copies."""
    src = b"a: &a 1\nbox: &box\n  inner: *a\nuse: *box\n"
    doc = yamlrocks.loads(src, option=RT)
    doc.node["use"].detach()
    # `use` now holds a concrete {inner: 1}, independent of &a.
    assert doc.node["a"].value == 1  # the original anchor is untouched
    assert doc.node["use"]["inner"].value == 1
    assert doc.node["use"].is_alias is False


# -- Anchors: creation -------------------------------------------------------


def test_create_anchor_and_alias():
    """Mark a node as an anchor, then point another node at it."""
    doc = load(b"defaults:\n  retries: 3\nprod:\n  retries: 5\n")
    doc.node["defaults"].anchor = "d"
    doc.node["prod"].make_alias("d")
    assert doc.to_yaml() == b"defaults: &d\n  retries: 3\nprod: *d\n"


def test_created_alias_resolves_on_reload():
    """A created `&`/`*` pair round-trips and resolves like a parsed one."""
    doc = load(b"base:\n  x: 1\nref: replaced\n")
    doc.node["base"].anchor = "b"
    doc.node["ref"].make_alias("b")
    reloaded = yamlrocks.loads(doc.to_yaml(), option=RT)
    assert reloaded.node["ref"].is_alias is True
    assert reloaded.node["ref"].value == {"x": 1}


def test_clear_anchor():
    """Setting ``anchor`` to None removes the `&name` marker."""
    doc = load(b"base: &b\n  x: 1\n")
    assert doc.node["base"].anchor == "b"
    doc.node["base"].anchor = None
    assert doc.node["base"].anchor is None
    assert b"&b" not in doc.to_yaml()


@pytest.mark.parametrize(
    "source",
    [
        b"a: [&x ]\n",
        b"a: [&x , 1]\n",
        b"a: [&x , 1] # note\n",
        b"a: [\n  &x , # note\n  1]\n",
    ],
)
def test_clear_anchor_on_empty_flow_sequence_item_keeps_the_item(source: bytes):
    """Clearing the anchor of an empty flow sequence item still writes the null."""
    doc = load(source)
    doc.node["a"][0].anchor = None

    reloaded = yamlrocks.loads(doc.to_yaml(), option=RT)
    assert reloaded.node["a"].value[0] is None
    assert len(reloaded.node["a"].value) == len(doc.node["a"].value)


def test_clear_anchor_on_empty_flow_mapping_value_leaves_it_out():
    """Clearing the anchor of an empty flow mapping value writes it empty."""
    doc = load(b"a: {b: &x , c: 1}\n")
    doc.node["a"]["b"].anchor = None
    assert doc.to_yaml() == b"a: {b: , c: 1}\n"


def test_reassigning_same_anchor_name_to_its_node_is_allowed():
    """Setting a node's own existing anchor name again is not a conflict."""
    doc = load(b"base: &b\n  x: 1\n")
    doc.node["base"].anchor = "b"  # same name, same node
    assert doc.node["base"].anchor == "b"


def test_duplicate_anchor_name_rejected():
    """Two nodes cannot share an anchor name (would emit two `&name`)."""
    doc = load(b"a: 1\nb: 2\n")
    doc.node["a"].anchor = "x"
    with pytest.raises(ValueError, match="already used"):
        doc.node["b"].anchor = "x"


def test_empty_anchor_name_rejected():
    """An anchor name cannot be empty."""
    doc = load(b"a: 1\n")
    with pytest.raises(ValueError, match="empty"):
        doc.node["a"].anchor = ""


@pytest.mark.parametrize("name", ["a b", "a\nb", "[x]", "tag,s", "{m}"])
def test_invalid_anchor_name_rejected(name):
    """An anchor name with whitespace, a break, or a flow indicator is rejected.

    Such a name would split when the `&name` is emitted and read back, corrupting
    the document (`anchor = "a b"` -> `&a b value`, reloading as `b value`).
    """
    doc = load(b"a: 1\n")
    with pytest.raises(ValueError, match="invalid anchor name"):
        doc.node["a"].anchor = name


@pytest.mark.parametrize("line_break", ["\x85", "\u2028", "\u2029"], ids=ascii)
def test_anchor_name_rejects_yaml_11_line_breaks(line_break):
    """A YAML 1.1 parser would split the name at NEL, LS or PS, so setting one is refused."""
    source = b"a: 1\n"
    doc = load(source)

    refusal = rf"invalid anchor name .* line break U\+{ord(line_break):04X}"
    with pytest.raises(ValueError, match=refusal):
        doc.node["a"].anchor = f"x{line_break}y"
    assert doc.to_yaml() == source


@pytest.mark.parametrize("line_break", ["\x85", "\u2028", "\u2029"], ids=ascii)
def test_loaded_anchor_name_with_a_yaml_11_line_break_round_trips(line_break):
    """A document that already has such an anchor name still loads and re-emits as it was."""
    source = f"a: &x{line_break}y 1\nb: *x{line_break}y\n".encode()

    doc = load(source)

    assert doc.node["a"].anchor == f"x{line_break}y"
    assert doc.to_yaml() == source


def test_alias_to_undefined_anchor_rejected():
    """An alias needs an existing anchor to point at."""
    doc = load(b"a: 1\nb: 2\n")
    with pytest.raises(ValueError, match="no anchor"):
        doc.node["b"].make_alias("ghost")


def test_alias_forward_reference_rejected():
    """The anchor must precede the alias in document order."""
    doc = load(b"first: 1\nsecond: 2\n")
    doc.node["second"].anchor = "s"
    with pytest.raises(ValueError, match="before"):
        doc.node["first"].make_alias("s")  # first comes before second


def test_alias_made_of_an_anchored_mapping_key():
    """A mapping key, found by its text, can be made an alias, and a refusal leaves it intact."""
    doc = load(b"a: &x 1\n&y b: 2\nc: *y\n")

    with pytest.raises(ValueError, match="would remove anchor '&y'"):
        doc.anchors["y"][0].make_alias("x")

    assert doc.to_yaml() == b"a: &x 1\n&y b: 2\nc: *y\n"
    assert set(doc.anchors) == {"x", "y"}

    doc = load(b"a: &x 1\n&y b: 2\n")
    doc.anchors["y"][0].make_alias("x")

    assert doc.to_yaml() == b"a: &x 1\n*x : 2\n"


def test_alias_that_would_orphan_another_alias_rejected():
    """Making an alias of an anchored node is refused while another alias still needs that anchor."""
    src = b"b: &y 2\na: &x 1\nc: *x\n"
    doc = load(src)
    with pytest.raises(ValueError, match="would remove anchor '&x'"):
        doc.node["a"].make_alias("y")
    assert doc.to_yaml() == src
    assert doc["c"] == 1


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        pytest.param(
            b"a: &x 1\nb: !mytag 2\n",
            b"a: &x 1\nb: *x\n",
            id="custom-tag",
        ),
        pytest.param(
            b"a: &x 1\nb: !!str 2\n",
            b"a: &x 1\nb: *x\n",
            id="core-tag",
        ),
        pytest.param(
            b"a: &x 1\nb: !mytag {k: 1}\n",
            b"a: &x 1\nb: *x\n",
            id="tagged-collection",
        ),
    ],
)
def test_make_alias_drops_the_node_tag(src, expected):
    """make_alias drops the node's own tag, since an alias cannot carry one."""
    doc = load(src)
    doc.node["b"].make_alias("x")

    out = doc.to_yaml()
    assert out == expected
    assert doc.node["b"].tag is None
    assert yamlrocks.loads(out) == {"a": 1, "b": 1}
    assert doc["b"] == 1


def test_refused_make_alias_keeps_the_node_tag():
    """A refused make_alias on a tagged node leaves its tag and the document as they were."""
    src = b"b: &y 2\na: !mytag &x 1\nc: *x\n"
    doc = load(src)
    with pytest.raises(ValueError, match="would remove anchor '&x'"):
        doc.node["a"].make_alias("y")

    assert doc.to_yaml() == src
    assert doc.node["a"].tag == "!mytag"
    assert doc.node["a"].anchor == "x"


@pytest.mark.parametrize(
    ("src", "edit"),
    [
        pytest.param(
            b"b: &y 2\np: &x 0\na: &x [*x]\nc: *x\n",
            lambda doc: doc.node["a"].make_alias("y"),
            id="make_alias",
        ),
        pytest.param(
            b"p: &x 0\na: &x [*x]\nc: *x\n",
            lambda doc: doc.__delitem__("a"),
            id="delete",
        ),
        pytest.param(
            b"p: &x 0\na: {k: &x [*x]}\nc: *x\n",
            lambda doc: doc.__setitem__("a", 1),
            id="replace",
        ),
    ],
)
def test_removing_a_redefinition_with_an_alias_inside_is_refused(src, edit):
    """An edit removing a redefinition, alias inside and all, is refused while a later alias uses it."""
    doc = load(src)

    with pytest.raises(
        ValueError, match=r"would remove anchor '&x'.*read an earlier '&x' instead"
    ):
        edit(doc)

    assert doc.to_yaml() == src


def test_alias_to_ancestor_rejected_as_cycle():
    """An alias cannot point at its own ancestor: that is a cycle, since the
    anchored container holds the alias that would re-insert it forever."""
    doc = load(b"root: &r\n  child: 1\n")
    with pytest.raises(ValueError, match="cycle"):
        doc.node["root"]["child"].make_alias("r")


@pytest.mark.parametrize(
    ("src", "assign"),
    [
        pytest.param(
            b"a:\n  c: &x 1\nb: *x\n",
            lambda doc: doc.__setitem__("a", 2),
            id="mapping-value",
        ),
        pytest.param(
            b"a:\n  b: [&x 1]\nc: *x\n",
            lambda doc: doc["a"].__setitem__("b", 2),
            id="nested-through-a-view",
        ),
        pytest.param(
            b"- [&x 1]\n- *x\n", lambda doc: doc.__setitem__(0, 2), id="sequence-item"
        ),
        pytest.param(
            b"a:\n  c: &x 1\nb: *x\n",
            lambda doc: setattr(doc.node["a"], "value", 2),
            id="node-value",
        ),
        pytest.param(
            b"a: {k: &x 1}\nb: *x\nc: &x 2\n",
            lambda doc: doc.__setitem__("a", 2),
            id="only-redefined-after-the-alias",
        ),
    ],
)
def test_replacing_an_anchor_still_aliased_is_refused(src, assign):
    """Replacing a value that holds an anchor an alias still uses is refused and undone."""
    doc = load(src)
    with pytest.raises(
        ValueError, match="replacing this node would remove anchor '&x'"
    ):
        assign(doc)

    assert doc.to_yaml() == src
    assert yamlrocks.loads(doc.to_yaml()) == yamlrocks.loads(src)


@pytest.mark.parametrize(
    "src",
    [
        pytest.param(b"a: &x 1\nb: *x\nc: &x 2\n", id="redefined-after-the-alias"),
        pytest.param(b"a: &x 1\nb: &x [*x]\n", id="redefined-around-the-alias"),
    ],
)
def test_deleting_an_anchor_only_redefined_after_its_alias_is_refused(src):
    """Deleting an anchor is refused when no other definition comes before the alias."""
    doc = load(src)
    with pytest.raises(ValueError, match="deleting this node would remove anchor '&x'"):
        del doc["a"]

    assert doc.to_yaml() == src


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        pytest.param(b"a: &x 1\nb: *x\n", b"a: &x 2\nb: *x\n", id="own-anchor-stays"),
        pytest.param(b"a: {c: &x 1, d: *x}\n", b"a: 2\n", id="alias-goes-too"),
        pytest.param(
            b"a: {c: &x 1}\nb: &x 3\nc: *x\n", b"a: 2\nb: &x 3\nc: *x\n", id="redefined"
        ),
    ],
)
def test_replacing_an_anchor_no_alias_needs_is_allowed(src, expected):
    """Replacing a value whose anchors no remaining alias needs goes through and reloads."""
    doc = load(src)
    doc["a"] = 2
    out = doc.to_yaml()

    assert out == expected
    assert yamlrocks.loads(out) == doc.to_dict()


def test_make_alias_replaces_value():
    """make_alias replaces the node's current value with the alias."""
    doc = load(b"base: &b\n  x: 1\nother:\n  y: 2\n")
    doc.node["other"].make_alias("b")
    assert doc.node["other"].is_alias is True
    assert doc.node["other"].value == {"x": 1}


# -- locate(): resolve a data path to a positioned node, scalar leaves included --
# A validator reports a failure's data path (["servers", 1, "port"]); locate()
# maps that onto the source so the error can point at file:line:column, including
# for a scalar leaf, which item access unwraps to a bare value.

_LOCATE_DOC = b"name: web\nport: not-a-number\nservers:\n  - host: a\n    port: 1\n"


def test_locate_top_level_scalar_points_at_the_value():
    """A top-level scalar leaf resolves to its own value position, 1-indexed."""
    node = load(_LOCATE_DOC).locate(["port"])
    assert (node.line, node.column) == (2, 7)


def test_locate_nested_scalar_through_a_list_index():
    """A path mixing keys and a sequence index reaches a nested scalar leaf."""
    node = load(_LOCATE_DOC).locate(["servers", 0, "host"])
    assert (node.line, node.column) == (4, 11)


def test_locate_unresolved_path_returns_none():
    """An absent path segment yields None (a caller can retry shorter prefixes)."""
    doc = load(_LOCATE_DOC)
    assert doc.locate(["servers", 0, "missing"]) is None
    assert doc.locate(["servers", 9]) is None  # index out of range
    assert doc.locate(["port", "x"]) is None  # cannot descend into a scalar


def test_locate_empty_path_returns_the_root():
    """An empty path resolves to the document root node."""
    assert load(_LOCATE_DOC).locate([]).line == 1


def test_locate_returns_a_range_for_underlining():
    """The located scalar carries a (start, end) range for underlining the span."""
    node = load(_LOCATE_DOC).locate(["port"])
    assert node.range() == (2, 7, 2, 19)  # "not-a-number" spans columns 7..19


def test_locate_rejects_a_bare_string_path():
    """A bare str path is rejected, so it is not silently walked character by character."""
    with pytest.raises(TypeError, match="sequence"):
        load(_LOCATE_DOC).locate("port")


def test_locate_scalar_in_an_included_file_carries_that_file(tmp_path):
    """A scalar resolved through an !include reports that file and its position in it."""
    (tmp_path / "sub.yaml").write_bytes(b"host: example\nport: 9000\n")
    (tmp_path / "root.yaml").write_bytes(b"name: app\nserver: !include sub.yaml\n")
    doc = yamlrocks.load(
        str(tmp_path / "root.yaml"),
        option=RT | yamlrocks.OPT_INCLUDES,
    )
    node = doc.locate(["server", "port"])
    assert node.file is not None
    assert node.file.endswith("sub.yaml")
    assert (node.line, node.column) == (2, 7)


@pytest.mark.parametrize("line_break", ["\n", "\r", "\r\n", "\x85", "\u2028", "\u2029"])
def test_inline_comment_rejects_line_breaks(line_break):
    """An inline comment with a line break is rejected, since the rest would be emitted as document content."""
    doc = yamlrocks.loads(b"k: v\n", option=yamlrocks.OPT_ROUND_TRIP)
    with pytest.raises(ValueError, match="cannot contain a line break"):
        doc.node["k"].comment = f"note{line_break}injected: 1"
    assert doc.to_yaml() == b"k: v\n"


@pytest.mark.parametrize("attr", ["comment_before", "comment_after"])
@pytest.mark.parametrize("line_break", ["\n", "\r", "\r\n"])
def test_multi_line_comments_split_on_every_line_break(attr, line_break):
    """Each YAML line break starts a new comment line, so no text escapes the comment."""
    yaml = pytest.importorskip("yaml")
    doc = yamlrocks.loads(b"m:\n  k: v\n", option=yamlrocks.OPT_ROUND_TRIP)
    setattr(doc.node["m"], attr, f"first{line_break}injected: 1")
    out = doc.to_yaml()
    assert getattr(doc.node["m"], attr) == "first\ninjected: 1"
    assert yamlrocks.loads(out) == {"m": {"k": "v"}}
    assert yaml.safe_load(out) == {"m": {"k": "v"}}


@pytest.mark.parametrize("attr", ["comment_before", "comment_after"])
@pytest.mark.parametrize("line_break", ["\x85", "\u2028", "\u2029"])
def test_multi_line_comments_reject_yaml_11_line_breaks(attr, line_break):
    """NEL, LS, and PS are rejected: a YAML 1.1 reader such as PyYAML breaks lines on them."""
    doc = yamlrocks.loads(b"m:\n  k: v\n", option=yamlrocks.OPT_ROUND_TRIP)
    with pytest.raises(ValueError, match="NEL, LS, or PS"):
        setattr(doc.node["m"], attr, f"first{line_break}injected: 1")
    assert doc.to_yaml() == b"m:\n  k: v\n"


# Comments, anchors and tags are emitted verbatim, with no escape to fall back
# on, so a setter has to refuse what a load refuses. What a load takes, it has
# to take too: the accepted ones below pin that the check does not over-reject.
NON_PRINTABLE = ["\x00", "\x07", "\x1b", "\x7f", "\x80", "\ufffe", "\uffff"]
PRINTABLE = ["\xe9", "\ufeff", "\ufffd", "\U0001f600", "\U0001fffe"]


def char_id(char):
    """Name a character by its code point, since a raw control is no usable test id."""
    return f"U+{ord(char):04X}"


# A document, the node to set text on (`None` is the root), and what to set. The
# text is wrapped so the character always sits inside the comment, name or tag.
VERBATIM_TEXT = [
    *(
        pytest.param(b"a: 1\nb: [1, 2]\nm:\n  k: v\n", path, attr, "x{}y", id=name)
        for name, path, attr in [
            ("scalar-comment", ["a"], "comment"),
            ("scalar-comment_before", ["a"], "comment_before"),
            ("scalar-anchor", ["a"], "anchor"),
            ("flow-comment", ["b"], "comment"),
            ("flow-comment_after", ["b"], "comment_after"),
            ("flow-anchor", ["b"], "anchor"),
            ("flow-item-comment", ["b", 0], "comment"),
            ("block-comment", ["m"], "comment"),
            ("block-comment_before", ["m"], "comment_before"),
            ("block-comment_after", ["m"], "comment_after"),
            ("block-anchor", ["m"], "anchor"),
            ("root-comment_before", [], "comment_before"),
            ("root-comment_after", [], "comment_after"),
        ]
    ),
    pytest.param(b"a: 1\n", ["a"], "tag", "!x{}y", id="primary-tag"),
    pytest.param(b"a: v\n", ["a"], "tag", "!!x{}y", id="secondary-tag"),
    pytest.param(b"a: 1\n", ["a"], "tag", "!<x{}y>", id="verbatim-tag"),
    pytest.param(
        b"%TAG !e! tag:e,2000:\n---\na: 1\n",
        ["a"],
        "tag",
        "!e!x{}y",
        id="named-handle-tag",
    ),
]


def node_at(doc, path):
    """Return the node of `doc` at `path`, the root for an empty one."""
    node = doc.node
    for step in path:
        node = node[step]
    return node


@pytest.mark.parametrize("char", ["\t", *NON_PRINTABLE, *PRINTABLE], ids=char_id)
@pytest.mark.parametrize(("source", "path", "attr", "template"), VERBATIM_TEXT)
def test_verbatim_text_is_refused_or_round_trips(source, path, attr, template, char):
    """Text for a comment, anchor or tag is refused with the document untouched, or it loads back the same."""
    doc = load(source)
    text = template.format(char)

    # A tab is fine in a comment, but it ends an anchor name or a tag.
    is_comment = attr.startswith("comment")
    if char in PRINTABLE or (char == "\t" and is_comment):
        setattr(node_at(doc, path), attr, text)
        assert getattr(node_at(load(doc.to_yaml()), path), attr) == text
        return

    with pytest.raises(ValueError) as refusal:
        setattr(node_at(doc, path), attr, text)
    assert doc.to_yaml() == source
    assert getattr(node_at(doc, path), attr) is None

    if char != "\t":
        message = str(refusal.value)
        assert attr in message
        assert f"non-printable character {char_id(char)}" in message


@pytest.mark.parametrize("attr", ["comment", "comment_before"])
def test_comment_on_a_key_refuses_a_non_printable_character(attr):
    """A comment set through the cursor of a mapping key is checked like one on a value."""
    source = b"&k key: 1\nother: *k\n"
    doc = load(source)
    key = doc.anchors["k"][0]

    with pytest.raises(ValueError, match=rf"{attr} cannot contain .* U\+0007"):
        setattr(key, attr, "x\x07y")
    assert doc.to_yaml() == source


@pytest.mark.parametrize("attr", ["comment_before", "comment_after"])
def test_a_later_comment_line_refuses_a_non_printable_character(attr):
    """Every line of a comment is checked, and a comment already there stays when one is refused."""
    doc = load(b"m:\n  k: v\n")
    setattr(doc.node["m"], attr, "kept")
    before = doc.to_yaml()

    with pytest.raises(ValueError, match=rf"{attr} cannot contain .* U\+001B"):
        setattr(doc.node["m"], attr, "first\nsecond \x1b[31m")
    assert doc.to_yaml() == before


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (b"k: |\n  text\nz: 1\n", b"k: | # added\n  text\nz: 1\n"),
        (b"k: |-\n\nz: 1\n", b"k: |- # added\n\nz: 1\n"),
        (b"k: >\n  folded text\nz: 1\n", b"k: > # added\n  folded text\nz: 1\n"),
    ],
)
def test_block_scalar_comment_goes_on_its_header_line(source, expected):
    """A comment set on a block scalar renders on the header line, never as a line the scalar would read back as content."""
    yaml = pytest.importorskip("yaml")
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    doc.node["k"].comment = "added"
    out = doc.to_yaml()
    assert out == expected
    assert yamlrocks.loads(out) == yamlrocks.loads(source)
    assert yaml.safe_load(out) == yaml.safe_load(source)


@pytest.mark.parametrize(
    ("source", "comment"),
    [
        (b"k: | # note\n  text\nz: 1\n", "note"),
        (b"k: >-   # note\n  text\nz: 1\n", "note"),
        (b"k: |2+ #note\n    text\n\nz: 1\n", "note"),
        (b"k: !t | # note\n  text\nz: 1\n", "note"),
        (b"k: |\n  # text\nz: 1\n", None),
    ],
)
def test_block_scalar_reads_the_comment_behind_its_header(source, comment):
    """The comment behind a block scalar's header reads as its `comment`, and a `#` line in its text does not."""
    doc = yamlrocks.loads(source, option=RT)
    assert doc.node["k"].comment == comment
    assert doc.to_yaml() == source
    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (b"k: | # note\n  text\nz: 1\n", b"k: | # note\n  new\n  text\nz: 1\n"),
        (b"k: |-   # note\n  text\nz: 1\n", b"k: |   # note\n  new\n  text\nz: 1\n"),
        (b"k: > # note\n  text\nz: 1\n", b"k: | # note\n  new\n  text\nz: 1\n"),
    ],
)
def test_block_scalar_keeps_its_header_comment_when_its_value_changes(source, expected):
    """A block scalar given new text keeps the comment behind its header, also when rebuilt from the tree."""
    doc = yamlrocks.loads(source, option=RT)
    doc.node["k"].value = "new\ntext\n"
    assert reemit.emit_both_ways(doc) == expected


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        (5, b"k: 5 # note\nz: 1\n"),
        ([1, 2], b"k: # note\n- 1\n- 2\nz: 1\n"),
        ({"a": 1}, b"k: # note\n  a: 1\nz: 1\n"),
    ],
)
def test_value_replacing_a_block_scalar_takes_its_header_comment(value, expected):
    """The comment behind a block scalar's header stays with the entry when another value replaces the scalar."""
    doc = yamlrocks.loads(b"k: | # note\n  text\nz: 1\n", option=RT)
    doc["k"] = value
    assert reemit.emit_both_ways(doc) == expected


def test_block_scalar_header_comment_can_be_removed():
    """Clearing `comment` on a block scalar removes the comment behind its header."""
    doc = yamlrocks.loads(b"k: | # note\n  text\nz: 1\n", option=RT)
    doc.node["k"].comment = None
    assert reemit.emit_both_ways(doc) == b"k: |\n  text\nz: 1\n"


@pytest.mark.parametrize(
    ("source", "value", "expected"),
    [
        (
            b"k: # intro\n  | # note\n  text\nz: 1\n",
            "new",
            b"k: # intro\n  |- # note\n  new\nz: 1\n",
        ),
        (
            b"k: # intro\n  # line\n  > # note\n  text\nz: 1\n",
            "new\ntext\n",
            b"k: # intro\n  # line\n  | # note\n  new\n  text\nz: 1\n",
        ),
        (
            b"- # intro\n  | # note\n  text\n- 1\n",
            "new",
            b"- # intro\n  |- # note\n  new\n- 1\n",
        ),
        (
            b"k: # intro\r\n  | # note\r\n  text\r\nz: 1\r\n",
            "new",
            b"k: # intro\r\n  |- # note\r\n  new\r\nz: 1\r\n",
        ),
    ],
    ids=["mapping value", "below a comment line", "sequence item", "crlf"],
)
def test_block_scalar_keeps_its_header_comment_next_to_its_introducers(
    source, value, expected
):
    """A block scalar whose key or dash has a comment too keeps the one behind its header when replaced."""
    doc = yamlrocks.loads(source, option=RT)
    assert reemit.emit_from_tree(doc) == source

    key = 0 if source.startswith(b"-") else "k"
    doc[key] = value
    assert reemit.emit_both_ways(doc) == expected


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        (5, b"k: # intro\n  5 # note\nz: 1\n"),
        ({"a": 1}, b"k: # intro\n  # note\n  a: 1\nz: 1\n"),
        ([1, 2], b"k: # intro\n# note\n- 1\n- 2\nz: 1\n"),
    ],
)
def test_value_replacing_a_block_scalar_takes_both_its_comments(value, expected):
    """The comments on a block scalar's introducer and behind its header both stay when another value replaces it."""
    doc = yamlrocks.loads(b"k: # intro\n  | # note\n  text\nz: 1\n", option=RT)
    doc["k"] = value
    assert reemit.emit_both_ways(doc) == expected


@pytest.mark.parametrize(
    ("comment", "expected"),
    [
        ("other", b"k: # other\n  | # note\n  text\nz: 1\n"),
        (None, b"k:\n  | # note\n  text\nz: 1\n"),
    ],
)
def test_block_scalar_header_comment_stays_when_its_introducers_comment_changes(
    comment, expected
):
    """Changing the comment on a block scalar's key leaves the one behind its header."""
    doc = yamlrocks.loads(b"k: # intro\n  | # note\n  text\nz: 1\n", option=RT)
    doc.node["k"].comment = comment
    assert reemit.emit_both_ways(doc) == expected


@pytest.mark.parametrize("properties", [b"&a ", b"!t "], ids=["anchor", "tag"])
def test_value_replacing_an_anchored_block_scalar_writes_its_header_comment_once(
    properties,
):
    """The comment behind a block scalar's header is written once when a value replaces the scalar behind its anchor or tag."""
    source = b"k: # intro\n  " + properties + b"| # note\n  text\nz: 1\n"
    doc = yamlrocks.loads(source, option=RT)
    doc["k"] = 5
    assert reemit.emit_both_ways(doc) == (
        b"k: # intro\n  " + properties + b"5 # note\nz: 1\n"
    )


def test_block_scalar_header_comment_keeps_the_blanks_in_front_of_it():
    """A rebuilt block scalar keeps the padding in front of the comment behind its header."""
    doc = yamlrocks.loads(
        b"k: # intro\n  # line\n  |   # note\n  text\nz: 1\n", option=RT
    )
    doc["k"] = "new"
    assert reemit.emit_both_ways(doc) == (
        b"k: # intro\n  # line\n  |-   # note\n  new\nz: 1\n"
    )


def test_block_scalar_header_comment_stays_when_the_scalar_becomes_a_null():
    """A block scalar restyled to a null keeps the comment its header had, on a line below its key."""
    doc = yamlrocks.loads(b"k: !!str # intro\n  |- # note\nz: 1\n", option=RT)
    doc.node["k"].style = "null"
    assert reemit.emit_both_ways(doc) == b"k: !!str # intro\n  # note\nz: 1\n"


def test_detached_key_writes_the_header_comment_of_its_block_scalar_once():
    """An alias key detached into a copy of a block scalar writes the scalar's header comment once, above the key."""
    doc = yamlrocks.loads(
        b"base: &a # intro\n  | # header\n  word\n? *a\n: value\n", option=RT
    )
    doc.anchors["a"][0].aliases[0].detach()

    output = reemit.emit_both_ways(doc)
    assert output == (
        b"base: &a # intro\n  | # header\n  word\n"
        b"# header\n? | # intro\n  word\n: value\n"
    )
    assert yamlrocks.loads(output) == {"base": "word\n", "word\n": "value"}


def test_detached_mapping_writes_the_header_comment_of_its_key_once():
    """A detached copy of a mapping whose key is a commented block scalar writes the header comment once."""
    doc = yamlrocks.loads(
        b"base: &a # intro\n  | # header\n    word\n"
        b"box: &m\n  ? *a\n  : value\ncopy: *m\n",
        option=RT,
    )
    doc.node["copy"].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(b"copy:\n  # header\n  ? | # intro\n    word\n  : value\n")
    assert yamlrocks.loads(output)["copy"] == {"word\n": "value"}


@pytest.mark.parametrize(
    ("scalar", "key"),
    [
        (b"|\n    word\n", b"? | # intro\n    word\n"),
        (b">\n    word\n    more\n", b"? > # intro\n    word\n    more\n"),
        (b"|+\n    word\n\n", b"? |+ # intro\n    word\n\n"),
    ],
    ids=["literal", "folded", "keep"],
)
def test_detached_mapping_keeps_the_introducer_comment_of_its_block_scalar_key(
    scalar, key
):
    """A block scalar copied in as a key keeps the comment its introducer had, behind its header."""
    doc = yamlrocks.loads(
        b"base: &a # intro\n  " + scalar + b"box: &m\n  ? *a\n  : value\ncopy: *m\n",
        option=RT,
    )
    doc.node["copy"].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(b"copy:\n  " + key + b"  : value\n")

    reloaded = yamlrocks.loads(output)
    assert reloaded["copy"] == {reloaded["base"]: "value"}


def test_detached_item_keeps_both_comments_of_its_block_scalar_key():
    """A mapping copied in as a sequence item keeps both comments of a block scalar that is its first key."""
    doc = yamlrocks.loads(
        b"base: &a # intro\n  | # header\n    word\n"
        b"box: &m\n  ? *a\n  : value\ncopy:\n  - *m\n",
        option=RT,
    )
    doc.node["copy"][0].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(
        b"copy:\n  -\n    # header\n    ? | # intro\n      word\n    : value\n"
    )
    assert yamlrocks.loads(output)["copy"] == [{"word\n": "value"}]


def test_detached_mapping_keeps_the_layout_of_a_folded_key_with_two_comments():
    """A folded scalar copied in as a key keeps its lines when its header comment is written above it."""
    doc = yamlrocks.loads(
        b"base: &a # intro\n  > # header\n    word\n    more\n"
        b"box: &m\n  ? *a\n  : value\ncopy: *m\n",
        option=RT,
    )
    doc.node["copy"].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(
        b"copy:\n  # header\n  ? > # intro\n    word\n    more\n  : value\n"
    )
    assert yamlrocks.loads(output)["copy"] == {"word more\n": "value"}


def test_detached_item_keeps_the_layout_of_a_folded_key_with_two_comments():
    """A folded scalar copied in as the first key of a sequence item keeps its lines where they still fit."""
    doc = yamlrocks.loads(
        b"base: &a # intro\n  > # header\n      word\n      more\n"
        b"box: &m\n  ? *a\n  : value\ncopy:\n  - *m\n",
        option=RT,
    )
    doc.node["copy"][0].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(
        b"copy:\n  -\n    # header\n    ? > # intro\n"
        b"      word\n      more\n    : value\n"
    )
    assert yamlrocks.loads(output)["copy"] == [{"word more\n": "value"}]


def test_detached_item_keeps_the_comment_line_above_its_block_scalar_key():
    """A mapping copied in as a sequence item keeps the comment line its first key brings along."""
    doc = yamlrocks.loads(
        b"base: &a # intro\n  # line\n  |\n    word\n"
        b"box: &m\n  ? *a\n  : value\ncopy:\n  - *m\n",
        option=RT,
    )
    doc.node["copy"][0].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(
        b"copy:\n  -\n    # line\n    ? | # intro\n      word\n    : value\n"
    )


def test_detached_item_of_a_nested_sequence_keeps_its_comment_through_a_reload():
    """The comment a copied key brings into a nested sequence item survives a reload and a rebuild."""
    doc = yamlrocks.loads(
        b"base: &a # intro\n  | # header\n    word\n"
        b"box: &m\n  ? *a\n  : value\ncopy:\n  - - *m\n",
        option=RT,
    )
    doc.node["copy"][0][0].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(
        b"copy:\n  - -\n      # header\n      ? | # intro\n        word\n      : value\n"
    )

    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


@pytest.mark.parametrize(
    "source",
    [
        b"- -\n    # note\n    a: 1\n",
        b"- - -\n      # note\n      - 1\n",
        b"k:\n  - -\n      # note\n      a: 1\n  - 2\n",
    ],
    ids=["mapping item", "sequence item", "under a key"],
)
def test_comment_below_the_dashes_of_a_nested_sequence_survives_a_rebuild(source):
    """A comment below the dashes of a compact nested sequence stays there on a rebuild."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "source",
    [
        b"-\n  # note\n  a: 1\n- 2\n",
        b"-\n  # note\n  7\n- 2\n",
        b"-\n  # note\n  - 7\n- 2\n",
        b"- x\n-\n  # one\n  # two\n  a: 1\n",
        b"# above\n-\n  # note\n  a: 1\n",
        b"k:\n  -\n    # note\n    a: 1\n  - 2\n",
    ],
    ids=["mapping", "scalar", "sequence", "later item", "both sides", "under a key"],
)
def test_comment_below_a_bare_dash_stays_there_on_a_rebuild(source):
    """A comment between a bare dash and its item is not moved above the dash by a rebuild."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        (7, b"-\n  # note\n  7\n# foot\n- 2\n"),
        ({"c": 3}, b"-\n  # note\n  c: 3\n  # foot\n- 2\n"),
        ([1], b"-\n  # note\n  - 1\n  # foot\n- 2\n"),
    ],
    ids=["scalar", "mapping", "sequence"],
)
def test_replaced_item_keeps_its_comment_below_the_dash(value, expected):
    """Replacing an item whose comment stands below its bare dash leaves the comment there."""
    doc = yamlrocks.loads(b"-\n  # note\n  b: 1\n  # foot\n- 2\n", option=RT)
    doc[0] = value

    assert reemit.emit_both_ways(doc) == expected


@pytest.mark.parametrize(
    ("source", "comment"),
    [
        (b"-\n  # note\n  7 # tail\n- 2\n", "tail"),
        (b"-\n  # note\n  [7] # tail\n- 2\n", "tail"),
        (b"-\n  # note\n  | # header\n    x\n- 2\n", "header"),
        (b"-\n  # note\n  &a 7 # tail\n", "tail"),
        (b"-\n  # note\n  !t 7\n", None),
    ],
    ids=["scalar", "flow", "block scalar header", "anchor", "tag"],
)
def test_item_below_a_bare_dash_keeps_its_own_comment_and_properties(source, comment):
    """An item below a bare dash keeps its trailing comment, anchor and tag on its own line."""
    doc = yamlrocks.loads(source, option=RT)

    assert doc.node[0].comment_before == "note"
    assert doc.node[0].comment == comment
    assert reemit.emit_from_tree(doc) == source


def test_blank_line_below_a_bare_dash_does_not_move_above_it():
    """A blank line between a bare dash and its comment stays below that dash."""
    source = b"- 1\n\n-\n\n  # note\n  7\n"
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


def test_blank_line_above_a_commented_dash_with_lines_below_is_kept():
    """A blank line above a commented dash stays when comment lines follow that dash."""
    source = b"- 1\n\n- # dash\n  # note\n  7\n"
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


def test_cleared_comment_below_a_bare_dash_leaves_the_item_there():
    """Clearing the comment below a bare dash leaves the item on the line below it."""
    doc = yamlrocks.loads(b"-\n  # note\n  7\n- 2\n", option=RT)
    doc.node[0].comment_before = None

    output = reemit.emit_both_ways(doc)
    assert output == b"-\n  7\n- 2\n"


@pytest.mark.parametrize(
    ("value", "copy"),
    [
        (b"&a 7", b"k:\n  # note\n  7\n"),
        (b"&a [1]", b"k:\n  # note\n  [1]\n"),
        (b"&a\n    b: 1", b"k:\n  # note\n  b: 1\n"),
    ],
    ids=["scalar", "flow", "mapping"],
)
def test_copy_of_an_item_below_a_bare_dash_keeps_its_comment_under_a_key(value, copy):
    """An item with a comment below its bare dash keeps that comment when copied in as a mapping value."""
    doc = yamlrocks.loads(
        b"l:\n  -\n    # note\n    " + value + b"\nk: *a\n", option=RT
    )
    doc.node["k"].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(copy)
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


@pytest.mark.parametrize(
    ("value", "copy"),
    [
        (b"&a 7", b"? k\n# note\n: 7\n"),
        (b"&a [1]", b"? k\n# note\n: [1]\n"),
        (b"&a\n    b: 1", b"? k\n:\n  # note\n  b: 1\n"),
    ],
    ids=["scalar", "flow", "mapping"],
)
def test_copy_of_an_item_below_a_bare_dash_keeps_its_comment_under_an_explicit_key(
    value, copy
):
    """An item with a comment below its bare dash keeps that comment when copied in below an explicit key."""
    doc = yamlrocks.loads(
        b"l:\n  -\n    # note\n    " + value + b"\n? k\n: *a\n", option=RT
    )
    doc.node["k"].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(copy)
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


@pytest.mark.parametrize(
    "source",
    [b"- 1\n-\n  # note\n  7\n- 2\n", b"- 1\n-\n  # note\n  b: 1\n- 2\n"],
    ids=["scalar", "mapping"],
)
def test_item_below_a_bare_dash_replaced_by_nothing_keeps_its_comment(source):
    """An item emptied below its bare dash gets its comment above the dash, where a reload leaves it."""
    doc = yamlrocks.loads(source, option=RT)
    doc[1] = None

    output = reemit.emit_both_ways(doc)
    assert output == b"- 1\n# note\n-\n- 2\n"

    reloaded = yamlrocks.loads(output, option=RT)
    assert reloaded.node[1].comment_before == "note"
    assert reemit.emit_from_tree(reloaded) == output


def test_comment_below_a_bare_dash_reads_and_writes_in_place():
    """The item reads the comment below its bare dash, and a new text lands in the same place."""
    doc = yamlrocks.loads(b"-\n  # note\n  7\n- 2\n", option=RT)
    assert doc.node[0].comment_before == "note"

    doc.node[0].comment_before = "new"
    assert reemit.emit_both_ways(doc) == b"-\n  # new\n  7\n- 2\n"


@pytest.mark.parametrize(
    ("scalar", "key"),
    [(b"|\n    word\n", b'"word\\n"'), (b"1 # intro\n", b"1")],
    ids=["block scalar", "plain scalar"],
)
def test_detached_flow_item_keeps_the_comment_of_its_key(scalar, key):
    """A mapping copied into a flow sequence keeps the comment its key brings along, above the entry."""
    introducer = b"base: &a # intro\n  " if scalar.startswith(b"|") else b"base: &a "
    doc = yamlrocks.loads(
        introducer + scalar + b"box: &m\n  ? *a\n  : value\ncopy: [*m]\n",
        option=RT,
    )
    doc.node["copy"][0].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(b"copy: [{\n    # intro\n    " + key + b": value\n  }]\n")

    reloaded = yamlrocks.loads(output)
    assert reloaded["copy"] == [{reloaded["base"]: "value"}]
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


def test_detached_flow_item_keeps_the_comments_of_its_key_in_order():
    """The comments a block scalar key brings into a flow sequence stay in the order they were written."""
    doc = yamlrocks.loads(
        b"base: &a # intro\n  # line\n  | # header\n    word\n"
        b"box: &m\n  ? *a\n  : value\ncopy: [*m]\n",
        option=RT,
    )
    doc.node["copy"][0].detach()

    assert reemit.emit_both_ways(doc).endswith(
        b'copy: [{\n    # intro\n    # line\n    # header\n    "word\\n": value\n  }]\n'
    )


def test_detached_flow_key_keeps_the_comments_around_its_dash_in_order():
    """A sequence item copied into a flow mapping as a key keeps the comment above its dash first."""
    doc = yamlrocks.loads(
        b"base:\n  - first\n  # above\n  - &a # intro\n    # below\n    word\n"
        b"copy: {*a : value}\n",
        option=RT,
    )
    doc.anchors["a"][0].aliases[0].detach()

    assert reemit.emit_both_ways(doc).endswith(
        b"copy: {\n    # above\n    # intro\n    # below\n    word: value\n  }\n"
    )


# -- Anchors: an edit never moves an alias to another definition --------------
# An alias means the nearest `&name` before it. Removing or renaming that
# definition does not only orphan the alias: with an earlier `&name` around, the
# alias silently falls back to it and reads another value. Every guard below
# refuses both, and a refusal leaves the document byte for byte as it was.

REDEFINED = b"a: &x 1\nb: *x\nc: &x 2\nd: *x\n"


@pytest.mark.parametrize(
    "edit",
    [
        pytest.param(lambda doc: doc.__delitem__("c"), id="delete"),
        pytest.param(lambda doc: doc.node["c"].make_alias("x"), id="make_alias"),
    ],
)
def test_an_edit_removing_a_redefinition_a_later_alias_uses_is_refused(edit):
    """Removing a redefinition a later alias uses is refused, though an earlier `&x` exists."""
    doc = load(REDEFINED)

    with pytest.raises(
        ValueError,
        match=(
            r"would remove anchor '&x', still referenced by an alias '\*x' at line 4, "
            r"column 4; that alias would then read an earlier '&x' instead"
        ),
    ):
        edit(doc)

    assert doc.to_yaml() == REDEFINED
    assert doc["d"] == 2


def test_replacing_a_value_holding_a_redefinition_a_later_alias_uses_is_refused():
    """Replacing a value with a redefinition inside is refused while a later alias uses it."""
    src = b"a: &x 1\nb: *x\nc: {k: &x 2}\nd: *x\n"
    doc = load(src)

    with pytest.raises(
        ValueError, match="replacing this node would remove anchor '&x'"
    ):
        doc["c"] = 0

    assert doc.to_yaml() == src
    assert doc["d"] == 2


def test_deleting_a_redefinition_no_later_alias_uses_is_allowed():
    """Deleting a redefinition is allowed when no alias after it uses it."""
    doc = load(b"a: &x 1\nb: *x\nc: &x 2\n")

    del doc["c"]

    assert doc.to_yaml() == b"a: &x 1\nb: *x\n"
    assert yamlrocks.loads(doc.to_yaml()) == {"a": 1, "b": 1}


def test_anchors_lists_every_definition_of_a_name_in_source_order():
    """``anchors`` maps a name defined twice to both definitions, in source order."""
    doc = load(b"a: &x 1\nb: *x\nc: &x 2\nd: &y 3\n")

    anchors = doc.anchors

    assert list(anchors) == ["x", "y"]
    assert [node.value for node in anchors["x"]] == [1, 2]
    assert [node.line for node in anchors["x"]] == [1, 3]
    assert [node.value for node in anchors["y"]] == [3]


def test_anchors_lists_a_nested_redefinition_after_the_one_around_it():
    """A nested redefinition is listed after the outer one, though a later alias reads the outer."""
    doc = load(b"a: &x [&x 1]\nb: *x\n")

    assert [node.value for node in doc.anchors["x"]] == [[1], 1]
    # The outer `&x` completes after the inner one, so it is the one in effect.
    assert doc.node["b"].target.value == [1]


@pytest.mark.parametrize(
    ("name", "action"),
    [
        pytest.param("a", "renaming this node's anchor to '&a'", id="rename"),
        pytest.param(None, "clearing this node's anchor", id="clear"),
    ],
)
def test_changing_an_anchor_an_alias_uses_is_refused(name, action):
    """Renaming or clearing an anchor an alias still uses is refused and names the alias."""
    src = b"k: &x plain\nj: *x\n"
    doc = load(src)

    with pytest.raises(ValueError) as refused:
        doc.node["k"].anchor = name

    assert str(refused.value) == (
        f"{action} would remove anchor '&x', still referenced by an alias '*x' at "
        "line 2, column 4; the result would not re-parse. Remove or rewrite the "
        "alias first."
    )
    assert doc.node["k"].anchor == "x"
    assert doc.to_yaml() == src


def test_renaming_an_anchor_a_merge_key_uses_is_refused():
    """A merge key's ``<<: *x`` is an alias like any other: its anchor cannot be renamed away."""
    src = b"base: &b {x: 1}\nuse:\n  <<: *b\n  y: 2\n"
    doc = load(src)

    with pytest.raises(ValueError, match=r"alias '\*b' at line 3, column 7"):
        doc.node["base"].anchor = "c"

    assert doc.to_yaml() == src


@pytest.mark.parametrize("name", ["a", None], ids=["rename", "clear"])
def test_changing_an_anchor_no_alias_uses_is_allowed(name):
    """Renaming or clearing an anchor no alias uses goes through and reloads."""
    doc = load(b"k: &x plain\nj: 1\n")

    doc.node["k"].anchor = name

    assert doc.node["k"].anchor == name
    assert load(doc.to_yaml()).node["k"].anchor == name
    assert yamlrocks.loads(doc.to_yaml()) == {"k": "plain", "j": 1}


@pytest.mark.parametrize("name", ["q", None], ids=["rename", "clear"])
def test_changing_an_anchor_an_alias_before_a_redefinition_uses_is_refused(name):
    """An alias between two definitions means the first: changing that one is refused."""
    src = b"p: &x 0\nbad: *x\na: {c: &x 1}\n"
    doc = load(src)

    with pytest.raises(
        ValueError,
        match=r"alias '\*x' at line 2, column 6; the result would not re-parse",
    ):
        doc.node["p"].anchor = name

    assert doc.to_yaml() == src


@pytest.mark.parametrize("name", ["q", None], ids=["rename", "clear"])
def test_changing_an_anchor_only_aliases_after_a_redefinition_use_is_allowed(name):
    """Aliases after a redefinition mean the redefinition, so the first definition can change."""
    doc = load(b"p: &x 0\na: {c: &x 1}\nbad: *x\n")

    doc.node["p"].anchor = name

    assert load(doc.to_yaml()).node["p"].anchor == name
    assert yamlrocks.loads(doc.to_yaml()) == {"p": 0, "a": {"c": 1}, "bad": 1}


def test_setting_an_anchor_that_would_take_over_an_alias_is_refused():
    """A new ``&x`` between an alias and the ``&x`` it means would capture it, so it is refused."""
    # The first `&x` sits on a complex key, which the duplicate-name check
    # cannot see, so this is the alias guard at work.
    src = b"? &x [a]\n: 1\nm: 0\nb: *x\n"
    doc = load(src)

    with pytest.raises(
        ValueError,
        match=(
            r"setting anchor '&x' on this node would make the alias '\*x' at line 4, "
            r"column 4 read this node instead of the earlier '&x' it reads now"
        ),
    ):
        doc.node["m"].anchor = "x"

    assert doc.node["m"].anchor is None
    assert doc.to_yaml() == src


def test_setting_an_anchor_name_already_defined_is_refused_before_it_can_capture():
    """A plain ``&x`` defined earlier is caught by the duplicate-name rule first."""
    src = b"a: &x 1\nm: 0\nb: *x\n"
    doc = load(src)

    with pytest.raises(ValueError, match="already used by another node"):
        doc.node["m"].anchor = "x"

    assert doc.to_yaml() == src


def test_setting_an_anchor_on_an_alias_is_refused():
    """An alias cannot carry an anchor (``&z *x`` is not YAML), so setting one is refused."""
    src = b"a: &x 1\nb: *x\n"
    doc = load(src)

    with pytest.raises(
        ValueError, match=r"cannot set anchor '&z' on an alias \('\*x'\)"
    ):
        doc.node["b"].anchor = "z"

    assert doc.to_yaml() == src
    assert doc.node["b"].anchor is None


def test_an_empty_anchor_name_on_an_alias_is_refused_as_empty():
    """An empty name on an alias gets the empty-name error, not the alias one."""
    doc = load(b"a: &x 1\nb: *x\n")

    with pytest.raises(ValueError, match="anchor name cannot be empty"):
        doc.node["b"].anchor = ""


def test_a_refused_make_alias_says_what_it_was_doing():
    """A refused ``make_alias`` says it was making the node an alias, not replacing it."""
    src = b"b: &y 2\na: &x 1\nc: *x\n"
    doc = load(src)

    with pytest.raises(
        ValueError,
        match=r"^making this node an alias would remove anchor '&x', still referenced",
    ):
        doc.node["a"].make_alias("y")

    assert doc.to_yaml() == src


def test_clearing_the_anchor_of_an_alias_changes_nothing():
    """An alias has no anchor to clear, so setting ``None`` on one is a harmless no-op."""
    src = b"a: &x 1\nb: *x\n"
    doc = load(src)

    doc.node["b"].anchor = None

    assert doc.to_yaml() == src


MANY_ANCHORS = (
    b"defs:\n"
    + b"".join(b"  - &a%d %d\n" % (i, i) for i in range(12))
    + b"uses:\n"
    + b"".join(b"  u%d: *a%d\n" % (i, i) for i in (7, 3, 11, 0, 5))
)

_REFUSE_IN_A_FRESH_PROCESS = """
import sys
import yamlrocks
doc = yamlrocks.loads(sys.stdin.buffer.read(), option=yamlrocks.OPT_ROUND_TRIP)
try:
    del doc["defs"]
except ValueError as err:
    print(err)
"""


def test_a_refusal_names_the_first_alias_in_document_order_in_every_process():
    """A refused delete names the first dangling alias in document order in every fresh process."""
    # The old guard reported whichever alias a Rust hash map visited first,
    # and Rust seeds its maps per process. The PYTHONHASHSEED values only make
    # the runs differ on the Python side too.
    messages = set()
    for seed in ("0", "1", "2", "3", "random"):
        result = subprocess.run(
            [sys.executable, "-c", _REFUSE_IN_A_FRESH_PROCESS],
            input=MANY_ANCHORS,
            capture_output=True,
            check=True,
            env={**os.environ, "PYTHONHASHSEED": seed},
            timeout=60,
        )
        messages.add(result.stdout.decode().strip())

    assert messages == {
        "deleting this node would remove anchor '&a7', still referenced by an alias "
        "'*a7' at line 15, column 7; the result would not re-parse. Remove or rewrite "
        "the alias first."
    }


# -- The cursor and locate() read merge keys and negative indices like a view ------

_MERGED = b"base: &b {x: 1, y: 2}\nm:\n  <<: *b\n  y: 3\nl: [a, b, c]\n"


def test_cursor_reads_a_key_a_merge_brings_in():
    """`doc.node["m"]["x"]` is the merged `x`, positioned where it is written."""
    doc = load(_MERGED)
    node = doc.node["m"]["x"]
    assert node.value == 1
    assert (node.line, node.column) == (1, 14)
    assert "x" in doc.node["m"]


def test_cursor_prefers_the_explicit_key_over_the_merged_one():
    """An explicit key wins for the cursor as it does for `to_dict()`."""
    node = load(_MERGED).node["m"]["y"]
    assert node.value == 3
    assert node.line == 4


def test_cursor_takes_a_negative_index():
    """`doc.node["l"][-1]` is the last item."""
    assert load(_MERGED).node["l"][-1].value == "c"
    with pytest.raises(IndexError):
        load(_MERGED).node["l"][-4]


def test_locate_follows_a_merge_key():
    """A path through a merged key, as a validator reads `to_dict()`, is located."""
    node = load(_MERGED).locate(["m", "x"])
    assert node.value == 1
    assert node.line == 1


def test_locate_follows_an_alias():
    """A path through an alias is located inside the definition."""
    doc = load(b"base: &b {x: [1, 2]}\nref: *b\n")
    node = doc.locate(["ref", "x", 1])
    assert node.value == 2
    assert node.line == 1


def test_locate_takes_a_negative_index():
    """A negative index in a `locate()` path counts from the end, as `[]` does."""
    doc = load(_MERGED)
    assert doc.locate(["l", -1]).value == "c"
    assert doc.locate(["l", -4]) is None


@pytest.mark.parametrize(
    "attribute", ["value", "comment", "comment_before", "comment_after", "anchor"]
)
def test_a_cursor_on_a_merged_key_refuses_changes(attribute: str):
    """A cursor or `locate()` node reached through `<<` reads, but refuses changes."""
    doc = load(_MERGED)
    for node in (doc.node["m"]["x"], doc.locate(["m", "x"])):
        with pytest.raises(
            ValueError, match=r"merge key \(<<\).*doc\[\.\.\.\]\[key\] = value"
        ):
            setattr(node, attribute, "new")
    assert doc.to_yaml() == _MERGED


def test_a_cursor_on_a_merged_key_refuses_alias_edits():
    """`make_alias()` and `detach()` on a merged cursor would change the source too."""
    doc = load(_MERGED)
    node = doc.node["m"]["x"]
    with pytest.raises(ValueError, match="merge key"):
        node.make_alias("b")
    with pytest.raises(ValueError, match="merge key"):
        node.detach()
    assert doc.to_yaml() == _MERGED


def test_a_cursor_below_a_merged_value_refuses_changes():
    """Every cursor below a value a merge brings in refuses changes too."""
    doc = load(b"m:\n  <<: {a: {b: 1}}\n")
    with pytest.raises(ValueError, match="merge key"):
        doc.node["m"]["a"]["b"].value = 2
    with pytest.raises(ValueError, match="merge key"):
        doc["m"]["a"].node["b"].value = 2


def test_a_cursor_on_an_explicit_key_next_to_a_merge_writes():
    """The mapping's own key, explicit next to `<<`, takes cursor writes."""
    doc = load(_MERGED)
    doc.node["m"]["y"].value = 4
    assert doc.to_dict()["m"] == {"x": 1, "y": 4}


def test_a_cursor_through_an_alias_writes_the_definition():
    """A cursor through an alias still writes where the anchor is defined."""
    doc = load(b"a: &a {x: 1}\nb: *a\n")
    doc.node["b"]["x"].value = 5
    assert doc.to_yaml() == b"a: &a {x: 5}\nb: *a\n"


def test_locate_reaches_a_value_keyed_by_an_alias_inside_a_definition():
    """A value under `*k :` inside an aliased mapping has a cursor and a location."""
    doc = load(b"k: &k x\nd: &d {*k : [1, 2]}\nr: {1: *d}\n")
    node = doc.locate(["r", 1, "x"])
    assert (node.value, node.line) == ([1, 2], 2)
    assert doc.node["r"][1]["x"].value == [1, 2]


def test_a_cursor_through_an_alias_key_goes_stale_when_its_definition_changes():
    """A cursor taken through `*k :` neither reads nor writes once `&k` reads as another key."""
    doc = load(b"k: &k a\n*k : {x: 1}\n")
    cursor = doc.node["a"]["x"]
    doc.node["k"].value = "b"
    with pytest.raises(KeyError, match="stale node"):
        _ = cursor.value
    with pytest.raises(KeyError, match="stale node"):
        cursor.value = 3
    assert doc.to_yaml() == b"k: &k b\n*k : {x: 1}\n"


def test_a_cursor_on_an_item_follows_it_past_an_earlier_delete():
    """A cursor on a sequence item reads, and writes, that item once an earlier one is deleted."""
    doc = load(b"s:\n  - a\n  - b  # bee\n  - c\n")
    cursor = doc.node["s"][1]
    del doc["s"][0]

    assert cursor.value == "b"
    assert cursor.comment == "bee"
    cursor.comment = "moved"
    assert doc.to_yaml() == b"s:\n  - b # moved\n  - c\n"


@pytest.mark.parametrize("later", [False, True])
def test_a_cursor_on_a_deleted_item_goes_stale(later):
    """A cursor on a deleted item is stale, even with another item now at its index."""
    doc = load(b"s:\n  - a\n  - b\n  - c\n")
    cursor = doc.node["s"][1]
    if later:
        # The last item is gone too, so nothing at all sits at index 1.
        del doc["s"][2]
    del doc["s"][1]

    with pytest.raises(KeyError, match="stale node"):
        _ = cursor.value
    with pytest.raises(KeyError, match="stale node"):
        cursor.comment = "x"
    with pytest.raises(KeyError, match="stale node"):
        cursor.value = "x"
    assert doc.to_yaml() == (b"s:\n  - a\n" if later else b"s:\n  - a\n  - c\n")


def test_a_cursor_on_an_item_stays_on_its_replacement():
    """Assigning a sequence item, by index or through the cursor, keeps the cursor on it."""
    doc = load(b"s:\n  - a\n  - b\n  - c\n")
    cursor = doc.node["s"][1]
    doc["s"][1] = "x"
    assert cursor.value == "x"
    cursor.value = "y"
    assert cursor.value == "y"

    # The replacement keeps the identity across a later delete as well.
    del doc["s"][0]
    assert cursor.value == "y"
    cursor.comment = "kept"
    assert doc.to_yaml() == b"s:\n  - y # kept\n  - c\n"


def test_a_cursor_below_an_item_follows_it_past_an_earlier_delete():
    """A cursor inside a mapping item reaches the same mapping once an earlier item is deleted."""
    doc = load(b"s:\n  - k: 1\n  - k: 2\n  - k: 3\n")
    cursor = doc.node["s"][1]["k"]
    doomed = doc.node["s"][0]["k"]
    del doc["s"][0]

    assert cursor.value == 2
    cursor.value = 20
    assert doc.to_dict() == {"s": [{"k": 20}, {"k": 3}]}
    with pytest.raises(KeyError, match="stale node"):
        _ = doomed.value


def test_cursors_on_items_an_edit_created_are_told_apart():
    """Items an edit wrote, equal ones included, each keep their own cursor."""
    doc = load(b"s: []\n")
    doc["s"] = [None, None, "x", "x"]
    cursors = [doc.node["s"][index] for index in range(4)]
    del doc["s"][0]
    del doc["s"][1]

    with pytest.raises(KeyError, match="stale node"):
        _ = cursors[0].value
    with pytest.raises(KeyError, match="stale node"):
        _ = cursors[2].value
    assert cursors[1].value is None
    cursors[3].value = "last"
    assert doc.to_dict() == {"s": [None, "last"]}


def test_a_cursor_on_an_empty_item_follows_it_past_an_earlier_delete():
    """Empty items (`-` alone) are told apart by where each is written."""
    doc = load(b"s:\n  -\n  -\n  - x\n")
    cursor = doc.node["s"][1]
    del doc["s"][0]

    cursor.value = "filled"
    assert doc.to_dict() == {"s": ["filled", "x"]}


def test_a_cursor_on_an_item_follows_it_in_a_flow_sequence():
    """A cursor on a flow sequence item follows it past an earlier delete."""
    doc = load(b"s: [a, b, c]\n")
    cursor = doc.node["s"][2]
    del doc["s"][0]

    assert cursor.value == "c"
    cursor.value = "z"
    assert doc.to_yaml() == b"s: [b, z]\n"


def test_a_cursor_through_an_alias_follows_its_item():
    """A cursor on an item reached through an alias follows the item in the definition."""
    doc = load(b"a: &a [x, y, z]\nb: *a\n")
    cursor = doc.node["b"][1]
    del doc["a"][0]

    assert cursor.value == "y"
    cursor.value = "why"
    assert doc.to_yaml() == b"a: &a [why, z]\nb: *a\n"


def test_a_cursor_on_a_detached_alias_item_stays_on_the_copy():
    """Detaching an alias that is a sequence item keeps cursors on that item."""
    doc = load(b"a: &a {v: 1}\ns:\n  - first\n  - *a\n")
    cursor = doc.node["s"][1]
    copy = cursor.detach()
    del doc["s"][0]

    assert cursor.value == copy.value == {"v": 1}
    copy["v"].value = 2
    assert doc.to_dict() == {"a": {"v": 1}, "s": [{"v": 2}]}


def test_a_cursor_on_an_item_follows_it_in_a_later_document():
    """In a stream, a cursor on an item of a later document follows it past a delete."""
    doc = load(b"- a\n- b\n---\n- p\n- q\n- r\n")
    cursor = doc[1].node[1]
    del doc[1][0]

    assert cursor.value == "q"
    cursor.value = "Q"
    assert doc.to_yaml() == b"- a\n- b\n---\n- Q\n- r\n"


def test_handles_on_items_follow_them_past_an_insert_in_front():
    """Cursors and views on items still read their own item after `insert(0, x)`."""
    doc = load(b"s:\n  - a\n  - b  # bee\n  - k: 1\n")
    cursors = [doc.node["s"][index] for index in range(3)]
    view = doc["s"][2]
    doc["s"].insert(0, "new")
    doc["s"].insert(2, "mid")

    assert [cursor.value for cursor in cursors] == ["a", "b", {"k": 1}]
    assert cursors[1].comment == "bee"
    assert view["k"] == 1
    cursors[0].value = "A"
    view["k"] = 2
    assert doc.to_yaml() == b"s:\n  - new\n  - A\n  - mid\n  - b  # bee\n  - k: 2\n"


def test_handles_on_flow_list_items_follow_them_past_an_insert_in_front():
    """In a flow list, too, handles on items read their own item after inserts."""
    doc = load(b"s: [a, b, {k: 1}]   # c\n")
    cursors = [doc.node["s"][index] for index in range(3)]
    view = doc["s"][2]
    doc["s"].insert(0, "new")
    doc["s"].insert(2, "mid")

    assert [cursor.value for cursor in cursors] == ["a", "b", {"k": 1}]
    cursors[0].value = "A"
    view["k"] = 2
    del doc["s"][3]
    assert doc.to_yaml() == b"s: [new, A, mid, {k: 2}]   # c\n"


def test_a_handle_on_a_new_item_follows_it():
    """A cursor on an appended item reads it, wherever later edits move it."""
    doc = load(b"s:\n  - a\n")
    doc["s"].append({"k": 1})
    cursor = doc.node["s"][1]
    view = doc["s"][1]
    doc["s"].insert(0, "first")
    del doc["s"][1]

    assert cursor.value == {"k": 1}
    view["k"] = 2
    cursor["k"].comment = "new"
    assert doc.to_yaml() == b"s:\n  - first\n  - k: 2 # new\n"


@pytest.mark.parametrize("index", [0, 1, -1])
def test_a_handle_on_a_popped_item_goes_stale(index):
    """`pop` takes the item from under every handle on it; the others stay."""
    doc = load(b"s:\n  - a\n  - b\n")
    cursors = [doc.node["s"][0], doc.node["s"][1]]
    popped = cursors[index].value
    assert doc["s"].pop(index) == popped

    with pytest.raises(KeyError, match="stale node"):
        _ = cursors[index].value
    other = cursors[1 if index == 0 else 0]
    assert other.value == ("b" if index == 0 else "a")


def test_a_handle_on_a_popped_new_item_goes_stale():
    """An item an edit added goes stale once popped, as a loaded one does."""
    doc = load(b"s:\n  - a\n")
    doc["s"].append("b")
    cursor = doc.node["s"][1]
    assert doc["s"].pop() == "b"

    with pytest.raises(KeyError, match="stale node"):
        _ = cursor.value
    assert doc.to_yaml() == b"s:\n  - a\n"


def test_handles_on_keys_follow_them_past_an_insert_in_front():
    """Cursors and views on values still read their own key after keyed inserts."""
    doc = load(b"m:\n  a: 1\n  b: 2  # bee\n  c:\n    k: 1\n")
    cursors = [doc.node["m"][key] for key in ("a", "b", "c")]
    view = doc["m"]["c"]
    doc["m"].insert("new", 0, before="a")
    doc["m"].insert("mid", 0, after="a")

    assert [cursor.value for cursor in cursors] == [1, 2, {"k": 1}]
    assert cursors[1].comment == "bee"
    assert view["k"] == 1
    cursors[0].value = 10
    view["k"] = 2
    assert doc.to_yaml() == (
        b"m:\n  new: 0\n  a: 10\n  mid: 0\n  b: 2  # bee\n  c:\n    k: 2\n"
    )


def test_a_handle_on_a_new_key_follows_it_and_goes_stale_once_deleted():
    """A cursor on an inserted key reads it past later inserts, and not after a delete."""
    doc = load(b"m:\n  a: 1\n")
    doc["m"].insert("n", {"k": 1}, after="a")
    cursor = doc.node["m"]["n"]
    doc["m"].insert("first", 0, before="a")

    assert cursor.value == {"k": 1}
    cursor["k"].comment = "new"
    assert doc.to_yaml() == b"m:\n  first: 0\n  a: 1\n  n:\n    k: 1 # new\n"

    del doc["m"]["n"]
    with pytest.raises(KeyError, match="stale node"):
        _ = cursor.value


def test_a_cursor_reads_a_merged_literal_merge_string_and_refuses_to_write_it():
    """A cursor and `locate()` reach the merged `"<<"` literal, read only, like any merged key."""
    doc = load(b"base: &b {'<<': literal, x: 1}\nm: {<<: *b}\n")
    assert doc.node["m"]["<<"].value == doc.locate(["m", "<<"]).value == "literal"
    with pytest.raises(ValueError, match="merge key"):
        doc.node["m"]["<<"].value = "z"


def test_an_anchor_on_a_value_keyed_by_an_alias_is_listed_and_usable():
    """`&v` under an alias key is in `anchors` and `make_alias("v")` can point at it."""
    doc = load(b"seed: &k a\n*k : &v {x: 1}\nref: *v\nout: 0\n")
    assert "v" in doc.anchors
    doc.node["out"].make_alias("v")
    assert doc.to_yaml() == b"seed: &k a\n*k : &v {x: 1}\nref: *v\nout: *v\n"


def test_detaching_an_alias_used_as_a_key_returns_a_cursor_on_the_copy():
    """`detach()` of `*k :` returns a cursor that reads the key that replaced the alias."""
    doc = load(b"seed: &k a\n*k : 1\n")
    copy = doc.anchors["k"][0].aliases[0].detach()
    assert doc.to_yaml() == b"seed: &k a\na: 1\n"
    assert copy.value == "a"


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(b"x: 1\na:\n", ["a"], (2, 3, 2, 3), id="last-key"),
        pytest.param(b"x: 1\na:   # note\nb: 2\n", ["a"], (2, 3, 2, 3), id="commented"),
        pytest.param(
            b"x: 1\na :\nb: 2\n", ["a"], (2, 4, 2, 4), id="space-before-colon"
        ),
        pytest.param(b"x:\n  a:\n  b: 2\n", ["x", "a"], (2, 5, 2, 5), id="nested"),
        pytest.param(b"? a\n:\nb: 2\n", ["a"], (2, 2, 2, 2), id="explicit-key"),
    ],
)
def test_empty_value_sits_just_past_its_colon(source, path, expected):
    """A value left out after `key:` has a zero-width position right after the `:`."""
    node = load(source).node
    for step in path:
        node = node[step]

    assert node.range() == expected
    assert (node.line, node.column) == expected[:2]


def test_value_left_out_without_a_colon_sits_just_past_its_key():
    """A `? key` with no `:` has a zero-width value right after the key."""
    node = load(b"? a\nb: 2\n").node["a"]

    assert node.range() == (1, 4, 1, 4)


# -- Setting a tag or a style ----------------------------------------------------


@pytest.mark.parametrize(
    ("source", "tag", "data"),
    [
        pytest.param(b"a: 5\n", "!!str", "5", id="int-to-str"),
        pytest.param(b"a: '5'\n", "!!int", 5, id="str-to-int"),
        pytest.param(b"a: !!str 5\n", None, 5, id="removed"),
        pytest.param(b"a: 5\n", "!t", "5", id="custom"),
    ],
)
def test_the_data_follows_a_new_tag(source, tag, data):
    """The value reads as the tag says, in the document and after a reload."""
    doc = load(source)
    doc.node["a"].tag = tag

    assert doc.node["a"].tag == tag
    assert doc["a"] == data
    assert yamlrocks.loads(doc.to_yaml()) == {"a": data}


@pytest.mark.parametrize(
    ("source", "tag", "message"),
    [
        pytest.param(
            b"a: abc\n", "!!int", "does not read as !!int", id="non-conforming"
        ),
        pytest.param(b"a: abc\n", "!!merge", "merge key tag", id="merge"),
        pytest.param(b"a: [1]\n", "!!str", "cannot change the tag", id="kind-mismatch"),
        pytest.param(b"a: abc\n", "bad tag", "must start with '!'", id="invalid"),
        pytest.param(b"a: abc\n", "!e!x", "no %TAG directive", id="undefined-handle"),
        pytest.param(b"a: &x 1\nb: *x\n", "!t", "alias", id="alias"),
    ],
)
def test_a_refused_tag_leaves_the_document_as_it_was(source, tag, message):
    """A tag the node cannot take raises ValueError and changes nothing."""
    doc = load(source)
    path = "b" if b"*x" in source else "a"

    with pytest.raises(ValueError, match=message):
        doc.node[path].tag = tag
    assert doc.to_yaml() == source


def test_removing_the_tag_of_an_alias_is_a_no_op():
    """An alias has no tag of its own, so there is none to remove."""
    source = b"a: &x !t 1\nb: *x\n"
    doc = load(source)
    doc.node["b"].tag = None
    assert doc.to_yaml() == source


@pytest.mark.parametrize(
    ("option", "tag"),
    [
        pytest.param(yamlrocks.OPT_SECRETS, "!secret", id="secret"),
        pytest.param(yamlrocks.OPT_ENV_VAR, "!env_var", id="env-var"),
        pytest.param(yamlrocks.OPT_INCLUDES, "!include", id="include"),
    ],
)
def test_a_tag_the_load_options_resolve_is_refused(option, tag, tmp_path):
    """A tag the options resolve decides what the node is, so it is not set on one."""
    source = b"a: x\n"
    include_dir = None if option == yamlrocks.OPT_ENV_VAR else tmp_path
    doc = yamlrocks.loads(source, option=RT | option, include_dir=include_dir)
    with pytest.raises(ValueError, match="resolved by the load options"):
        doc.node["a"].tag = tag
    assert doc.to_yaml() == source


def test_a_tag_the_load_options_leave_alone_is_a_custom_tag():
    """Without the option, `!secret` is a tag like any other."""
    doc = load(b"a: x\n")
    doc.node["a"].tag = "!secret"
    assert doc.to_yaml() == b"a: !secret x\n"


@pytest.mark.parametrize("name", ["tag", "style"])
def test_a_mapping_key_takes_no_tag_or_style(name):
    """A key is matched by what it reads as, so its tag and style stay."""
    source = b"&k a: 1\nb: *k\n"
    doc = load(source)
    key = doc.node["b"].target
    with pytest.raises(ValueError, match="mapping key"):
        setattr(key, name, "!t" if name == "tag" else "double")
    assert doc.to_yaml() == source


@pytest.mark.parametrize(
    ("source", "path", "kind"),
    [
        pytest.param(b"a: [1]\n", ("a",), "sequence", id="sequence"),
        pytest.param(b"a: {b: 1}\n", ("a",), "mapping", id="mapping"),
        pytest.param(b"a: &x 1\nb: *x\n", ("b",), "alias", id="alias"),
    ],
)
def test_a_style_is_set_on_scalars_only(source, path, kind):
    """A collection or an alias raises TypeError for a style."""
    doc = load(source)
    node = doc.node
    for step in path:
        node = node[step]
    with pytest.raises(TypeError, match=f"not on an? {kind}"):
        node.style = "double"
    assert doc.to_yaml() == source


@pytest.mark.parametrize(
    ("source", "path", "style", "message"),
    [
        pytest.param(
            b"a: '5'\n",
            ("a",),
            "plain",
            "would read as another value",
            id="plain-number",
        ),
        pytest.param(
            b'a: "x\\ny"\n', ("a",), "single", "line break", id="single-line-break"
        ),
        pytest.param(
            b'a: "x\\ny"\n', ("a",), "plain", "line break", id="plain-line-break"
        ),
        pytest.param(b"a: ' x'\n", ("a",), "plain", "trimmed", id="plain-blanks"),
        pytest.param(
            b"a: [x]\n", ("a", 0), "literal", "inside a flow", id="block-in-flow"
        ),
        pytest.param(
            b"a: ['a,b']\n",
            ("a", 0),
            "plain",
            "flow indicator",
            id="plain-comma-in-flow",
        ),
        pytest.param(
            b"a:\n", ("a",), "double", "would read as another value", id="null"
        ),
        pytest.param(b"a: x\n", ("a",), "fancy", "invalid scalar style", id="unknown"),
        pytest.param(b"a: x\n", ("a",), "null", "only an empty text", id="null-text"),
        pytest.param(
            b"a: ''\n", ("a",), "null", "would read as another value", id="null-string"
        ),
    ],
)
def test_a_refused_style_leaves_the_document_as_it_was(source, path, style, message):
    """A style that would not read back as the same value raises ValueError."""
    doc = load(source)
    node = doc.node
    for step in path:
        node = node[step]
    with pytest.raises(ValueError, match=message):
        node.style = style
    assert doc.to_yaml() == source


def test_setting_the_same_tag_or_style_changes_nothing():
    """A tag or style set to what it is already is a no-op."""
    source = b"a:   !t   'x'   # c\n"
    doc = load(source)
    doc.node["a"].tag = "!t"
    doc.node["a"].style = "single"
    assert doc.to_yaml() == source


def test_auto_style_on_an_empty_value_changes_nothing():
    """An empty value has no text, so `auto` leaves it empty."""
    doc = load(b"a:\n")
    doc.node["a"].style = "auto"
    assert doc.to_yaml() == b"a:\n"
    assert doc["a"] is None


@pytest.mark.parametrize(
    ("source", "path", "styles", "written"),
    [
        pytest.param(
            b"a: !!str\nb: 1\n", ("a",), ["double"], b'a: !!str ""\nb: 1\n', id="block"
        ),
        pytest.param(
            b"a: [!!str , b]\n", ("a", 0), ["single"], b"a: [!!str '', b]\n", id="flow"
        ),
        pytest.param(
            b"a: &x !t  # c\nb: *x\n",
            ("a",),
            ["single", "double"],
            b'a: &x !t ""  # c\nb: *x\n',
            id="anchored-commented",
        ),
    ],
)
def test_an_empty_value_takes_its_null_style_back(source, path, styles, written):
    """Setting `null` back on a tagged empty value writes the source again."""
    doc = load(source)
    node = doc.node
    for step in path:
        node = node[step]
    value = doc.to_dict()
    for style in styles:
        node.style = style
    assert doc.to_yaml() == written
    assert yamlrocks.loads(written, option=RT).to_dict() == value

    node.style = "null"
    assert node.style == "null"
    assert doc.to_yaml() == source


def test_a_quoted_empty_text_under_a_tag_is_written_as_no_text():
    """A tagged `''` loaded as such can be written as the tag alone, and back."""
    source = b"a: !!str ''\n"
    doc = load(source)
    doc.node["a"].style = "null"
    assert doc.to_yaml() == b"a: !!str\n"
    assert doc["a"] == ""

    doc.node["a"].style = "single"
    assert doc.to_yaml() == source


def test_null_style_on_an_empty_value_changes_nothing():
    """An empty value is in the `null` style already."""
    doc = load(b"a:\n")
    doc.node["a"].style = "null"
    assert doc.to_yaml() == b"a:\n"


@pytest.mark.parametrize("first", ["style", "comment"])
@pytest.mark.parametrize("back_first", ["style", "comment"])
@pytest.mark.parametrize(
    ("source", "path"),
    [
        pytest.param(b"top: 1\nx: abc  # c\nafter: 2\n", ("x",), id="value"),
        pytest.param(b"x:\n  - abc  # c\n  - d\n", ("x", 0), id="item"),
    ],
)
def test_a_style_and_a_comment_set_back_write_the_source_again(
    source, path, first, back_first
):
    """A new style and a new comment, both set back in any order, restore the source."""
    doc = load(source)
    node = doc.node
    for step in path:
        node = node[step]
    edits = {"style": ("double", "plain"), "comment": ("note", "c")}
    second = "comment" if first == "style" else "style"
    back_second = "comment" if back_first == "style" else "style"

    for what in (first, second):
        setattr(node, what, edits[what][0])
    edited = doc.to_yaml()
    assert yamlrocks.loads(edited, option=RT).to_dict() == doc.to_dict()
    assert b'"abc"' in edited
    assert b"# note" in edited

    for what in (back_first, back_second):
        setattr(node, what, edits[what][1])
    assert doc.to_yaml() == source


@pytest.mark.parametrize("style", ["literal", "folded"])
@pytest.mark.parametrize(
    ("source", "path", "written"),
    [
        pytest.param(
            b"a:\n  # note\n  x\nb: 1\n",
            ("a",),
            b"a:\n  # note\n  {header}\n  x\nb: 1\n",
            id="value",
        ),
        pytest.param(
            b"a:\n  # one\n  # two\n  x\nb: 1\n",
            ("a",),
            b"a:\n  # one\n  # two\n  {header}\n  x\nb: 1\n",
            id="lines",
        ),
        pytest.param(
            b"a:\n\n  # note\n\n  x\nb: 1\n",
            ("a",),
            b"a:\n\n  # note\n\n  {header}\n  x\nb: 1\n",
            id="blank-lines",
        ),
        pytest.param(
            b"a: !t\n  # note\n  x\nb: 1\n",
            ("a",),
            b"a: !t\n  # note\n  {header}\n  x\nb: 1\n",
            id="tag-on-key-line",
        ),
        pytest.param(
            b"a: &n\n  # note\n  x\nb: *n\n",
            ("a",),
            b"a: &n\n  # note\n  {header}\n  x\nb: *n\n",
            id="anchor-on-key-line",
        ),
        pytest.param(
            b"s:\n-\n  # note\n  x\n- y\n",
            ("s", 0),
            b"s:\n-\n  # note\n  {header}\n  x\n- y\n",
            id="item",
        ),
    ],
)
def test_a_block_style_keeps_the_comment_lines_above_the_value(
    source, path, written, style
):
    """Comment lines between a key and its value stay through a block style."""
    doc = load(source)
    node = doc.node
    for step in path:
        node = node[step]
    node.style = style

    header = b"|-" if style == "literal" else b">-"
    assert doc.to_yaml() == written.replace(b"{header}", header)
    assert yamlrocks.loads(doc.to_yaml(), option=RT).to_dict() == doc.to_dict()

    node.style = "plain"
    assert doc.to_yaml() == source


@pytest.mark.parametrize(
    "value",
    [
        pytest.param("l1\nl2\n", id="str"),
        pytest.param(
            yamlrocks.YAMLRocksScalar("l1\nl2\n", style="literal"), id="literal"
        ),
    ],
)
def test_a_value_assigned_below_comment_lines_keeps_them(value):
    """A value written below comment lines between it and its key keeps them."""
    doc = load(b"a:\n  # note\n  x\nb: 1\n")
    doc["a"] = value

    assert b"  # note\n" in doc.to_yaml()
    assert yamlrocks.loads(doc.to_yaml(), option=RT).to_dict() == doc.to_dict()


def test_a_style_and_comment_edit_keep_the_comment_lines_above_the_value():
    """A rebuilt value keeps the comment lines between it and its key."""
    doc = load(b"a:\n  # note\n  x\nb: 1\n")
    doc.node["a"].style = "double"
    doc.node["a"].comment = "z"

    assert doc.to_yaml() == b'a:\n  # note\n  "x" # z\nb: 1\n'


def test_a_tag_and_style_keep_the_anchor_and_its_aliases():
    """An anchored node keeps its anchor through a new tag and style."""
    doc = load(b"a: &x 5\nb: *x\n")
    doc.node["a"].tag = "!!str"
    doc.node["a"].style = "double"

    assert doc.to_yaml() == b'a: !!str &x "5"\nb: *x\n'
    assert doc.to_dict() == {"a": "5", "b": "5"}


@pytest.mark.parametrize("tag", ["!e!<x,y>", "!e!x,y", "!e!x]", "!e!x}", "!e!x y"])
def test_a_named_handle_suffix_that_ends_the_tag_early_is_refused(tag):
    """A suffix the scanner would cut short is refused, also behind `<`."""
    source = b"%TAG !e! tag:e,2000:\n---\na: 1\nb: [a, 1]\n"
    doc = load(source)
    for node in (doc.node["a"], doc.node["b"][0]):
        with pytest.raises(ValueError, match="invalid tag"):
            node.tag = tag
    assert doc.to_yaml() == source


@pytest.mark.parametrize("tag", ["!e!<x>", "!e![x", "!e!{x", "!e!>x", "!e!x%21"])
def test_a_named_handle_suffix_the_scanner_reads_whole_is_taken(tag):
    """A suffix the scanner reads as one tag is taken, in block and in flow."""
    doc = load(b"%TAG !e! tag:e,2000:\n---\na: 1\nb: [a, 1]\n")
    doc.node["a"].tag = tag
    doc.node["b"][0].tag = tag

    assert (doc.node["a"].tag, doc.node["b"][0].tag) == (tag, tag)
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "name", "value"),
    [
        pytest.param(b"k: &k <<\nm:\n  *k : {a: 1}\n", "style", "single", id="quoted"),
        pytest.param(
            b"k: &k <<\nm:\n  *k : {a: 1}\n", "style", "double", id="double-quoted"
        ),
        pytest.param(
            b"k: &k '<<'\nm:\n  *k : {a: 1}\n", "style", "plain", id="unquoted"
        ),
        pytest.param(b"k: &k <<\nm:\n  *k : {a: 1}\n", "tag", "!t", id="tagged"),
        pytest.param(b"k: &k !t <<\nm:\n  *k : {a: 1}\n", "tag", None, id="untagged"),
    ],
)
def test_an_anchored_merge_key_text_keeps_merging_as_it_did(source, name, value):
    """A change that would make an anchored `<<` merge, or stop merging, under an alias is refused."""
    doc = load(source)
    with pytest.raises(ValueError, match="merges a mapping in"):
        setattr(doc.node["k"], name, value)
    assert doc.to_yaml() == source


def test_a_merge_key_text_without_an_anchor_takes_another_style():
    """A `<<` value nothing refers to is only a string, and takes quotes."""
    doc = load(b"k: <<\n")
    doc.node["k"].style = "single"
    assert doc.to_yaml() == b"k: '<<'\n"
    assert doc.to_dict() == {"k": "<<"}


@pytest.mark.parametrize(
    "source",
    [
        b"a: # note\n  &x\n  k: v\n",
        b"a: # note\n  !t\n  - 1\n",
        b"a: # note\n  # below\n  &x\n  k: v\n",
        b"a:\n  &x\n  k: v\n",
        b"a:\n  &x\n- 1\n- 2\nb: 1\n",
        b"- # note\n  !t\n  k: v\n",
        b"- # note\n  &x\n  - 1\n",
        b"-\n  &x\n  k: v\n- 2\n",
        b"-\n  # note\n  &x\n  k: v\n",
        b"? k\n:\n  &x\n  a: 1\n",
        b"a: # note\n  !t\nb: 1\n",
        b"a:\n  &x\nb: 1\n",
        b"- # note\n  &x\n- 1\n",
        b"a:\r\n  &x\r\n  k: v\r\n",
        b"a:\n  # note\n  &x\nb: 1\n",
        b"a:\n  # note\n  !t\nb: 1\n",
    ],
    ids=[
        "mapping below a commented key",
        "sequence below a commented key",
        "below comment lines",
        "mapping below a bare key",
        "sequence in the column of its key",
        "mapping below a commented dash",
        "sequence below a commented dash",
        "mapping below a bare dash",
        "below comment lines of a bare dash",
        "below an explicit key",
        "empty value below a commented key",
        "empty value below a bare key",
        "empty item below a commented dash",
        "carriage return line breaks",
        "anchored empty value below comment lines",
        "tagged empty value below comment lines",
    ],
)
def test_properties_on_a_line_of_their_own_stay_there_on_a_rebuild(source):
    """An anchor or tag written on its own line below a key or dash is not moved up to that line."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "source",
    [b"a: &x # note\n  k: v\n", b"a: !t\n  - 1\n", b"- &x\n  k: v\n", b"a: &x\nb: 1\n"],
    ids=["commented key", "bare key", "dash", "empty value"],
)
def test_properties_on_the_line_of_their_introducer_stay_there_on_a_rebuild(source):
    """An anchor or tag written behind its key or dash stays on that line."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        ({"z": 1}, b"a: # note\n  &x\n  z: 1\nb: *x\n"),
        ([1], b"a: # note\n  &x\n- 1\nb: *x\n"),
        (7, b"a: # note\n  &x 7\nb: *x\n"),
    ],
    ids=["mapping", "sequence", "scalar"],
)
def test_replaced_value_keeps_one_anchor_below_its_key(value, expected):
    """Replacing a collection whose anchor has its own line writes that anchor once."""
    doc = yamlrocks.loads(b"a: # note\n  &x\n  k: v\nb: *x\n", option=RT)
    doc["a"] = value

    output = reemit.emit_both_ways(doc)
    assert output == expected
    assert yamlrocks.loads(output)["b"] == value


def test_value_for_an_anchored_empty_entry_below_comment_lines_joins_its_anchor():
    """A scalar set on an empty value whose anchor has its own line goes behind that anchor."""
    doc = yamlrocks.loads(b"a:\n  # note\n  &x\nb: *x\n", option=RT)
    doc["a"] = 5

    assert reemit.emit_both_ways(doc) == b"a:\n  # note\n  &x 5\nb: *x\n"


def test_edit_inside_a_collection_keeps_its_anchor_line():
    """An edit inside a collection leaves the anchor on its own line in both output paths."""
    doc = yamlrocks.loads(b"a: # note\n  &x\n  k: v\nb: *x\n", option=RT)
    doc["a"]["k"] = 2

    assert reemit.emit_both_ways(doc) == b"a: # note\n  &x\n  k: 2\nb: *x\n"


@pytest.mark.parametrize(
    ("base", "key"),
    [
        (b"&a 7 # tail", b"7"),
        (b"&a 'x y' # tail", b"'x y'"),
        (b"&a [1, 2] # tail", b"[1, 2]"),
        (b"&a {x: 1} # tail", b"{x: 1}"),
    ],
    ids=["plain scalar", "quoted scalar", "flow sequence", "flow mapping"],
)
def test_value_copied_in_as_a_key_keeps_its_trailing_comment(base, key):
    """The comment behind a value stays, as a line above the entry, when that value is copied in as a key."""
    doc = yamlrocks.loads(
        b"base: " + base + b"\nbox: &m\n  ? *a\n  : value\ncopy: *m\n", option=RT
    )
    doc.node["copy"].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(b"copy:\n  # tail\n  " + key + b": value\n")
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


def test_key_copied_into_a_sequence_item_keeps_its_trailing_comment():
    """A first key with a comment of its own opens below the dash, with the comment above it."""
    doc = yamlrocks.loads(
        b"base: &a 7 # tail\nbox: &m\n  *a : value\ncopy:\n  - *m\n", option=RT
    )
    doc.node["copy"][0].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(b"copy:\n  -\n    # tail\n    7: value\n")
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


def test_key_copied_in_keeps_the_comments_around_its_introducer_in_order():
    """Comment lines of a copied key follow the order they had around its introducer."""
    doc = yamlrocks.loads(
        b"base: # intro\n  # below\n  &a 7\nbox: &m\n  z: 0\n  *a : value\ncopy: *m\n",
        option=RT,
    )
    doc.node["copy"].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(b"copy:\n  z: 0\n  # intro\n  # below\n  7: value\n")


def test_comment_set_on_a_block_mapping_key_is_written_above_it():
    """A comment set on a key node, which has no room behind its key, becomes a line above the entry."""
    doc = yamlrocks.loads(b"a: 1\n&k key: v\n", option=RT)
    doc.anchors["k"][0].comment = "note"

    output = reemit.emit_both_ways(doc)
    assert output == b"a: 1\n# note\n&k key: v\n"
    assert yamlrocks.loads(output, option=RT).anchors["k"][0].comment_before == "note"


def test_long_copied_key_writes_its_header_comment_once():
    """A restyled block scalar copied in as a key too long to be implicit keeps one copy of each comment."""
    word = b"w" * 1100
    doc = yamlrocks.loads(
        b"base: &a # intro\n  | # header\n    "
        + word
        + b"\nbox: &m\n  ? *a\n  : value\ncopy: *m\n",
        option=RT,
    )
    doc.node["base"].style = "double"
    doc.node["copy"].detach()

    output = reemit.emit_both_ways(doc)
    copy = output[output.index(b"copy:") :]
    assert copy == b'copy:\n  # intro\n  # header\n  ? "' + word + b'\\n"\n  : value\n'


@pytest.mark.parametrize(
    "source",
    [
        b"k:\n\n- 7\n- 8\n",
        b"k:\n\n  - 7\n  - 8\n",
        b"k:\n\n\n  a: 1\n  b: 2\n",
        b"k: # c\n\n  a: 1\n",
        b"k:\n\n  # c\n  a: 1\n",
        b"k:\n  # c\n\n  a: 1\n",
        b"k:\n  # c\n\n  - 1\n",
        b"k:\n\n  # c\n\n  a: 1\n",
        b"k: &x\n\n  a: 1\n",
        b"k: !t\n\n  a: 1\n",
        b"k:\n\n  &x\n  a: 1\n",
        b"k:\n  &x\n\n  a: 1\n",
        b"k:\n\n  &x\nb: 1\n",
        b"k: # c\n\n  7\n",
        b"k:\n\n  # c\n  7\n",
        b"k:\n\n  ? a\n  : b\n",
        b"top:\n  k:\n\n    - 7\nz: 1\n",
        b"- 1\n\n-\n\n\n  a: 1\n- 2\n",
        b"-\n\n  - 1\n",
        b"- # c\n\n  a: 1\n",
        b"-\n\n  # c\n  a: 1\n",
        b"-\n  # c\n\n  a: 1\n",
        b"- 1\n\n# up\n-\n\n  # c\n  a: 1\n",
        b"- !t\n\n  a: 1\n",
        b"-\n\n  &x\n  - 1\n",
        b"-\n\n  &x\n- 1\n",
        b"- # c\n\n  7\n",
        b"- -\n\n    a: 1\n",
        b"- |+\n  x\n\n-\n\n  a: 1\n",
        b"k:\r\n\r\n  a: 1\r\nl:\r\n  # c\r\n\r\n  -\r\n\r\n    - 1\r\n",
    ],
    ids=[
        "sequence in the column of its key",
        "indented sequence",
        "two blank lines above a mapping",
        "below a commented key",
        "above a comment line",
        "between a comment line and a mapping",
        "between a comment line and a sequence",
        "on both sides of a comment line",
        "below an anchored key",
        "below a tagged key",
        "above an anchor line",
        "between an anchor line and a mapping",
        "above the anchor of an empty value",
        "scalar below a commented key",
        "scalar below a comment line",
        "above an explicit key",
        "nested key",
        "mapping below a bare dash",
        "sequence below a bare dash",
        "below a commented dash",
        "comment line below a bare dash",
        "between a comment line below a dash and a mapping",
        "comments on both sides of a dash",
        "below a tagged dash",
        "anchor line below a bare dash",
        "above the anchor of an empty item",
        "scalar below a commented dash",
        "below a nested dash",
        "after a scalar that keeps its line breaks",
        "carriage return line breaks",
    ],
)
def test_blank_lines_below_a_key_or_dash_stay_there_on_a_rebuild(source):
    """Blank lines between a key or dash and what is written below it are kept in place."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("source", "value", "expected"),
    [
        (b"k:\n\n  a: 1\nz: 1\n", 7, b"k: 7\nz: 1\n"),
        (b"k:\n\n  a: 1\nz: 1\n", None, b"k:\nz: 1\n"),
        (b"k:\n\n  a: 1\nz: 1\n", {"n": 1}, b"k:\n\n  n: 1\nz: 1\n"),
        (b"k:\n\n  a: 1\nz: 1\n", [3], b"k:\n\n- 3\nz: 1\n"),
        (b"k: # c\n\n  a: 1\nz: 1\n", 7, b"k: # c\n\n  7\nz: 1\n"),
        (b"k:\n  # c\n\n  a: 1\nz: 1\n", {"n": 1}, b"k:\n  # c\n\n  n: 1\nz: 1\n"),
        (b"k:\n\n  # c\n  7\nz: 1\n", {"n": 1}, b"k:\n\n  # c\n  n: 1\nz: 1\n"),
        (b"k:\r\n\r\n  a: 1\r\n", {"n": 1}, b"k:\r\n\r\n  n: 1\r\n"),
    ],
    ids=[
        "scalar",
        "empty value",
        "mapping",
        "sequence",
        "scalar below a commented key",
        "mapping below a comment line",
        "mapping for a scalar below a comment line",
        "carriage return line breaks",
    ],
)
def test_replaced_value_keeps_the_blank_lines_below_its_key(source, value, expected):
    """A new value written below its key keeps the blank lines there once, and one on its line has none."""
    doc = yamlrocks.loads(source, option=RT)
    doc["k"] = value

    output = reemit.emit_both_ways(doc)
    assert output == expected
    assert yamlrocks.loads(output)["k"] == value


@pytest.mark.parametrize(
    ("source", "value", "expected"),
    [
        (b"-\n\n  a: 1\n- z\n", 7, b"- 7\n- z\n"),
        (b"-\n\n  a: 1\n- z\n", None, b"-\n- z\n"),
        (b"-\n\n  a: 1\n- z\n", {"n": 1}, b"-\n\n  n: 1\n- z\n"),
        (b"-\n\n  a: 1\n- z\n", [3], b"-\n\n  - 3\n- z\n"),
        (b"-\n\n  # c\n  a: 1\n- z\n", {"n": 1}, b"-\n\n  # c\n  n: 1\n- z\n"),
        (b"-\n  # c\n\n  a: 1\n- z\n", {"n": 1}, b"-\n  # c\n\n  n: 1\n- z\n"),
    ],
    ids=[
        "scalar",
        "empty item",
        "mapping",
        "sequence",
        "mapping below a comment line",
        "mapping below a comment and a blank line",
    ],
)
def test_replaced_item_keeps_the_blank_lines_below_its_dash(source, value, expected):
    """A new item written below its dash keeps the blank lines there once, and one on its line has none."""
    doc = yamlrocks.loads(source, option=RT)
    doc[0] = value

    output = reemit.emit_both_ways(doc)
    assert output == expected
    assert yamlrocks.loads(output)[0] == value


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (b"k:\n\n  a: 1\n  b: 2\n", b"k:\n\n  b: 2\n"),
        (b"k:\n  # c\n\n  a: 1\n  b: 2\n", b"k:\n  # c\n\n  b: 2\n"),
        (b"k:\n  -\n\n    a: 1\n    b: 2\n", b"k:\n  -\n\n    b: 2\n"),
    ],
    ids=["below a key", "below a comment line", "below a dash"],
)
def test_deleted_first_entry_leaves_the_blank_lines_above_it(source, expected):
    """The entry that moves up to first place stands below the same blank lines."""
    doc = yamlrocks.loads(source, option=RT)
    collection = doc["k"] if "a" in doc["k"] else doc["k"][0]
    del collection["a"]

    assert reemit.emit_both_ways(doc) == expected


@pytest.mark.parametrize(
    ("place", "steps", "expected"),
    [
        (b"c: *x\n", ["c"], b"c:\n\n  a: 1\n"),
        (b"c:\n  - *x\n", ["c", 0], b"c:\n  -\n\n    a: 1\n"),
        (b"c: [*x]\n", ["c", 0], b"c: [{a: 1}]\n"),
        (b"m: &m\n  ? *x\n  : v\nc: *m\n", ["c"], b"c:\n  ?\n    a: 1\n  : v\n"),
    ],
    ids=["value", "sequence item", "flow sequence item", "key"],
)
def test_detached_copy_keeps_the_blank_lines_below_a_key_or_dash(
    place, steps, expected
):
    """A copy written below a key or dash has the blank lines of the original, and any other has none."""
    doc = yamlrocks.loads(b"base: &x\n\n  a: 1\n" + place, option=RT)
    node = doc.node
    for step in steps:
        node = node[step]
    node.detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(expected)
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


def test_copied_key_drops_the_blank_line_above_its_first_entry():
    """A collection copied in as a key does not bring a blank line from below a comment into it."""
    doc = yamlrocks.loads(
        b"base: &x\n  # c\n\n  a: 1\nm: &m\n  ? *x\n  : v\nc: *m\n", option=RT
    )
    doc.node["c"].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(b"c:\n  # c\n  ?\n    a: 1\n  : v\n")


@pytest.mark.parametrize(
    "source",
    [b"k: # c\n\n  !include x.yaml\n", b"-\n\n  # c\n  !include x.yaml\n- 1\n"],
    ids=["below a commented key", "below a bare dash"],
)
def test_blank_lines_above_an_include_directive_stay_on_a_rebuild(tmp_path, source):
    """Blank lines above a directive stay in its file, and those of the included file in that one."""
    included = b"a:\n\n  b: 1\n"
    (tmp_path / "x.yaml").write_bytes(included)
    root = tmp_path / "root.yaml"
    root.write_bytes(source)
    doc = yamlrocks.load(root, option=RT | yamlrocks.OPT_INCLUDES)

    assert reemit.emit_from_tree(doc) == source
    assert list(reemit.emit_includes_from_tree(doc).values()) == [included]


@pytest.mark.parametrize("value", [{}, []], ids=["mapping", "sequence"])
@pytest.mark.parametrize(
    "source",
    [
        b"k:\n  # note\n  a: 1\nz: 1\n",
        b"k:\n  # note\n  - 1\nz: 1\n",
        b"k:\n  # note\n  7\nz: 1\n",
        b"k:\n\n  # note\n  # more\n  a: 1\nz: 1\n",
        b"top:\n  k:\n    # note\n    a: 1\nz: 1\n",
    ],
)
def test_empty_collection_set_below_comment_lines_keeps_them(source, value):
    """An empty collection that replaces a value below comment lines stays below them."""
    doc = yamlrocks.loads(source, option=RT)
    holder = doc["top"] if source.startswith(b"top") else doc

    holder["k"] = value

    output = reemit.emit_both_ways(doc)
    assert output.count(b"# note") == 1
    assert yamlrocks.loads(output) == {
        **yamlrocks.loads(source),
        **_with_k(source, value),
    }
    reloaded = yamlrocks.loads(output, option=RT)
    assert reemit.emit_from_tree(reloaded) == output


def _with_k(source, value):
    """The data of `source` with its `k` set to `value`, as the part that changes."""
    if source.startswith(b"top"):
        return {"top": {"k": value}}
    return {"k": value}


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (b"k:\n  # note\n  a: 1\nz: 1\n", b"k:\n  # note\n  {}\nz: 1\n"),
        (b"k: # note\n  a: 1\nz: 1\n", b"k: # note\n  {}\nz: 1\n"),
    ],
)
def test_emptied_mapping_keeps_the_comment_lines_above_it(source, expected):
    """A mapping that loses its last entry keeps the comment written between it and its key."""
    doc = yamlrocks.loads(source, option=RT)

    del doc["k"]["a"]

    assert reemit.emit_both_ways(doc) == expected


VALUES_BELOW = {
    "plain scalar": b"7",
    "quoted scalar": b"'q'",
    "scalar with a comment": b"7  # c",
    "spelled out null": b"null",
    "flow sequence": b"[1, 2]",
    "flow mapping": b"{a: 1}",
    "empty flow mapping": b"{}",
    "literal block scalar": b"|\n    text",
    "folded block scalar with a comment": b">- # c\n    text\n    more",
    "block scalar that keeps its line breaks": b"|+\n    text\n",
    "block scalar with an indentation indicator": b"|2\n      text",
    "plain scalar over two lines": b"one\n    two",
    "quoted scalar over two lines": b'"one\n\n    two"',
    "anchor in front": b"&x 7",
    "tag in front": b"!t [1]",
    "tag and anchor in front of a block scalar": b"!t &x |\n    text",
    "alias": b"*top",
    "alias with a comment": b"*top # c",
}


@pytest.mark.parametrize("value", VALUES_BELOW.values(), ids=VALUES_BELOW)
@pytest.mark.parametrize(
    ("before", "after"),
    [
        (b"a: &top 1\nk:\n  v:\n    ", b"\n  z: 1\n"),
        (b"a: &top 1\nk:\n  v:\n\n    ", b"\n  z: 1\n"),
        (b"a: &top 1\nk:\n  v:\n    # note\n    ", b"\n  z: 1\n"),
        (b"a: &top 1\nk:\n  -\n    ", b"\n  - 1\n"),
        (b"a: &top 1\nk:\n  - 0\n  -\n\n    ", b"\n  - 1\n"),
        (b"a: &top 1\nk:\n  -\n    # note\n    ", b"\n  - 1\n"),
        (b"- &top 1\n- -\n    ", b"\n  - 1\n"),
    ],
    ids=[
        "key",
        "key and blank line",
        "key and comment line",
        "dash",
        "dash and blank line",
        "dash and comment line",
        "nested dash",
    ],
)
def test_value_below_its_key_or_dash_stays_there_on_a_rebuild(before, after, value):
    """A value written on the line below its key or dash is not pulled up to it."""
    source = before + value + after
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "source",
    [
        b"k: &x\n  7\nz: *x\n",
        b"k: !t\n  7\n",
        b"k: !t &x\n  |\n  text\nz: *x\n",
        b"k: &x\n\n  [1]\n",
        b"- &x\n  7\n- *x\n",
        b"- !t\n  {a: 1}\n",
        b"k:\r\n  7\r\nl:\r\n\r\n  |\r\n  a\r\n  b\r\nm:\r\n  -\r\n    one\r\n    two\r\n",
        b":\n  7\n",
        b"&k k:\n  7\n",
    ],
    ids=[
        "below an anchored key",
        "below a tagged key",
        "block scalar below a tagged and anchored key",
        "below an anchored key and a blank line",
        "below an anchored dash",
        "below a tagged dash",
        "carriage return line breaks",
        "below an empty key",
        "below a key with an anchor of its own",
    ],
)
def test_value_below_the_properties_on_its_introducer_stays_there(source):
    """An anchor or tag on the line of the key or dash stays there, with the value below it."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "source",
    [b"? a\n: 7\n", b"[a: 7]\n", b"k: [&x 1, *x]\n", b"k: 7\n", b"- 7\n"],
)
def test_value_on_the_line_of_its_introducer_stays_on_it(source):
    """A value that no line break separates from its introducer is written behind it."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("value", "below_key", "below_dash"),
    [
        (8, b"\n  8", b"\n  8"),
        ("a\nb\n", b"\n  |\n  a\n  b", b"\n  |\n  a\n  b"),
        ({}, b"\n  {}", b"\n  {}"),
        ([], b"\n  []", b"\n  []"),
        (None, b"", b""),
        ({"n": 1}, b"\n  n: 1", b" n: 1"),
        ([3, 4], b"\n- 3\n- 4", b"\n  - 3\n  - 4"),
    ],
    ids=[
        "scalar",
        "multi-line string",
        "empty mapping",
        "empty sequence",
        "empty value",
        "mapping",
        "sequence",
    ],
)
@pytest.mark.parametrize(
    "old", [b"7", b"[1]", b"|\n  x"], ids=["scalar", "flow", "block scalar"]
)
def test_replacing_a_value_below_its_introducer(old, value, below_key, below_dash):
    """A new value takes the line of the old one, unless it is a collection or empty."""
    doc = yamlrocks.loads(b"k:\n  " + old + b"\nz: 1\n", option=RT)
    doc["k"] = value

    output = reemit.emit_both_ways(doc)
    assert output == b"k:" + below_key + b"\nz: 1\n"
    assert yamlrocks.loads(output) == {"k": value, "z": 1}

    items = yamlrocks.loads(b"-\n  " + old + b"\n- 1\n", option=RT)
    items[0] = value

    output = reemit.emit_both_ways(items)
    assert output == b"-" + below_dash + b"\n- 1\n"
    assert yamlrocks.loads(output) == [value, 1]


@pytest.mark.parametrize(
    ("source", "value", "expected"),
    [
        (b"k:\n  &x 7\n", 8, b"k:\n  &x 8\n"),
        (b"k: &x\n  7\n", 8, b"k: &x\n  8\n"),
        (b"k:\n  &x 7\n", {"n": 1}, b"k:\n  &x\n  n: 1\n"),
        (b"k: &x\n  7\n", {"n": 1}, b"k: &x\n  n: 1\n"),
        (b"k:\n\n  7\n", {"n": 1}, b"k:\n\n  n: 1\n"),
        (b"k:\n  &x\nz: 1\n", 8, b"k:\n  &x 8\nz: 1\n"),
        (b"k: 7\n", 8, b"k: 8\n"),
        (b"k:\n", 8, b"k: 8\n"),
        (b"k:\r\n  7\r\n", "a\nb\n", b"k:\r\n  |\r\n  a\r\n  b\r\n"),
        (b"? a\n:\n  |\n  x\n", 8, b"? a\n: 8\n"),
    ],
    ids=[
        "anchor in front",
        "anchor behind the key",
        "mapping with the anchor in front",
        "mapping with the anchor behind the key",
        "mapping below a blank line",
        "for an empty value below its key",
        "on the line of its key",
        "for an empty value",
        "carriage return line breaks",
        "behind an explicit key",
    ],
)
def test_new_value_keeps_the_place_of_the_old_one(source, value, expected):
    """A new value starts where the old one did, and its anchor stays on its line."""
    doc = yamlrocks.loads(source, option=RT)
    doc["a" if source.startswith(b"?") else "k"] = value

    assert reemit.emit_both_ways(doc) == expected


@pytest.mark.parametrize(
    ("attribute", "value", "expected"),
    [
        ("comment", "new", b"  text # new\n"),
        ("anchor", "n", b"  &n text\n"),
        ("tag", "!n", b"  !n text\n"),
        ("style", "double", b'  "text"\n'),
        ("style", "literal", b"  |-\n  text\n"),
    ],
)
def test_editing_a_node_below_its_introducer_leaves_it_there(
    attribute, value, expected
):
    """A comment, anchor, tag or style set on a value below its key or dash does not move it."""
    doc = yamlrocks.loads(b"k:\n  text\nl:\n  -\n    text\n", option=RT)
    setattr(doc.node["k"], attribute, value)
    assert reemit.emit_both_ways(doc) == b"k:\n" + expected + b"l:\n  -\n    text\n"

    doc = yamlrocks.loads(b"-\n  text\n- 1\n", option=RT)
    setattr(doc.node[0], attribute, value)
    assert reemit.emit_both_ways(doc) == b"-\n" + expected + b"- 1\n"


def test_anchor_set_below_a_comment_goes_behind_the_key_of_a_new_mapping():
    """An anchor set in front of a value moves up to the key once that value is a mapping."""
    doc = yamlrocks.loads(b"k:\n  # note\n  7\n", option=RT)
    doc.node["k"].anchor = "n"
    assert reemit.emit_both_ways(doc) == b"k:\n  # note\n  &n 7\n"

    doc["k"] = {"a": 1}
    assert reemit.emit_both_ways(doc) == b"k: &n\n  # note\n  a: 1\n"


def test_deleting_an_entry_with_its_value_below_the_key():
    """The line of the value goes with the entry, and the values around it stay below."""
    doc = yamlrocks.loads(b"a:\n  1\nk:\n  7\nz:\n  2\n", option=RT)
    del doc["k"]

    assert reemit.emit_both_ways(doc) == b"a:\n  1\nz:\n  2\n"


@pytest.mark.parametrize(
    ("place", "steps", "expected"),
    [
        (b"c: *x\n", ["c"], b"c: !t 7\n"),
        (b"c:\n\n  *x\n", ["c"], b"c:\n\n  !t 7\n"),
        (b"c:\n  - *x\n", ["c", 0], b"c:\n  - !t 7\n"),
        (b"c:\n  -\n    *x\n", ["c", 0], b"c:\n  -\n    !t 7\n"),
        (b"c: [*x]\n", ["c", 0], b"c: [!t 7]\n"),
        (b"m: &m\n  *x : v\nc: *m\n", ["c"], b"c:\n  !t 7: v\n"),
        (b"m: &m\n  n:\n    *x\nc: *m\n", ["c"], b"c:\n  n:\n    !t 7\n"),
        (b"m: &m\n  n:\n    !u 8\nc: *m\n", ["c"], b"c:\n  n:\n    !u 8\n"),
    ],
    ids=[
        "value",
        "value below its key",
        "sequence item",
        "item below its dash",
        "flow sequence item",
        "key",
        "alias inside the copy",
        "value inside the copy",
    ],
)
@pytest.mark.parametrize(
    "base",
    [b"base:\n  &x !t 7\n", b"base: &x\n  !t 7\n", b"base: &x !t 7\n"],
    ids=["below its key", "below its anchor", "on the line of its key"],
)
def test_detached_copy_starts_where_the_alias_did(base, place, steps, expected):
    """A copy goes on the line the alias was on, wherever the original starts."""
    doc = yamlrocks.loads(base + place, option=RT)
    node = doc.node
    for step in steps:
        node = node[step]
    node.detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(expected)
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


def test_copied_entry_with_an_explicit_key_writes_its_value_once():
    """A copied value whose key turns explicit goes behind the `:`, with its comment above it."""
    doc = yamlrocks.loads(
        b"b: &x\n  a: 1\nm: &m\n  *x :\n    # note\n    7\nc: *m\n", option=RT
    )
    doc.node["c"].detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(b"c:\n  ?\n    a: 1\n  # note\n  : 7\n")
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (b"k: # note\n  7\nz: 1\n", b"k: # note\n  &a 7\nz: 1\n"),
        (b"k: # note\n  # more\n  7\nz: 1\n", b"k: # note\n  # more\n  &a 7\nz: 1\n"),
        (b"k: # note\n  [1, 2]\nz: 1\n", b"k: # note\n  &a [1, 2]\nz: 1\n"),
        (b"k: # note\n  a: 1\nz: 1\n", b"k: &a # note\n  a: 1\nz: 1\n"),
        (b"k: # note\nz: 1\n", b"k: &a # note\nz: 1\n"),
    ],
    ids=["scalar", "comment lines", "flow sequence", "block mapping", "empty"],
)
def test_anchor_set_below_a_commented_key_goes_in_front_of_the_value(source, expected):
    """An anchor set on a value below a commented key goes in front of it, or behind the key of a block."""
    doc = yamlrocks.loads(source, option=RT)

    doc.node["k"].anchor = "a"

    assert reemit.emit_both_ways(doc) == expected


#: Comment lines with blank lines between them, and between the last one and
#: what follows it, in every place a node in block layout has them.
SPACED_COMMENTS = {
    "top of the document": b"# c\n\na: 1\n",
    "top of the document, two comments": b"# c\n\n\n# d\n\na: 1\n",
    "top of a sequence": b"# c\n\n- 1\n",
    "top of a scalar": b"# c\n\n7\n",
    "top of an anchored mapping": b"# c\n\n&x\na: 1\n",
    "below a document marker": b"---\n# c\n\na: 1\n",
    "top of a later document": b"a: 1\n---\n# c\n\n# d\n\nb: 2\n",
    "between comments above a key": b"a: 1\n# c\n\n# d\nb: 2\n",
    "above a key": b"a: 1\n# c\n\nb: 2\n",
    "all around the comments above a key": b"a: 1\n\n# c\n\n\n# d\n\nb: 2\n",
    "above a key below a kept line break": b"a: |+\n  x\n\n# c\n\nb: 2\n",
    "above a dash": b"- 1\n\n# c\n\n# d\n\n- 2\n",
    "above a nested dash": b"- 1\n# c\n\n- - 2\n",
    "above a bare dash and below it": b"- 1\n\n# up\n\n-\n\n  # c\n\n  a: 1\n",
    "above a commented dash and below it": b"- 1\n# up\n\n- # n\n  # c\n\n  # d\n\n  7\n",
    "below a dash, above a sequence": b"-\n  # c\n\n  # d\n\n  - 1\n- 2\n",
    "below an anchored dash": b"- &x\n  # c\n\n  # d\n\n  a: 1\n- 2\n",
    "below a key, above a mapping": b"k:\n  # c\n\n  # d\n\n  a: 1\n",
    "below a key, above a sequence": b"k:\n# c\n\n# d\n\n- 1\n",
    "below a key, above a scalar": b"k:\n  # c\n\n  # d\n\n  7\nz: 1\n",
    "below a key, above a flow sequence": b"k:\n  # c\n\n  [1, 2]\nz: 1\n",
    "below a key, above a block scalar": b"k:\n  # c\n\n  |\n  x\nz: 1\n",
    "below a commented key": b"k: # n\n\n  # c\n\n  # d\n\n  7\nz: 1\n",
    "below a commented key, above a mapping": b"k: # n\n  # c\n\n  # d\n\n  a: 1\n",
    "above an anchor": b"k:\n  # c\n\n  &x\n  a: 1\n",
    "around an anchor": b"k:\n  # c\n\n  &x\n\n  a: 1\n",
    "above an anchor without a value": b"k:\n  # c\n\n  &x\nz: 1\n",
    "above the colon of an explicit key": b"? a\n# c\n\n# d\n\n: 1\n",
    "below the colon of an explicit key": b"? a\n:\n  # c\n\n  # d\n\n  b: 1\n",
}


@pytest.mark.parametrize("line_break", [b"\n", b"\r\n"], ids=["LF", "CRLF"])
@pytest.mark.parametrize("source", SPACED_COMMENTS.values(), ids=SPACED_COMMENTS)
def test_blank_lines_around_comment_lines_survive_a_rebuild(source, line_break):
    """The blank lines between and below comment lines are written where they were."""
    source = source.replace(b"\n", line_break)
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


SPACED_ENTRY = b"a: 1\n\n# c\n\n# d\n\nb: 2\nz: 3\n"


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        (lambda doc: doc.__setitem__("z", 4), b"a: 1\n\n# c\n\n# d\n\nb: 2\nz: 4\n"),
        (lambda doc: doc.__setitem__("b", 5), b"a: 1\n\n# c\n\n# d\n\nb: 5\nz: 3\n"),
        (
            lambda doc: doc.__setitem__("b", {"n": 1}),
            b"a: 1\n\n# c\n\n# d\n\nb:\n  n: 1\nz: 3\n",
        ),
        (
            lambda doc: doc.__setitem__("b", [1]),
            b"a: 1\n\n# c\n\n# d\n\nb:\n- 1\nz: 3\n",
        ),
        (lambda doc: doc.__setitem__("b", None), b"a: 1\n\n# c\n\n# d\n\nb:\nz: 3\n"),
        (lambda doc: doc.__delitem__("a"), b"# c\n\n# d\n\nb: 2\nz: 3\n"),
        (lambda doc: doc.__delitem__("b"), b"a: 1\nz: 3\n"),
        (lambda doc: doc.__delitem__("z"), b"a: 1\n\n# c\n\n# d\n\nb: 2\n"),
        (
            lambda doc: doc.insert("n", 0, before="b"),
            b"a: 1\nn: 0\n\n# c\n\n# d\n\nb: 2\nz: 3\n",
        ),
        (
            lambda doc: doc.__setitem__("a", "x\n\n"),
            b"a: |+\n  x\n\n# c\n\n# d\n\nb: 2\nz: 3\n",
        ),
        (
            lambda doc: setattr(doc.node["b"], "comment", "new"),
            b"a: 1\n\n# c\n\n# d\n\nb: 2 # new\nz: 3\n",
        ),
    ],
    ids=[
        "unrelated value",
        "scalar",
        "mapping",
        "sequence",
        "empty value",
        "delete the entry before",
        "delete the entry",
        "delete the entry after",
        "insert before",
        "kept line break in the value above",
        "inline comment",
    ],
)
def test_edits_keep_the_blank_lines_around_comment_lines(edit, expected):
    """An edit around spaced comment lines writes the same in place as from the tree."""
    doc = yamlrocks.loads(SPACED_ENTRY, option=RT)

    edit(doc)

    output = reemit.emit_both_ways(doc)
    assert output == expected
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


@pytest.mark.parametrize(
    ("source", "values", "expected"),
    [
        (SPACED_ENTRY, ["x"], b"a: 1\n\n# x\n\nb: 2\nz: 3\n"),
        (SPACED_ENTRY, ["x\ny"], b"a: 1\n\n# x\n# y\n\nb: 2\nz: 3\n"),
        (SPACED_ENTRY, [None], b"a: 1\n\nb: 2\nz: 3\n"),
        (SPACED_ENTRY, [None, "x"], b"a: 1\n\n# x\n\nb: 2\nz: 3\n"),
        (SPACED_ENTRY, ["x", "c\nd"], SPACED_ENTRY),
        (SPACED_ENTRY, [None, "c\nd"], SPACED_ENTRY),
        (b"a: 1\n\nb: 2\n", ["x"], b"a: 1\n\n# x\nb: 2\n"),
        (b"a: 1\n# c\n\nb: 2\n", [None], b"a: 1\nb: 2\n"),
    ],
    ids=[
        "other text",
        "more text",
        "cleared",
        "cleared and set",
        "set back",
        "cleared and set back",
        "set where there was none",
        "cleared without a blank line above",
    ],
)
def test_comment_before_edits_and_the_blank_lines_around_it(source, values, expected):
    """New comment lines stand above the blank lines the old ones did, which go with the last of them."""
    doc = yamlrocks.loads(source, option=RT)

    for value in values:
        doc.node["b"].comment_before = value

    assert doc.node["b"].comment_before == values[-1]
    assert reemit.emit_both_ways(doc) == expected


def test_comment_before_reads_without_the_blank_lines():
    """The text of comment lines with blank lines between them has none of those."""
    doc = yamlrocks.loads(SPACED_ENTRY, option=RT)

    assert doc.node["b"].comment_before == "c\nd"


def test_comment_above_a_dash_leaves_the_blank_lines_below_it_alone():
    """Setting the comment above a dash keeps the spacing of the lines below that dash."""
    source = b"- 1\n# up\n\n- # n\n  # c\n\n  a: 1\n"
    doc = yamlrocks.loads(source, option=RT)

    doc.node[1].comment_before = "x"

    assert reemit.emit_both_ways(doc) == source.replace(b"# up", b"# x")


def test_clearing_the_comment_below_a_dash_leaves_the_blank_line_above_it_alone():
    """The blank line between a comment and its dash outlives the lines below that dash."""
    doc = yamlrocks.loads(b"- 1\n# up\n\n- # n\n  # c\n  a: 1\n", option=RT)

    doc.node[1]["a"].comment_before = None

    assert reemit.emit_both_ways(doc) == b"- 1\n# up\n\n- # n\n  a: 1\n"


def test_deleting_from_a_flow_sequence_leaves_the_comment_above_it_alone():
    """Blank lines inside the brackets do not move up to the comment lines above them."""
    doc = yamlrocks.loads(b"k:\n  # c\n  [\n\n   1, 2]\n", option=RT)

    del doc["k"][0]

    assert reemit.emit_from_tree(doc) == b"k:\n  # c\n  [\n\n   2]\n"


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        (8, b"  8\n"),
        ({"n": 1}, b"  n: 1\n"),
        ({}, b"  {}\n"),
        (None, b""),
    ],
    ids=["scalar", "mapping", "empty mapping", "empty value"],
)
@pytest.mark.parametrize("old", [b"  7\n", b"  a: 1\n"], ids=["scalar", "mapping"])
def test_new_value_below_spaced_comment_lines_leaves_them_alone(old, value, expected):
    """A value replaced below its comment lines keeps the blank lines between them and it."""
    above = b"k:\n  # c\n\n  # d\n\n"
    doc = yamlrocks.loads(above + old + b"z: 1\n", option=RT)

    doc["k"] = value

    output = reemit.emit_both_ways(doc)
    assert output == above + expected + b"z: 1\n"
    assert yamlrocks.loads(output) == {"k": value, "z": 1}


def test_emptied_mapping_filled_again_keeps_the_blank_line_above_it():
    """A mapping emptied and filled again stays below the blank line of its comment."""
    doc = yamlrocks.loads(b"k:\n  # c\n\n  a: 1\nz: 1\n", option=RT)

    del doc["k"]["a"]
    assert reemit.emit_both_ways(doc) == b"k:\n  # c\n\n  {}\nz: 1\n"

    doc["k"]["b"] = 2
    assert reemit.emit_both_ways(doc) == b"k:\n  # c\n\n  b: 2\nz: 1\n"


@pytest.mark.parametrize(
    ("place", "steps", "expected"),
    [
        (b"c: *x\n", ["c"], b"c:\n  # c\n\n  # d\n\n  7\n"),
        (b"m: &m\n  *x : v\nc: *m\n", ["c"], b"c:\n  # c\n\n  # d\n\n  7: v\n"),
        (b"c:\n  - *x\n", ["c", 0], b"c:\n  # c\n\n  # d\n\n  - 7\n"),
        (b"c: [*x]\n", ["c", 0], b"c: [\n    # c\n    # d\n    7\n  ]\n"),
        (b"c: {k: *x}\n", ["c", "k"], b"c: {\n    # c\n    # d\n    k: 7\n  }\n"),
        (b"n: |+\n  t\n\nc: *x\n", ["c"], b"c:\n  # c\n\n  # d\n\n  7\n"),
    ],
    ids=[
        "value",
        "key",
        "sequence item",
        "flow sequence item",
        "flow mapping value",
        "below a kept line break",
    ],
)
def test_detached_copy_with_spaced_comment_lines(place, steps, expected):
    """A copy keeps the blank lines around its comments, but not in a flow collection."""
    source = b"b: &x\n  # c\n\n  # d\n\n  7\n" + place
    doc = yamlrocks.loads(source, option=RT)
    node = doc.node
    for step in steps:
        node = node[step]
    node.detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(expected)
    assert reemit.data_of(output) == reemit.data_of(source)
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


def test_comment_set_back_above_a_dash_has_its_blank_lines_again():
    """Comments above a dash set back to the loaded ones keep their blank line, whatever changed below it."""
    source = b"- 0\n# up1\n\n# up2\n- # n\n  # below\n  a: 1\n"
    doc = yamlrocks.loads(source, option=RT)

    doc.node[1]["a"].comment_before = "changed"
    doc.node[1].comment_before = "tmp"
    doc.node[1].comment_before = "up1\nup2"

    assert reemit.emit_both_ways(doc) == source.replace(b"# below", b"# changed")


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (b"- 0\n# up\n-\n  # down\n\n\n  7\n", b"- 0\n# x\n-\n  7\n"),
        (b"- 0\n# up\n\n-\n  # down\n\n\n  7\n", b"- 0\n# x\n\n-\n  7\n"),
    ],
    ids=["none above the dash", "one above the dash"],
)
def test_comment_replacing_both_sides_of_a_dash_keeps_the_blank_lines_above_it(
    source, expected
):
    """A comment set for the lines around a bare dash stands above it, over the blank lines that were there."""
    doc = yamlrocks.loads(source, option=RT)

    doc.node[1].comment_before = "x"

    assert reemit.emit_both_ways(doc) == expected


#: Blank lines above and between the comment lines that end a collection or a
#: document.
SPACED_FEET = {
    "end of a mapping": b"a: 1\n\n# f\n",
    "end of a mapping, between two": b"a: 1\n# f\n\n# g\n",
    "end of a mapping, all around": b"a: 1\n\n\n# f\n\n# g\n",
    "end of a sequence": b"- 1\n\n# f\n\n# g\n",
    "end of a scalar": b"7\n\n# f\n",
    "end of a flow sequence": b"[1, 2]\n\n# f\n",
    "end of a later document": b"a: 1\n---\nb: 2\n\n# f\n",
    "below a list at the column of its key": b"a:\n- 1\n\n# f\n",
    "below a block scalar": b"a: |\n  t\n\n# f\n",
    "below a kept line break": b"a: |+\n  t\n\n# f\n\n# g\n",
    "nested mapping": b"k:\n  a: 1\n\n  # f\nz: 1\n",
    "nested mapping, between two": b"k:\n  a: 1\n  # f\n\n  # g\nz: 1\n",
    "nested mapping, all around": b"k:\n  a: 1\n\n  # f\n\n  # g\n\nz: 1\n",
    "nested sequence": b"k:\n  - 1\n\n  # f\nz: 1\n",
    "sequence item": b"- a: 1\n\n  # f\n- 2\n",
    "nested sequence item": b"- - 1\n\n  # f\n- 2\n",
    "two levels": b"top:\n  k:\n    a: 1\n\n    # f\n\n  # g\n\nz: 1\n",
    "nested, ending the document": b"k:\n  a: 1\n\n  # f\n\n# g\n",
    "above a comment of the next entry": b"k:\n  a: 1\n\n  # f\n\n# h\n\nz: 1\n",
    "nested, below a kept line break": b"k:\n  a: |+\n    t\n\n  # f\n\n  # g\nz: 1\n",
}


@pytest.mark.parametrize("line_break", [b"\n", b"\r\n"], ids=["LF", "CRLF"])
@pytest.mark.parametrize("source", SPACED_FEET.values(), ids=SPACED_FEET)
def test_blank_lines_around_comments_that_end_a_block_survive_a_rebuild(
    source, line_break
):
    """The blank lines above and between closing comment lines are written where they were."""
    source = source.replace(b"\n", line_break)
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


SPACED_FOOT = b"k:\n  a: 1\n  b: 2\n\n  # f\n\n  # g\n\nz: 1\n"


def test_spaced_comment_indented_into_a_block_is_its_comment_after():
    """A comment indented into a collection ends it, also below a blank line."""
    doc = yamlrocks.loads(SPACED_FOOT, option=RT)

    assert doc.node["k"].comment_after == "f\ng"
    assert doc.node["z"].comment_before is None


def test_spaced_comment_at_the_next_key_is_its_comment_before():
    """A comment at the column of the next entry stays above that entry."""
    doc = yamlrocks.loads(b"k:\n  a: 1\n\n  # f\n\n# h\n  # i\nz: 1\n", option=RT)

    assert doc.node["k"].comment_after == "f"
    assert doc.node["z"].comment_before == "h\ni"


@pytest.mark.parametrize(
    ("edit", "expected", "after", "before"),
    [
        pytest.param(
            lambda doc: doc.__setitem__("z", 9),
            SPACED_FOOT.replace(b"z: 1", b"z: 9"),
            "f\ng",
            None,
            id="unrelated value",
        ),
        pytest.param(
            lambda doc: doc["k"].__setitem__("n", 3),
            SPACED_FOOT.replace(b"b: 2\n", b"b: 2\n  n: 3\n"),
            "f\ng",
            None,
            id="append",
        ),
        pytest.param(
            lambda doc: doc["k"].insert("n", 3, before="b"),
            SPACED_FOOT.replace(b"  b: 2\n", b"  n: 3\n  b: 2\n"),
            "f\ng",
            None,
            id="insert",
        ),
        pytest.param(
            lambda doc: doc.insert("n", 3, before="z"),
            SPACED_FOOT.replace(b"# g\n", b"# g\nn: 3\n"),
            "f\ng",
            None,
            id="insert below",
        ),
        pytest.param(
            lambda doc: doc["k"].__delitem__("b"),
            SPACED_FOOT.replace(b"  b: 2\n", b""),
            "f\ng",
            None,
            id="delete the last entry",
        ),
        pytest.param(
            lambda doc: doc.__setitem__("k", {"n": 1}),
            b"k:\n  n: 1\n\n  # f\n\n  # g\n\nz: 1\n",
            "f\ng",
            None,
            id="other mapping",
        ),
        pytest.param(
            lambda doc: doc["k"].__setitem__("b", "x\n\n"),
            b"k:\n  a: 1\n  b: |+\n    x\n\n  # f\n\n  # g\n\nz: 1\n",
            "f\ng",
            None,
            id="kept line break in the last value",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["z"], "comment_before", "h"),
            SPACED_FOOT.replace(b"z: 1", b"# h\nz: 1"),
            "f\ng",
            "h",
            id="comment above the next entry",
        ),
    ],
)
def test_edits_keep_the_blank_lines_around_closing_comments(
    edit, expected, after, before
):
    """An edit around closing comments writes the same in place as from the tree, for the same owners."""
    doc = yamlrocks.loads(SPACED_FOOT, option=RT)

    edit(doc)

    output = reemit.emit_both_ways(doc)
    assert output == expected

    reloaded = yamlrocks.loads(output, option=RT)
    assert reemit.emit_from_tree(reloaded) == output
    for read in (doc, reloaded):
        assert read.node["k"].comment_after == after
        assert read.node["z"].comment_before == before


def test_deleting_around_closing_comments_takes_or_leaves_them():
    """Closing comments go with their collection, and stay when the entry below goes."""
    doc = yamlrocks.loads(SPACED_FOOT, option=RT)
    del doc["z"]
    assert reemit.emit_both_ways(doc) == b"k:\n  a: 1\n  b: 2\n\n  # f\n\n  # g\n"

    doc = yamlrocks.loads(SPACED_FOOT, option=RT)
    del doc["k"]
    assert reemit.emit_both_ways(doc) == b"z: 1\n"


@pytest.mark.parametrize(
    ("value", "written"),
    [
        (5, b"k: 5\n"),
        (None, b"k:\n"),
        ({}, b"k: {}\n"),
        ([1], b"k:\n- 1\n"),
        ("x\ny\n", b"k: |\n  x\n  y\n"),
    ],
    ids=["scalar", "empty value", "empty mapping", "flush list", "block scalar"],
)
def test_closing_comments_left_behind_keep_their_blank_lines(value, written):
    """Comments that no longer end a block move to its key's column with their spacing."""
    doc = yamlrocks.loads(SPACED_FOOT, option=RT)

    doc["k"] = value

    output = reemit.emit_both_ways(doc)
    assert output == written + b"\n# f\n\n# g\n\nz: 1\n"
    assert yamlrocks.loads(output) == {"k": value, "z": 1}
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


def test_emptied_collection_filled_again_keeps_its_closing_comments():
    """A collection emptied and filled again has its closing comments and their spacing."""
    doc = yamlrocks.loads(SPACED_FOOT, option=RT)

    del doc["k"]["a"]
    del doc["k"]["b"]
    assert reemit.emit_both_ways(doc) == b"k: {}\n\n# f\n\n# g\n\nz: 1\n"

    doc["k"]["c"] = 3
    assert reemit.emit_both_ways(doc) == b"k:\n  c: 3\n\n  # f\n\n  # g\n\nz: 1\n"


@pytest.mark.parametrize("line_break", [b"\n", b"\r\n"], ids=["LF", "CRLF"])
@pytest.mark.parametrize(
    ("source", "path", "values", "expected"),
    [
        (SPACED_FOOT, ["k"], ["x"], b"k:\n  a: 1\n  b: 2\n\n  # x\n\nz: 1\n"),
        (
            SPACED_FOOT,
            ["k"],
            ["x\ny\nw"],
            b"k:\n  a: 1\n  b: 2\n\n  # x\n  # y\n  # w\n\nz: 1\n",
        ),
        (SPACED_FOOT, ["k"], [None], b"k:\n  a: 1\n  b: 2\n\nz: 1\n"),
        (SPACED_FOOT, ["k"], [None, "x"], b"k:\n  a: 1\n  b: 2\n\n  # x\n\nz: 1\n"),
        (SPACED_FOOT, ["k"], ["x", "f\ng"], SPACED_FOOT),
        (SPACED_FOOT, ["k"], [None, "f\ng"], SPACED_FOOT),
        (b"k:\n  a: 1\n\nz: 1\n", ["k"], ["x"], b"k:\n  a: 1\n  # x\n\nz: 1\n"),
        (b"k:\n  a: 1\n\n  # f\nz: 1\n", ["k"], [None], b"k:\n  a: 1\nz: 1\n"),
        (b"a: 1\n\n# f\n\n# g\n", [], ["x"], b"a: 1\n\n# x\n"),
        (b"a: 1\n\n# f\n\n# g\n", [], [None], b"a: 1\n"),
        (b"a: 1\n\n# f\n\n# g\n", [], [None, "f\ng"], b"a: 1\n\n# f\n\n# g\n"),
    ],
    ids=[
        "other text",
        "more text",
        "cleared",
        "cleared and set",
        "set back",
        "cleared and set back",
        "set where there was none",
        "cleared without a blank line below",
        "root, other text",
        "root, cleared",
        "root, cleared and set back",
    ],
)
def test_comment_after_edits_and_the_blank_lines_around_it(
    source, path, values, expected, line_break
):
    """New closing comments stand below the blank lines the old ones did, which go with the last of them."""
    doc = yamlrocks.loads(source.replace(b"\n", line_break), option=RT)
    node = doc.node
    for step in path:
        node = node[step]

    for value in values:
        node.comment_after = value

    assert node.comment_after == values[-1]
    assert reemit.emit_both_ways(doc) == expected.replace(b"\n", line_break)


@pytest.mark.parametrize("blank", [b"", b"\n"], ids=["adjoining", "spaced"])
@pytest.mark.parametrize(
    ("edit", "written"),
    [
        (lambda doc: doc.__setitem__("a", {"n": 1}), b"a:\n  n: 1\n"),
        (
            lambda doc: doc.insert("b", {"n": 1}, before="z"),
            b"a: 1\nb:\n  n: 1\n",
        ),
    ],
    ids=["replace", "insert"],
)
def test_new_block_does_not_take_the_comment_below_it(blank, edit, written):
    """An indented comment above the next entry moves out when a new block would take it."""
    doc = yamlrocks.loads(b"a: 1\n" + blank + b"  # c\nz: [1,2]\n", option=RT)

    edit(doc)

    output = doc.to_yaml()
    assert output == written + blank + b"# c\nz: [1,2]\n"
    assert yamlrocks.loads(output, option=RT).node["z"].comment_before == "c"


def test_replaced_block_takes_the_spaced_comment_further_in_along():
    """A closing comment further in goes with a replaced value, also below a blank line."""
    doc = yamlrocks.loads(b"k:\n  m:\n    a: 1\n\n    # f\nz: 1\n", option=RT)

    doc["k"] = 5

    assert reemit.emit_both_ways(doc) == b"k: 5\nz: 1\n"


@pytest.mark.parametrize(
    "line_break", [b"\n", b"\r\n", b"\r"], ids=["LF", "CRLF", "CR"]
)
@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (b"a: |\n  t\n\nb: 1\n\n# f\n", b"a: |\n  t\n\n# f\n"),
        (b"a: |\n  t\n\n\nb: 1\n\nc: 2\n", b"a: |\n  t\n\nc: 2\n"),
    ],
    ids=["closing comment", "entry"],
)
def test_blank_lines_below_a_block_scalar_are_not_written_twice(
    source, expected, line_break
):
    """Deleting the entry below a block scalar leaves only the blank lines below that entry."""
    doc = yamlrocks.loads(source.replace(b"\n", line_break), option=RT)

    del doc["b"]

    assert reemit.emit_both_ways(doc) == expected.replace(b"\n", line_break)


@pytest.mark.parametrize(
    ("place", "steps", "expected"),
    [
        (b"c: *x\nz: 1\n", ["c"], b"c:\n  a: 1\n\n  # f\n\n  # g\nz: 1\n"),
        (b"c:\n  - *x\n  - 2\n", ["c", 0], b"  - a: 1\n\n    # f\n\n    # g\n  - 2\n"),
        (b"m: &m\n  *x : v\nc: *m\n", ["c"], b"c:\n  ?\n    a: 1\n  : v\n"),
        (b"c: [*x]\n", ["c", 0], b"c: [\n    {a: 1}\n  ]\n"),
    ],
    ids=["value", "sequence item", "key", "flow sequence item"],
)
def test_detached_copy_with_spaced_closing_comments(place, steps, expected):
    """A copy keeps the blank lines around its closing comments where it has a place for those."""
    source = b"b: &x\n  a: 1\n\n  # f\n\n  # g\n" + place
    doc = yamlrocks.loads(source, option=RT)
    node = doc.node
    for step in steps:
        node = node[step]
    node.detach()

    output = reemit.emit_both_ways(doc)
    assert output.endswith(expected)
    assert reemit.data_of(output) == reemit.data_of(source)


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (
            b"k:\n  a: 1\n    # c\n\n    # d\nz: 1\n",
            b"k:\n  a:\n    n: 1\n  # c\n\n  # d\nz: 1\n",
        ),
        (
            b"k:\n  a: 1\n    # c\n\n    # d\n\n    # e\nz: 1\n",
            b"k:\n  a:\n    n: 1\n  # c\n\n  # d\n\n  # e\nz: 1\n",
        ),
    ],
    ids=["two runs", "three runs"],
)
def test_new_collection_moves_every_comment_below_it_out(source, expected):
    """Comments below a value that becomes a collection stay its parent's, also below a blank line."""
    doc = yamlrocks.loads(source, option=RT)
    before = doc.node["k"].comment_after

    doc["k"]["a"] = {"n": 1}

    output = reemit.emit_both_ways(doc)
    assert output == expected
    reloaded = yamlrocks.loads(output, option=RT)
    assert reloaded.node["k"].comment_after == before
    assert reloaded.node["k"]["a"].comment_after is None


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (b"k:\n  a: |\n    t\n\n  # f\n\n# g\n", b"k:\n  a: |\n    t\n\n# g\n"),
        (b"k:\n  a: |\n    t\n\n  # f\nz: 1\n", b"k:\n  a: |\n    t\n\nz: 1\n"),
        (b"k:\n  a: 1\n\n  # f\n\n# g\n", b"k:\n  a: 1\n\n# g\n"),
    ],
    ids=[
        "below a block scalar",
        "block scalar and a next entry",
        "below a plain scalar",
    ],
)
def test_cleared_foot_comment_leaves_one_run_of_blank_lines(source, expected):
    """Clearing the comment that ends a collection leaves the blank lines of what follows, once."""
    doc = yamlrocks.loads(source, option=RT)

    doc.node["k"].comment_after = None

    assert reemit.emit_both_ways(doc) == expected


def test_appended_collection_ending_in_a_block_scalar_moves_every_comment_out():
    """Comments below an appended collection stay its parent's, also below a blank line."""
    source = b"k:\n  a: 1\n    # c\n\n    # d\nz: 1\n"
    doc = yamlrocks.loads(source, option=RT)

    doc["k"]["b"] = {"n": "x\ny\n"}

    output = reemit.emit_both_ways(doc)
    assert (
        output
        == b"k:\n  a: 1\n  b:\n    n: |\n      x\n      y\n  # c\n\n  # d\nz: 1\n"
    )
    reloaded = yamlrocks.loads(output, option=RT)
    assert reloaded.node["k"].comment_after == "c\nd"
    assert reloaded.node["k"]["b"].comment_after is None


@pytest.mark.parametrize(
    "line_break", [b"\n", b"\r", b"\r\n"], ids=["lf", "cr", "crlf"]
)
def test_replaced_collection_takes_its_comments_along_for_any_line_break(line_break):
    """Comments that ended a replaced collection go with it, below a blank line too."""
    source = b"k:\n  a:\n    q: 1\n\n      # c\n\n    # d\n".replace(b"\n", line_break)
    doc = yamlrocks.loads(source, option=RT)

    doc["k"] = {"n": 1}

    assert reemit.emit_both_ways(doc) == b"k:\n  n: 1\n".replace(b"\n", line_break)
