"""Structure-preserving round-trip mode (``OPT_ROUND_TRIP``).

These tests verify that comments, anchors, quoting styles and formatting survive
a load → edit → emit cycle, and that unmodified content stays byte-identical.
"""

from __future__ import annotations

import sys

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP


def roundtrip(src: str) -> str:
    """Load ``src`` in round-trip mode and emit it back to text."""
    return yamlrocks.loads(src.encode(), option=RT).to_yaml().decode()


def test_load_returns_document():
    """Loading in round-trip mode returns a YAMLRocksDocument instance."""
    doc = yamlrocks.loads(b"key: value", option=RT)
    assert isinstance(doc, yamlrocks.YAMLRocksDocument)


def test_plain_mapping_is_byte_identical():
    """An unmodified plain mapping round-trips byte-for-byte."""
    src = "key: value\nother: thing\n"
    assert roundtrip(src) == src


def test_head_comment_preserved():
    """Round-trip preserves a head comment above a key."""
    src = "# top comment\nkey: value\n"
    assert roundtrip(src) == src


def test_multiple_head_comments_preserved():
    """Round-trip preserves multiple stacked head comments."""
    src = "# line one\n# line two\nkey: val\n"
    assert roundtrip(src) == src


def test_comment_between_keys_preserved():
    """Round-trip preserves a comment sitting between two keys."""
    src = "a: 1\n# between\nb: 2\n"
    assert roundtrip(src) == src


def test_nested_head_comment_preserved():
    """Round-trip preserves a head comment inside a nested mapping."""
    src = "outer:\n  # nested\n  inner: 1\n"
    assert roundtrip(src) == src


def test_inline_comment_preserved():
    """Round-trip preserves a trailing inline comment and its spacing."""
    # An unmodified round-trip is byte-for-byte, so original spacing is kept.
    assert roundtrip("key: value  # trailing\n") == "key: value  # trailing\n"


def test_foot_comment_preserved():
    """Round-trip preserves a foot comment after the last key."""
    src = "key: value\n# trailing foot\n"
    assert roundtrip(src) == src


def test_nested_final_block_foot_keeps_indent_on_edit():
    """A comment at the end of a nested final block keeps that block's indent
    after an edit, instead of flattening to column 0.

    Unmodified documents re-emit from the source cache, which hides the bug; an
    edit forces the AST path, where the trailing comment must stay owned by the
    nested block it sits in (not the document root, which emits at column 0).
    """
    doc = yamlrocks.loads(b"parent:\n  a: 1\n  b: 2\n  # end of parent\n", option=RT)
    doc["parent"]["b"] = 9
    assert reemit.emit_both_ways(doc) == b"parent:\n  a: 1\n  b: 9\n  # end of parent\n"


def test_sequence_comments_preserved():
    """Round-trip preserves comments attached to sequence items."""
    src = "items:\n  # about list\n  - one # first\n  - two\n"
    assert roundtrip(src) == src


def test_key_line_comment_stays_on_the_key_after_an_edit():
    """A comment after `key:` stays there when the value is a block below it.

    Unmodified documents re-emit from the source cache, which hides the
    placement; an edit forces the AST path, where the comment used to slide down
    and become a standalone line above the first child.
    """
    doc = yamlrocks.loads(b"servers: # the pool\n  - alpha\nport: 80\n", option=RT)
    doc["port"] = 8080
    assert reemit.emit_both_ways(doc) == b"servers: # the pool\n  - alpha\nport: 8080\n"


def test_key_line_comment_survives_an_edit_for_a_scalar_below_the_key():
    """The same for a plain scalar written under its key, where it was dropped."""
    doc = yamlrocks.loads(b"name: # explain\n  app\nport: 80\n", option=RT)
    doc["port"] = 8080
    assert reemit.emit_both_ways(doc) == b"name: # explain\n  app\nport: 8080\n"


def test_key_line_comment_keeps_its_alignment_padding():
    """The gap between the `:` and the `#` survives the AST path."""
    doc = yamlrocks.loads(b"servers:    # the pool\n  - alpha\nport: 80\n", option=RT)
    doc["port"] = 8080
    assert (
        reemit.emit_both_ways(doc) == b"servers:    # the pool\n  - alpha\nport: 8080\n"
    )


def test_dash_line_comment_stays_on_the_dash_after_an_edit():
    """A comment after a `-` keeps its place, with the item below it."""
    doc = yamlrocks.loads(b"- # the first one\n  a: 1\n- b: 2\n", option=RT)
    doc[1]["b"] = 9
    assert reemit.emit_both_ways(doc) == b"- # the first one\n  a: 1\n- b: 9\n"


def test_comments_below_a_dash_line_comment_stay_below_it():
    """Head comments written under `- # note` belong there, not above the dash."""
    src = b"- # first\n  # second\n  a: 1\n- b: 2\n"
    doc = yamlrocks.loads(src, option=RT)
    doc[1]["b"] = 9
    assert reemit.emit_both_ways(doc) == b"- # first\n  # second\n  a: 1\n- b: 9\n"


def test_key_line_comment_kept_when_the_value_itself_is_replaced():
    """Replacing a block value keeps the comment on the key line."""
    doc = yamlrocks.loads(b"servers: # the pool\n  - alpha\n", option=RT)
    doc.node["servers"].value = ["beta", "gamma"]
    assert reemit.emit_both_ways(doc).startswith(b"servers: # the pool\n")


def test_replacing_a_value_below_its_key_keeps_the_comment_there():
    """A replaced scalar stays under the key, with the comment above it."""
    doc = yamlrocks.loads(b"name: # explain\n  app\nport: 80\n", option=RT)
    doc.node["name"].value = "web"
    assert reemit.emit_both_ways(doc) == b"name: # explain\n  web\nport: 80\n"


def test_replacing_an_item_keeps_its_comments_in_order():
    """Replacing an item written under `- # note` keeps both comments in place.

    The head comments below the dash are emitted by the item body, so an edit
    that dropped the placement flag would re-emit them above the dash instead,
    reordering them against the comment on the dash itself.
    """
    doc = yamlrocks.loads(b"- # first\n  # second\n  a: 1\n- b: 2\n", option=RT)
    doc.node[0].value = {"a": 9}
    assert reemit.emit_both_ways(doc) == b"- # first\n  # second\n  a: 9\n- b: 2\n"


def test_blank_line_above_a_commented_dash_survives():
    """Section spacing before `- # note` is measured from the dash, not the item."""
    doc = yamlrocks.loads(b"- one\n\n- # note\n  two\n", option=RT)
    doc.node[0].value = "ONE"
    assert reemit.emit_both_ways(doc) == b"- ONE\n\n- # note\n  two\n"


def test_a_commented_dash_does_not_invent_a_leading_blank_line():
    """A blank line *inside* the entry stays below its dash, not above it."""
    doc = yamlrocks.loads(b"- # note\n\n  two\n- x\n", option=RT)
    doc.node[1].value = "X"
    assert reemit.emit_both_ways(doc) == b"- # note\n\n  two\n- X\n"


def test_clearing_a_dash_line_comment_keeps_the_comments_below_it():
    """Clearing `- # note` keeps the head comments written under that dash."""
    doc = yamlrocks.loads(b"- # first\n  # second\n  a: 1\n- b: 2\n", option=RT)
    doc.node[0].comment = None
    assert doc.to_yaml() == b"-\n  # second\n  a: 1\n- b: 2\n"


def test_anchor_stays_on_the_key_line_beside_its_comment():
    """An anchor written before the comment stays there, not on the value's line."""
    doc = yamlrocks.loads(b"key: &a # note\n  value\nz: 1\n", option=RT)
    doc.node["z"].value = 2
    assert reemit.emit_both_ways(doc) == b"key: &a # note\n  value\nz: 2\n"


def test_tag_stays_on_the_key_line_beside_its_comment():
    """The same for a tag written between the `:` and the comment."""
    doc = yamlrocks.loads(b"key: !t # note\n  value\nz: 1\n", option=RT)
    doc.node["z"].value = 2
    assert reemit.emit_both_ways(doc) == b"key: !t # note\n  value\nz: 2\n"


def test_section_comment_above_a_commented_dash_stays_above_it():
    """A comment above the `-` and one on it keep their own sides of the dash.

    They arrive as one run of comments, so the split between them has to be
    recorded: re-emitting the lot on either side reorders them against the
    comment written on the dash itself.
    """
    src = b"- a\n# about next\n- # inline\n  b: 1\n"
    doc = yamlrocks.loads(src, option=RT)
    assert doc.node[1].comment == "inline"
    doc.node[0].value = "A"
    assert reemit.emit_both_ways(doc) == b"- A\n# about next\n- # inline\n  b: 1\n"


def test_comments_on_both_sides_of_a_commented_dash_survive():
    """A comment above the dash, one on it, and one below all keep their place."""
    src = b"- a\n# above\n- # inline\n  # below\n  b: 1\n"
    doc = yamlrocks.loads(src, option=RT)
    doc.node[0].value = "A"
    assert (
        reemit.emit_both_ways(doc) == b"- A\n# above\n- # inline\n  # below\n  b: 1\n"
    )
    # The split travels with the comments when the item itself is replaced.
    doc = yamlrocks.loads(src, option=RT)
    doc.node[1].value = {"b": 9}
    assert (
        reemit.emit_both_ways(doc) == b"- a\n# above\n- # inline\n  # below\n  b: 9\n"
    )


def test_a_scalar_item_does_not_repeat_the_comment_above_its_dash():
    """A scalar item emits only the comments written below its `-`.

    The comments above the dash are written by the sequence itself, before the
    dash; emitting the whole block again from the item body repeated them under
    it.
    """
    doc = yamlrocks.loads(b"- a\n# above\n- # inline\n  value\n", option=RT)
    doc.node[0].value = "A"
    assert reemit.emit_both_ways(doc) == b"- A\n# above\n- # inline\n  value\n"


def test_a_scalar_item_keeps_comments_on_both_sides_of_its_dash():
    """The same item still emits the comments written below the dash."""
    doc = yamlrocks.loads(b"- a\n# above\n- # inline\n  # below\n  value\n", option=RT)
    doc.node[0].value = "A"
    assert (
        reemit.emit_both_ways(doc) == b"- A\n# above\n- # inline\n  # below\n  value\n"
    )


def test_a_long_comment_block_below_a_dash_stays_below_it():
    """Each head comment records its own side, so the block has no length limit."""
    below = b"".join(b"  # c%d\n" % i for i in range(300))
    src = b"- a\n# above\n- # inline\n" + below + b"  value\n"
    doc = yamlrocks.loads(src, option=RT)
    doc.node[0].value = "A"
    assert (
        reemit.emit_both_ways(doc)
        == b"- A\n# above\n- # inline\n" + below + b"  value\n"
    )


def test_comment_before_on_an_item_lands_above_its_dash():
    """``comment_before`` replaces the head block and writes above the `-`."""
    doc = yamlrocks.loads(b"- a\n# above\n- # inline\n  b: 1\n", option=RT)
    doc.node[1].comment_before = "fresh"
    assert doc.to_yaml() == b"- a\n# fresh\n- # inline\n  b: 1\n"


def test_empty_implicit_key_introduces_from_its_own_colon():
    """An empty key (`: value`) is placed at its `:`, so it introduces from there.

    The node has no source text of its own; left at the document start (the
    obvious default) it would measure the introducer against an unrelated line,
    either missing the comment or claiming one written somewhere else entirely.
    """
    src = b"a: 1\n: # note\n  child: v\n"
    doc = yamlrocks.loads(src, option=RT)
    assert reemit.emit_both_ways(doc) == src
    doc.node["a"].value = 2
    assert reemit.emit_both_ways(doc) == b"a: 2\n: # note\n  child: v\n"


def test_quoting_styles_preserved():
    """Round-trip preserves single and double quoting styles."""
    src = "double: \"quoted value\"\nsingle: 'sq'\n"
    assert roundtrip(src) == src


def test_block_anchor_preserved():
    """Round-trip preserves a block anchor and its alias reference."""
    src = "base: &a\n  x: 1\nref: *a\n"
    assert roundtrip(src) == src


def test_scalar_anchor_preserved():
    """Round-trip preserves a scalar anchor and its alias reference."""
    src = "a: &x 1\nb: *x\n"
    assert roundtrip(src) == src


def test_tag_preserved():
    """Round-trip preserves a custom tag on a mapping."""
    src = "data: !mytag\n  x: 1\n"
    assert roundtrip(src) == src


def test_literal_block_preserved():
    """Round-trip keeps the literal block scalar style marker."""
    doc = yamlrocks.loads(b"text: |\n  line1\n  line2\n", option=RT)
    assert b"|" in doc.to_yaml()


def test_top_level_getitem():
    """Indexing a document returns the typed top-level values."""
    doc = yamlrocks.loads(b"key: value\nnum: 42\n", option=RT)
    assert doc["key"] == "value"
    assert doc["num"] == 42


def test_edit_top_level_value():
    """Editing a top-level value updates only that key on emit."""
    doc = yamlrocks.loads(b"key: value\nother: thing\n", option=RT)
    doc["key"] = "newvalue"
    out = reemit.emit_both_ways(doc).decode()
    assert out == "key: newvalue\nother: thing\n"


@pytest.mark.parametrize(
    "value",
    [
        "...",
        "\t",
        "\r",
        "x ",
        "0x1f",
        ".inf",
        ".nan",
        "TRUE",
        "NULL",
        "a\nb",
        "|x",
        ">x",
        "'x",
        '"x',
        "@x",
        "`x",
        ",x",
        "key:",
        "true",
        "null",
        "1.5",
        "yes",
        "no",
    ],
)
def test_edit_assigns_injection_prone_value(value):
    """Assigning an injection-prone string through the mutation API round-trips.

    The assignment path must quote by exactly the same rules as the fast encoder;
    a weaker duplicate check previously let these values emit unquoted, silently
    changing type or producing unparsable YAML (and losing sibling keys).
    """
    doc = yamlrocks.loads(b"a: 1\nb: 2\n", option=RT)
    doc["a"] = value
    reloaded = yamlrocks.loads(reemit.emit_both_ways(doc), option=RT).to_dict()
    assert reloaded == {"a": value, "b": 2}


def test_edit_preserves_surrounding_comments():
    """Editing a value keeps surrounding comments intact on emit."""
    doc = yamlrocks.loads(b"# config\nname: app  # the name\nport: 8080\n", option=RT)
    doc["port"] = 9090
    out = reemit.emit_both_ways(doc).decode()
    assert "# config" in out
    assert "# the name" in out
    assert "port: 9090" in out


def test_explicit_document_start_preserved_on_edit():
    """An explicit `---` marker survives re-emission after an edit.

    Unmodified documents re-emit from the source cache, which masks this; a real
    Home Assistant include file (`---` then comments then `[]`) exposed it via the
    include write-back path, where each file is re-emitted from the AST.
    """
    doc = yamlrocks.loads(b"---\n# a comment\nkey: value\n", option=RT)
    doc["key"] = "changed"
    assert reemit.emit_both_ways(doc) == b"---\n# a comment\nkey: changed\n"


def test_no_document_start_is_not_invented():
    """A document without `---` does not gain one on re-emission."""
    doc = yamlrocks.loads(b"# c\nkey: value\n", option=RT)
    doc["key"] = "x"
    assert reemit.emit_both_ways(doc) == b"# c\nkey: x\n"


def test_explicit_start_byte_identical_unmodified():
    """An unmodified `---` document round-trips byte-for-byte."""
    src = b"---\n# only a comment\n[]\n"
    assert yamlrocks.loads(src, option=RT).to_yaml() == src


def test_deep_edit_mapping_and_sequence():
    """Editing nested mapping and sequence values is reflected on emit."""
    doc = yamlrocks.loads(
        b"server:\n  host: localhost\n  ports:\n    - 80\n    - 443\n", option=RT
    )
    doc["server"]["host"] = "example.com"
    doc["server"]["ports"][1] = 8443
    out = reemit.emit_both_ways(doc).decode()
    assert "host: example.com" in out
    assert "8443" in out


def test_add_new_key():
    """Assigning a new key adds it to the emitted document."""
    doc = yamlrocks.loads(b"a: 1\n", option=RT)
    doc["b"] = 2
    assert yamlrocks.loads(doc.to_yaml()) == {"a": 1, "b": 2}


def test_contains_and_keys():
    """Membership tests and keys() reflect the document mapping."""
    doc = yamlrocks.loads(b"a: 1\nb: 2\n", option=RT)
    assert "a" in doc
    assert "missing" not in doc
    assert list(doc.keys()) == ["a", "b"]


def test_delete_top_level_key():
    """Deleting a top-level key removes it from the emitted document."""
    doc = yamlrocks.loads(b"a: 1\nb: 2\nc: 3\n", option=RT)
    del doc["b"]
    assert doc.to_yaml() == b"a: 1\nc: 3\n"


def test_delete_nested_key():
    """Deleting a key through a nested view is reflected on emit."""
    doc = yamlrocks.loads(b"server:\n  host: localhost\n  port: 80\n", option=RT)
    del doc["server"]["port"]
    assert yamlrocks.loads(doc.to_yaml()) == {"server": {"host": "localhost"}}


def test_delete_preserves_surrounding_comments():
    """Deleting a key keeps the comments on the surrounding keys intact."""
    doc = yamlrocks.loads(
        b"# config\nname: app  # the name\nport: 8080  # the port\n", option=RT
    )
    del doc["port"]
    assert doc.to_yaml() == b"# config\nname: app  # the name\n"


def test_delete_takes_the_keys_own_comments_with_it():
    """A deleted key's own head and inline comments are removed with it."""
    doc = yamlrocks.loads(b"a: 1\n# b heading\nb: 2  # inline b\nc: 3\n", option=RT)
    del doc["b"]
    out = doc.to_yaml().decode()
    assert "# b heading" not in out
    assert "inline b" not in out
    assert out == "a: 1\nc: 3\n"


def test_delete_missing_key_raises_keyerror():
    """Deleting a key that is not present raises KeyError."""
    doc = yamlrocks.loads(b"a: 1\n", option=RT)
    with pytest.raises(KeyError):
        del doc["missing"]


def test_delete_then_add_round_trips():
    """Deleting a key then adding another round-trips, keeping comments."""
    doc = yamlrocks.loads(b"account:\n  user: me  # login\n  password: x\n", option=RT)
    del doc["account"]["password"]
    doc["account"]["keyring"] = None
    assert "# login" in doc.to_yaml().decode()
    assert yamlrocks.loads(doc.to_yaml()) == {
        "account": {"user": "me", "keyring": None}
    }


def test_delete_reflected_in_contains_and_keys():
    """After a delete, membership and keys() no longer report the key."""
    doc = yamlrocks.loads(b"a: 1\nb: 2\n", option=RT)
    del doc["a"]
    assert "a" not in doc
    assert list(doc.keys()) == ["b"]


def test_delete_sequence_item():
    """Deleting a sequence item by index removes it on emit."""
    doc = yamlrocks.loads(b"items:\n  - one\n  - two\n  - three\n", option=RT)
    del doc["items"][1]
    assert yamlrocks.loads(doc.to_yaml()) == {"items": ["one", "three"]}


def test_delete_sequence_index_out_of_range_raises():
    """Deleting an out-of-range sequence index raises IndexError."""
    doc = yamlrocks.loads(b"items:\n  - one\n", option=RT)
    with pytest.raises(IndexError):
        del doc["items"][5]


def test_view_unwrap_returns_plain():
    """A view's unwrap() returns a plain Python value."""
    doc = yamlrocks.loads(b"server:\n  host: localhost\n", option=RT)
    assert doc["server"].unwrap() == {"host": "localhost"}


def test_dumps_accepts_document():
    """dumps() accepts a YAMLRocksDocument and emits its bytes."""
    doc = yamlrocks.loads(b"a: 1\n", option=RT)
    assert yamlrocks.dumps(doc) == b"a: 1\n"


def test_multi_document_emit_after_edit():
    """Editing one document of a multi-document file re-emits all with `---`."""
    doc = yamlrocks.loads(b"a: 1\n---\nb: 2\n", option=RT)
    assert len(doc) == 2
    doc[0] = {"z": 9}
    assert doc.to_yaml() == b"z: 9\n---\nb: 2\n"


def test_delete_document_from_multi():
    """Deleting one document of a multi-document stream drops it on emit."""
    doc = yamlrocks.loads(b"a: 1\n---\nb: 2\n---\nc: 3\n", option=RT)
    assert len(doc) == 3
    del doc[1]
    assert len(doc) == 2
    assert yamlrocks.loads_all(doc.to_yaml()) == [{"a": 1}, {"c": 3}]


def test_multi_document_repr_and_len():
    """A multi-document YAMLRocksDocument reports its count via repr and len."""
    doc = yamlrocks.loads(b"a: 1\n---\nb: 2\n", option=RT)
    assert repr(doc) == "YAMLRocksDocument(documents=2)"
    assert len(doc) == 2


def test_multi_document_index_out_of_range():
    """Indexing a multi-document YAMLRocksDocument past its end raises IndexError."""
    doc = yamlrocks.loads(b"a: 1\n---\nb: 2\n", option=RT)
    with pytest.raises(IndexError):
        doc[5]


def test_multi_document_non_integer_key():
    """A non-integer key on a multi-document YAMLRocksDocument raises KeyError."""
    doc = yamlrocks.loads(b"a: 1\n---\nb: 2\n", option=RT)
    with pytest.raises(KeyError):
        doc["a"]


def test_multi_document_keys_not_available():
    """keys() on a multi-document YAMLRocksDocument raises a TypeError."""
    doc = yamlrocks.loads(b"a: 1\n---\nb: 2\n", option=RT)
    with pytest.raises(TypeError):
        doc.keys()


def test_flow_sequence_reemitted_after_edit():
    """A flow sequence keeps its `[...]` form when the document is re-emitted."""
    doc = yamlrocks.loads(b"a: [1, 2, 3]\nb: 0\n", option=RT)
    doc["b"] = 9
    assert reemit.emit_both_ways(doc) == b"a: [1, 2, 3]\nb: 9\n"


def test_flow_mapping_reemitted_after_edit():
    """A flow mapping keeps its `{...}` form when the document is re-emitted."""
    doc = yamlrocks.loads(b"a: {x: 1, y: 2}\nb: 0\n", option=RT)
    doc["b"] = 9
    assert reemit.emit_both_ways(doc) == b"a: {x: 1, y: 2}\nb: 9\n"


def test_literal_block_reemitted_after_edit():
    """A literal block scalar re-emits with its `|` marker after an edit."""
    doc = yamlrocks.loads(b"text: |\n  l1\n  l2\nz: 0\n", option=RT)
    doc["z"] = 9
    assert reemit.emit_both_ways(doc) == b"text: |\n  l1\n  l2\nz: 9\n"


def test_literal_block_strip_chomp_reemitted():
    """A strip-chomped literal block re-emits with its `|-` marker after edit."""
    doc = yamlrocks.loads(b"text: |-\n  l1\n  l2\nz: 0\n", option=RT)
    doc["z"] = 9
    assert reemit.emit_both_ways(doc) == b"text: |-\n  l1\n  l2\nz: 9\n"


def test_literal_block_keep_chomp_reemitted():
    """A keep-chomped literal block preserves trailing blanks on re-emit."""
    doc = yamlrocks.loads(b"text: |+\n  l1\n\n\nz: 0\n", option=RT)
    doc["z"] = 9
    assert reemit.emit_both_ways(doc) == b"text: |+\n  l1\n\n\nz: 9\n"


@pytest.mark.parametrize("header", ["|", "|-", "|+", ">"])
@pytest.mark.parametrize("blank", [b"", b"\n"])
def test_nested_block_scalar_reemits_without_stray_indent(header, blank):
    """A nested block scalar followed by a sibling key gains no whitespace-only line when another key is edited (#422)."""
    source = (
        b"a:\n  desc: "
        + header.encode()
        + b"\n    line one\n"
        + blank
        + b"  type: string\nz: 0\n"
    )
    doc = yamlrocks.loads(source, option=RT)
    doc["z"] = 9
    assert reemit.emit_both_ways(doc) == source.replace(b"z: 0", b"z: 9")


def test_nested_block_scalar_with_lone_cr_reemits_without_stray_indent():
    """A lone CR is a YAML line break too, so a CR-delimited block scalar gains no whitespace-only line either (#422)."""
    doc = yamlrocks.loads(
        b"a:\r  desc: |\r    line one\r  type: string\rz: 0\r", option=RT
    )
    doc["z"] = 9
    lines = (
        reemit.emit_from_tree(doc)
        .replace(b"\r\n", b"\n")
        .replace(b"\r", b"\n")
        .split(b"\n")
    )
    assert not [line for line in lines if line and not line.strip()]
    assert yamlrocks.loads(reemit.emit_from_tree(doc)) == {
        "a": {"desc": "line one\n", "type": "string"},
        "z": 9,
    }


def test_block_scalar_at_end_of_input_keeps_whitespace_content():
    """An over-indented whitespace-only last line at the end of the input is block scalar content, and survives an unrelated edit."""
    source = b"z: 0\na: |+\n  x\n   "
    assert yamlrocks.loads(source)["a"] == "x\n "
    doc = yamlrocks.loads(source, option=RT)
    doc["z"] = 9
    assert yamlrocks.loads(reemit.emit_both_ways(doc)) == {"z": 9, "a": "x\n "}


@pytest.mark.parametrize(
    "source",
    [
        b"z: 0\na: |+\n  x",
        b"z: 0\na: >+\n  x",
        b"z: 0\na: |+\n  x\n   ",
        b"- 0\n- |+\n  x",
    ],
)
def test_keep_block_scalar_at_end_of_input_keeps_its_value(source):
    """A keep-chomped block scalar that ends the input without a line break gains none when something else is edited."""
    doc = yamlrocks.loads(source, option=RT)
    if source.startswith(b"-"):
        doc[0] = 9
        expected = source.replace(b"- 0", b"- 9", 1)
    else:
        doc["z"] = 9
        expected = source.replace(b"z: 0", b"z: 9", 1)
    assert reemit.emit_both_ways(doc) == expected
    assert yamlrocks.loads(reemit.emit_both_ways(doc)) == yamlrocks.loads(expected)


def test_empty_key_reemitted_after_edit():
    """A key with no value re-emits as bare `key:` after a sibling edit."""
    doc = yamlrocks.loads(b"a:\nb: 1\n", option=RT)
    doc["b"] = 9
    assert reemit.emit_both_ways(doc) == b"a:\nb: 9\n"


def test_nested_sequence_in_sequence_reemitted():
    """A sequence nested inside a sequence re-emits in block form after edit."""
    doc = yamlrocks.loads(b"m:\n  - - 1\n    - 2\nz: 0\n", option=RT)
    doc["z"] = 9
    assert yamlrocks.loads(reemit.emit_both_ways(doc)) == {"m": [[1, 2]], "z": 9}


def test_single_quote_apostrophe_reemitted():
    """A single-quoted scalar with an embedded apostrophe re-emits doubled."""
    doc = yamlrocks.loads(b"x: 'it''s'\ny: 0\n", option=RT)
    doc["y"] = 9
    assert reemit.emit_both_ways(doc) == b"x: 'it''s'\ny: 9\n"


def test_double_quote_reemitted_after_edit():
    """A double-quoted scalar keeps its quoting when re-emitted after an edit."""
    doc = yamlrocks.loads(b'x: "dq"\ny: 0\n', option=RT)
    doc["y"] = 9
    assert reemit.emit_both_ways(doc) == b'x: "dq"\ny: 9\n'


def test_top_level_tagged_mapping_reemitted():
    """A tag on the top-level mapping re-emits on its own line after an edit."""
    doc = yamlrocks.loads(b"!mytag\nx: 1\n", option=RT)
    doc["x"] = 9
    assert reemit.emit_both_ways(doc) == b"!mytag\nx: 9\n"


def test_block_collection_tag_and_anchor_reemitted():
    """A block mapping carrying both a tag and an anchor re-emits both, in their order."""
    doc = yamlrocks.loads(b"data: &a !mytag\n  x: 1\nz: 0\n", option=RT)
    doc["z"] = 9
    assert reemit.emit_from_tree(doc) == b"data: &a !mytag\n  x: 1\nz: 9\n"


def test_assign_none_emits_empty_value():
    """Assigning None emits a bare `key:` with no value (the round-trip default,
    matching how configurations are usually hand-written)."""
    doc = yamlrocks.loads(b"x: 1\n", option=RT)
    doc["x"] = None
    assert reemit.emit_both_ways(doc) == b"x:\n"


def test_assign_none_with_tilde_flag_emits_tilde():
    """OPT_NULL_AS_TILDE renders an assigned None as `~` on re-emission."""
    doc = yamlrocks.loads(b"x: 1\n", option=RT | yamlrocks.OPT_NULL_AS_TILDE)
    doc["x"] = None
    assert reemit.emit_both_ways(doc) == b"x: ~\n"
    new = yamlrocks.loads(b"a: 1\n", option=RT | yamlrocks.OPT_NULL_AS_TILDE)
    new["b"] = None
    assert reemit.emit_both_ways(new) == b"a: 1\nb: ~\n"


def test_assign_none_with_keyword_flag_emits_null():
    """OPT_NULL_AS_KEYWORD renders an assigned None as the explicit `null`."""
    doc = yamlrocks.loads(b"x: 1\n", option=RT | yamlrocks.OPT_NULL_AS_KEYWORD)
    doc["x"] = None
    assert reemit.emit_both_ways(doc) == b"x: null\n"


def test_loaded_nulls_keep_their_form_when_a_sibling_is_edited():
    """The null style applies only to edited-in nulls: loaded nulls re-emit in
    their original form so an untouched value stays byte-for-byte, even when a
    sibling edit forces re-emission and a non-default null style is active."""
    src = b"a:\nb: null\nc: ~\nd: 1\n"
    doc = yamlrocks.loads(src, option=RT | yamlrocks.OPT_NULL_AS_TILDE)
    doc["d"] = 2
    assert reemit.emit_both_ways(doc) == b"a:\nb: null\nc: ~\nd: 2\n"


def test_null_style_flags_mutually_exclusive_on_load():
    """Both null-style flags together is a ValueError at load time too."""
    with pytest.raises(ValueError, match="mutually exclusive"):
        yamlrocks.loads(
            b"x: 1\n",
            option=RT | yamlrocks.OPT_NULL_AS_KEYWORD | yamlrocks.OPT_NULL_AS_TILDE,
        )


def test_assign_bool_emits_keyword():
    """Assigning a bool emits the canonical true/false keyword."""
    doc = yamlrocks.loads(b"x: 0\n", option=RT)
    doc["x"] = True
    assert reemit.emit_both_ways(doc) == b"x: true\n"


def test_assign_float_emits_decimal():
    """Assigning a float emits its decimal form."""
    doc = yamlrocks.loads(b"x: 0\n", option=RT)
    doc["x"] = 3.14
    assert reemit.emit_both_ways(doc) == b"x: 3.14\n"


def test_assign_infinity_emits_inf():
    """Assigning positive and negative infinity emits the .inf spelling."""
    doc = yamlrocks.loads(b"x: 0\ny: 0\n", option=RT)
    doc["x"] = float("inf")
    doc["y"] = float("-inf")
    out = reemit.emit_both_ways(doc)
    assert b"x: .inf" in out
    assert b"y: -.inf" in out


def test_assign_nan_emits_nan():
    """Assigning NaN emits the .nan spelling."""
    doc = yamlrocks.loads(b"x: 0\n", option=RT)
    doc["x"] = float("nan")
    assert reemit.emit_both_ways(doc) == b"x: .nan\n"


def test_assign_string_needing_quotes_is_quoted():
    """Assigning a string that resolves to a keyword is double-quoted by default."""
    doc = yamlrocks.loads(b"x: 0\n", option=RT)
    doc["x"] = "yes"
    assert reemit.emit_both_ways(doc) == b'x: "yes"\n'


def test_assign_string_with_single_quotes_flag():
    """OPT_SINGLE_QUOTES makes an assigned forced-quote string single-quoted."""
    doc = yamlrocks.loads(b"x: 0\n", option=RT | yamlrocks.OPT_SINGLE_QUOTES)
    doc["x"] = "yes"
    assert reemit.emit_both_ways(doc) == b"x: 'yes'\n"


def test_assign_list_emits_block_sequence():
    """Assigning a list emits a block sequence under the key."""
    doc = yamlrocks.loads(b"x: 0\n", option=RT)
    doc["x"] = [1, 2, "three"]
    assert yamlrocks.loads(reemit.emit_both_ways(doc)) == {"x": [1, 2, "three"]}


def test_assign_dict_emits_nested_mapping():
    """Assigning a dict emits a nested mapping under the key."""
    doc = yamlrocks.loads(b"x: 0\n", option=RT)
    doc["x"] = {"a": 1, "b": 2}
    assert yamlrocks.loads(reemit.emit_both_ways(doc)) == {"x": {"a": 1, "b": 2}}


def test_assign_unsupported_type_raises_type_error():
    """Assigning an unconvertible Python object raises a TypeError."""
    doc = yamlrocks.loads(b"x: 0\n", option=RT)
    with pytest.raises(TypeError, match="cannot convert"):
        doc["x"] = object()


def test_assign_cyclic_structure_raises_not_crashes():
    """Assigning a self-referential object raises instead of crashing."""
    doc = yamlrocks.loads(b"x: 1\n", option=RT)
    d: dict = {}
    d["self"] = d
    with pytest.raises(ValueError, match="deeply nested"):
        doc["x"] = d


def test_get_default_is_optional_on_a_document():
    """`doc.get(key)` works without a default and returns `None` for a miss."""
    doc = yamlrocks.loads(b"a: 1\n", option=RT)
    assert doc.get("a") == 1
    assert doc.get("missing") is None
    assert doc.get("missing", default=0) == 0
    assert doc.get(key="a", default=0) == 1


def test_get_default_is_optional_on_a_view():
    """`view.get(key)` works without a default, on a mapping and on a sequence."""
    doc = yamlrocks.loads(b"m: {a: 1}\nl: [x]\n", option=RT)
    assert doc["m"].get("a") == 1
    assert doc["m"].get("missing") is None
    assert doc["m"].get("missing", default=0) == 0
    assert doc["l"].get(0) == "x"
    assert doc["l"].get(5) is None


# -- Views read through aliases and merge keys, as to_dict() does -----------------

ALIASED = "base: &x {v: 1}\nref: *x\nm: {<<: *x, w: 2}\n"


def test_a_view_of_an_alias_reads_the_definition():
    """`d["ref"]["v"]` reads through `ref: *x` into `&x`, as `to_dict()` does."""
    doc = yamlrocks.loads(ALIASED, option=RT)
    assert doc["ref"]["v"] == 1
    assert doc["ref"].get("v") == 1
    assert "v" in doc["ref"]
    assert doc["ref"].keys() == ["v"]
    assert len(doc["ref"]) == 1
    assert doc["ref"].unwrap() == doc.to_dict()["ref"]


def test_a_view_of_an_alias_misses_what_the_definition_lacks():
    """A key the definition does not have is missing through the alias too."""
    doc = yamlrocks.loads(ALIASED, option=RT)
    with pytest.raises(KeyError):
        doc["ref"]["w"]
    assert doc["ref"].get("w") is None
    assert "w" not in doc["ref"]


def test_a_view_of_an_aliased_sequence_is_a_sequence():
    """An alias of a sequence reads as a sequence: indexes, length, iteration."""
    doc = yamlrocks.loads("s: &s [1, 2, {a: 3}]\nt: *s\n", option=RT)
    assert doc["t"][0] == 1
    assert doc["t"][2]["a"] == 3
    assert len(doc["t"]) == 3
    first, second, third = doc["t"]
    assert (first, second, third.unwrap()) == (1, 2, {"a": 3})
    with pytest.raises(IndexError):
        doc["t"][3]


def test_a_mapping_reads_the_keys_its_merge_brings_in():
    """`d["m"]` has the merged `v` and its own `w`, in `to_dict()` order."""
    doc = yamlrocks.loads(ALIASED, option=RT)
    assert doc["m"]["v"] == 1
    assert doc["m"]["w"] == 2
    assert "v" in doc["m"]
    assert doc["m"].get("v") == 1
    assert len(doc["m"]) == 2
    assert doc["m"].keys() == list(doc.to_dict()["m"]) == ["v", "w"]


def test_a_top_level_merge_is_read_by_the_document():
    """`doc[key]` sees a key the document root merges in."""
    doc = yamlrocks.loads("base: &b {x: 1, y: 2}\n<<: *b\ny: 3\n", option=RT)
    assert doc["x"] == 1
    assert doc["y"] == 3
    assert "x" in doc
    assert doc.keys() == list(doc.to_dict())


@pytest.mark.parametrize(
    "src",
    [
        pytest.param("a: &a {x: 1, y: 1}\nm: {x: 9, <<: *a}\n", id="explicit-first"),
        pytest.param("a: &a {x: 1, y: 1}\nm: {<<: *a, x: 9}\n", id="explicit-last"),
    ],
)
def test_an_explicit_key_wins_over_a_merged_one(src: str):
    """An explicit key wins over the same key merged in, wherever it is written."""
    doc = yamlrocks.loads(src, option=RT)
    assert doc["m"]["x"] == 9
    assert doc["m"]["y"] == 1
    assert doc["m"].keys() == list(doc.to_dict()["m"])


def test_an_earlier_merge_source_wins_over_a_later_one():
    """In `<<: [*a, *b]` a key both have is read from `*a`."""
    src = "a: &a {x: 1, y: 1}\nb: &b {y: 2, z: 2}\nm: {<<: [*a, *b]}\n"
    doc = yamlrocks.loads(src, option=RT)
    assert (doc["m"]["x"], doc["m"]["y"], doc["m"]["z"]) == (1, 1, 2)
    assert dict(doc["m"].items()) == doc.to_dict()["m"]


def test_a_merge_source_that_merges_is_read_whole():
    """A merged mapping's own merge keys count too, its explicit keys first."""
    src = "a: &a {x: 1, y: 1}\nb: &b {<<: *a, y: 2}\nm: {<<: *b, z: 3}\n"
    doc = yamlrocks.loads(src, option=RT)
    assert (doc["m"]["x"], doc["m"]["y"], doc["m"]["z"]) == (1, 2, 3)
    assert doc["m"].keys() == list(doc.to_dict()["m"])


def test_equal_numbers_through_a_merge_are_one_key():
    """`1` merged in and an explicit `1.0` are one key, the explicit value wins."""
    doc = yamlrocks.loads("a: &a {1: one}\nm: {<<: *a, 1.0: uno}\n", option=RT)
    assert doc["m"][1] == "uno"
    assert doc["m"][True] == "uno"
    assert len(doc["m"]) == 1
    assert dict(doc["m"].items()) == doc.to_dict()["m"]


def test_a_nested_alias_is_followed_at_every_level():
    """An alias inside an aliased mapping is followed too."""
    doc = yamlrocks.loads("a: &a {x: 1}\nb: &b {inner: *a, y: 2}\nc: *b\n", option=RT)
    assert doc["c"]["inner"]["x"] == 1
    assert doc["c"]["y"] == 2


def test_an_unmergeable_merge_value_stays_under_its_key():
    """A scalar merge value stays under `<<`, as `to_dict()` keeps it."""
    doc = yamlrocks.loads("m: {<<: 5, a: 1}\n", option=RT)
    assert doc["m"].keys() == list(doc.to_dict()["m"]) == ["<<", "a"]
    assert doc["m"]["<<"] == 5


def test_reading_through_aliases_and_merges_changes_nothing():
    """Reads through an alias or a merge leave the document byte for byte."""
    src = ALIASED + "s: &s [1]\nt: *s\n"
    doc = yamlrocks.loads(src, option=RT)
    doc["m"].items()
    list(doc["t"])
    doc["ref"]["v"]
    assert doc.to_yaml().decode() == src


def test_reading_one_alias_does_not_need_the_others():
    """Reads through one alias of a large anchor aliased many times stay cheap."""
    big = "{" + ", ".join(f"k{i}: {i}" for i in range(2000)) + "}"
    src = f"base: &b {big}\n" + "".join(f"r{i}: *b\n" for i in range(500))
    doc = yamlrocks.loads(src, option=RT)
    assert doc["r7"]["k1999"] == 1999
    assert doc["r400"].get("k5") == 5


# -- Writes through an alias are refused, a merged key is overridden here ----------


@pytest.mark.parametrize(
    "edit",
    [
        pytest.param(lambda doc: doc["ref"].__setitem__("v", 2), id="set"),
        pytest.param(lambda doc: doc["ref"].__delitem__("v"), id="delete"),
        pytest.param(lambda doc: doc["ref"].__setitem__("new", 2), id="add"),
    ],
)
def test_a_write_through_an_alias_is_refused(edit):
    """A write through `ref: *x` would change `&x`, so it raises and changes nothing."""
    doc = yamlrocks.loads(ALIASED, option=RT)
    with pytest.raises(ValueError, match=r"alias \*x.*detach\(\)"):
        edit(doc)
    assert doc.to_yaml().decode() == ALIASED


def test_a_write_deep_through_an_alias_is_refused():
    """A view taken below an alias refuses writes too."""
    doc = yamlrocks.loads("a: &a {x: {y: 1}}\nb: *a\n", option=RT)
    inner = doc["b"]["x"]
    with pytest.raises(ValueError, match=r"alias \*a"):
        inner["y"] = 2
    assert doc.to_dict() == {"a": {"x": {"y": 1}}, "b": {"x": {"y": 1}}}


def test_a_write_through_an_aliased_sequence_is_refused():
    """Assigning or deleting an item of an aliased sequence is refused."""
    doc = yamlrocks.loads("s: &s [1, 2]\nt: *s\n", option=RT)
    with pytest.raises(ValueError, match=r"alias \*s"):
        doc["t"][0] = 9
    with pytest.raises(ValueError, match=r"alias \*s"):
        del doc["t"][-1]


def test_a_write_after_detach_is_allowed():
    """Once the alias is detached, the copy takes writes of its own."""
    doc = yamlrocks.loads(ALIASED, option=RT)
    doc.node["ref"].detach()
    doc["ref"]["v"] = 2
    assert doc.to_dict()["ref"] == {"v": 2}
    assert doc.to_dict()["base"] == {"v": 1}


def test_a_view_below_a_detached_alias_goes_stale():
    """A view taken below an alias never reaches the definition once it is detached."""
    doc = yamlrocks.loads("a: &a {x: {y: 1}}\nb: *a\n", option=RT)
    inner = doc["b"]["x"]
    doc.node["b"].detach()
    doc["b"]["x"]["y"] = 5
    with pytest.raises(KeyError, match="stale view"):
        inner["y"]
    with pytest.raises(KeyError, match="stale view"):
        inner["y"] = 7
    assert doc.to_dict() == {"a": {"x": {"y": 1}}, "b": {"x": {"y": 5}}}


def test_a_view_of_an_item_follows_it_past_an_earlier_delete():
    """A view of a sequence item reads and writes that item once an earlier one is deleted."""
    doc = yamlrocks.loads(b"s:\n  - k: 1\n  - k: 2\n  - k: 3\n", option=RT)
    view = doc["s"][1]
    del doc["s"][0]

    assert view["k"] == 2
    view["k"] = 20
    assert doc.to_yaml() == b"s:\n  - k: 20\n  - k: 3\n"


def test_a_view_of_a_deleted_item_goes_stale():
    """A view of a deleted item is stale, even with another item now at its index."""
    doc = yamlrocks.loads(b"s:\n  - k: 1\n  - k: 2\n  - k: 3\n", option=RT)
    view = doc["s"][1]
    del doc["s"][1]

    with pytest.raises(KeyError, match="stale view"):
        view["k"]
    with pytest.raises(KeyError, match="stale view"):
        view["k"] = 5
    assert doc.to_dict() == {"s": [{"k": 1}, {"k": 3}]}


def test_a_view_of_an_item_stays_on_its_replacement():
    """Assigning a sequence item keeps a view of it on the new value."""
    doc = yamlrocks.loads(b"s:\n  - k: 1\n  - k: 2\n", option=RT)
    view = doc["s"][1]
    doc["s"][1] = {"k": "new"}
    del doc["s"][0]

    assert view["k"] == "new"


def test_a_view_through_an_alias_follows_its_item():
    """A view of an item reached through an alias follows the item in the definition."""
    doc = yamlrocks.loads(b"a: &a [{n: 1}, {n: 2}]\nb: *a\n", option=RT)
    view = doc["b"][1]
    del doc["a"][0]

    assert view["n"] == 2
    assert view.node["n"].value == 2


def test_a_view_at_a_detached_alias_reads_the_copy():
    """A view of the alias itself follows its path again, to the copy."""
    doc = yamlrocks.loads("a: &a {x: 1}\nb: *a\n", option=RT)
    view = doc["b"]
    doc.node["b"].detach()
    view["x"] = 2
    assert doc.to_dict() == {"a": {"x": 1}, "b": {"x": 2}}


MERGED_DEFAULTS = (
    "defaults: &d {image: base, restart: always}\nweb:\n  <<: *d\n  port: 80\n"
)


def test_writing_a_merged_key_overrides_it_in_this_mapping():
    """`web["image"] = x` adds an explicit key to `web`, and `defaults` stays."""
    doc = yamlrocks.loads(MERGED_DEFAULTS, option=RT)
    doc["web"]["image"] = "nginx"
    assert doc.to_yaml().decode() == MERGED_DEFAULTS + "  image: nginx\n"
    assert doc["web"]["image"] == "nginx"
    assert yamlrocks.loads(doc.to_yaml()) == {
        "defaults": {"image": "base", "restart": "always"},
        "web": {"image": "nginx", "restart": "always", "port": 80},
    }


def test_deleting_a_merged_key_is_refused():
    """`del web["image"]` has no entry of `web` to delete, so it raises."""
    doc = yamlrocks.loads(MERGED_DEFAULTS, option=RT)
    with pytest.raises(ValueError, match=r"cannot delete 'image'.*no entry here"):
        del doc["web"]["image"]
    assert doc.to_yaml().decode() == MERGED_DEFAULTS


def test_a_write_into_a_merged_mapping_is_refused():
    """A view of a mapping a merge brings in refuses writes into it."""
    doc = yamlrocks.loads("m:\n  <<: {a: {b: 1}}\n  c: 2\n", option=RT)
    with pytest.raises(ValueError, match="merge key"):
        doc["m"]["a"]["b"] = 2


def test_a_top_level_merged_key_is_overridden_at_the_top():
    """A key the document root merges in is overridden at the root."""
    doc = yamlrocks.loads("base: &b {x: 1}\n<<: *b\n", option=RT)
    doc["x"] = 2
    assert doc.to_dict() == {"base": {"x": 1}, "x": 2}


def test_a_new_key_in_a_mapping_with_a_merge_is_added():
    """A key the mapping does not have at all is added as usual."""
    doc = yamlrocks.loads(ALIASED, option=RT)
    doc["m"]["new"] = 3
    assert doc.to_dict()["m"] == {"v": 1, "w": 2, "new": 3}
    assert doc.to_yaml() == b"base: &x {v: 1}\nref: *x\nm: {<<: *x, w: 2, new: 3}\n"


def test_an_explicit_key_next_to_a_merge_is_written():
    """The mapping's own key is written and deleted as usual."""
    doc = yamlrocks.loads(ALIASED, option=RT)
    doc["m"]["w"] = 5
    assert doc.to_dict()["m"] == {"v": 1, "w": 5}
    del doc["m"]["w"]
    assert doc.to_dict()["m"] == {"v": 1}


def test_deleting_an_explicit_key_uncovers_the_merged_one():
    """With the explicit key gone, the merged value reads through again."""
    doc = yamlrocks.loads("a: &a {x: 1}\nm: {<<: *a, x: 9}\n", option=RT)
    del doc["m"]["x"]
    assert doc["m"]["x"] == 1
    assert doc.to_dict()["m"] == {"x": 1}


# -- Reads agree with to_dict() where no path reaches the node ---------------------


def test_an_alias_of_a_definition_under_a_collection_key_reads_whole():
    """`ref: *d` with `&d` under `? [k]` reads as its definition."""
    doc = yamlrocks.loads("? [k]\n: &d {a: 1, b: 2}\nref: *d\n", option=RT)
    ref = doc["ref"]
    assert (len(ref), ref["a"], ref.keys()) == (2, 1, ["a", "b"])
    assert dict(ref.items()) == ref.unwrap() == {"a": 1, "b": 2}
    with pytest.raises(ValueError, match=r"alias \*d"):
        ref["a"] = 2


def test_a_merge_of_a_definition_under_a_collection_key_reads_whole():
    """`<<: *d` with `&d` under `? [k]` brings its keys in for every read."""
    doc = yamlrocks.loads("? [k]\n: &d {a: 1}\nm: {<<: *d}\n", option=RT)
    m = doc["m"]
    assert "a" in m
    assert (m["a"], m.get("a"), m.items()) == (1, 1, [("a", 1)])


def test_a_merge_through_an_alias_key_reads_whole():
    """`*k : {a: 1}` with `&k <<` is a merge, for `[]` as for `keys()`."""
    doc = yamlrocks.loads("k: &k <<\nm: {*k : {a: 1}}\n", option=RT)
    assert doc.to_dict()["m"] == {"a": 1}
    assert doc["m"].keys() == ["a"]
    assert doc["m"]["a"] == 1


def test_a_source_merged_twice_keeps_to_dict_order():
    """A source reached twice gives the same keys, in the order `to_dict()` has."""
    doc = yamlrocks.loads(
        "s: &s [a]\nm: &m {<<: [*s], y: 1}\nn: {<<: [*s, *m]}\n", option=RT
    )
    assert doc["n"].keys() == list(doc.to_dict()["n"]) == ["<<", "y"]


def test_a_merge_of_an_aliased_null_merges_nothing():
    """`<<: *n` with `&n null` leaves no `<<` key, as `to_dict()` has it."""
    doc = yamlrocks.loads("n: &n null\nm: {<<: *n, a: 1}\n", option=RT)
    assert doc["m"].keys() == list(doc.to_dict()["m"]) == ["a"]


def test_a_collection_key_is_listed_as_to_dict_keys_it():
    """`keys()` gives a collection key as the tuple `to_dict()` keys it by."""
    doc = yamlrocks.loads("? [a]\n: 1\nk: &k {x: 1}\n*k : 2\n", option=RT)
    assert doc.keys() == list(doc.to_dict()) == [("a",), "k", (("x", 1),)]


def test_items_of_a_large_merge_stay_linear():
    """`items()` of a mapping merging 20,000 keys reads like `to_dict()`."""
    big = "{" + ", ".join(f"k{i}: {i}" for i in range(20000)) + "}"
    doc = yamlrocks.loads(f"base: &b {big}\nm: {{<<: *b, x: 1}}\n", option=RT)
    assert dict(doc["m"].items()) == doc.to_dict()["m"]
    assert doc["m"].values()[-1] == 1


def test_a_long_merge_chain_reads_in_linear_time():
    """`keys()` of the last of 20,000 mappings, each merging the one before, stays fast."""
    links = ["a0: &a0 {k0: 0}"]
    links += [f"a{i}: &a{i} {{<<: *a{i - 1}, k{i}: {i}}}" for i in range(1, 20000)]
    doc = yamlrocks.loads("\n".join(links) + "\n", option=RT)
    last = doc["a19999"]
    assert last.keys() == [f"k{i}" for i in range(20000)]
    assert last.values()[:2] == [0, 1]


def test_a_merge_chain_with_overrides_reads_like_to_dict():
    """Keys a chain of merges overrides on the way keep `to_dict()` order and values."""
    doc = yamlrocks.loads(
        "a: &a {x: 1, y: 1}\n"
        "b: &b {y: 2, <<: *a, z: 2, x: 2}\n"
        "c: &c {<<: [*b, *a], w: 3, y: 3}\n"
        "d: {z: 4, <<: *c, <<: *a}\n",
        option=RT,
    )
    for key in "abcd":
        assert doc[key].items() == list(doc.to_dict()[key].items())


def test_an_aliased_merge_directive_is_reached_by_its_string():
    """`*k : {a: 1}` with `&k <<` is the merge directive `doc[...]["<<"]` reads and writes."""
    doc = yamlrocks.loads("k: &k <<\nm: {*k : {a: 1}}\n", option=RT)
    assert doc["m"]["<<"].unwrap() == {"a": 1}
    assert doc.node["m"]["<<"].value == {"a": 1}
    doc["m"]["<<"] = {"b": 2}
    assert reemit.emit_both_ways(doc) == b"k: &k <<\nm: {*k : {b: 2}}\n"


def test_deleting_an_aliased_literal_merge_string_keeps_the_merge():
    """`del` of `"<<"` removes the aliased literal key `[]` reads, not the merge directive."""
    doc = yamlrocks.loads("k: &k '<<'\nm: {*k : literal, <<: {x: 1}}\n", option=RT)
    assert doc["m"]["<<"] == "literal"
    del doc["m"]["<<"]
    assert doc.to_yaml() == b"k: &k '<<'\nm: {<<: {x: 1}}\n"


class _MergeString(str):
    """A `str` subclass, which takes the Python `==` path of a lookup."""


def test_a_str_subclass_finds_the_literal_next_to_an_aliased_merge():
    """A `str` subclass `"<<"` reaches the literal key, not an aliased merge directive."""
    doc = yamlrocks.loads("k: &k <<\nm: {'<<': literal, *k : {x: 1}}\n", option=RT)
    assert doc["m"][_MergeString("<<")] == "literal"
    del doc["m"][_MergeString("<<")]
    assert doc.to_yaml() == b"k: &k <<\nm: {*k : {x: 1}}\n"


def test_a_scalar_merge_value_leaves_a_literal_merge_string_be():
    """`items()` keeps an explicit `"<<"` over a merge value that does not merge."""
    doc = yamlrocks.loads("m: {'<<': literal, <<: 5}\n", option=RT)
    assert doc["m"].items() == list(doc.to_dict()["m"].items()) == [("<<", "literal")]
    assert doc["m"].values() == ["literal"]


def test_a_tagged_empty_merge_value_stays_under_the_merge_key():
    """`<<: !!str` is the empty string, kept under `<<` as `to_dict()` keeps it."""
    doc = yamlrocks.loads("m:\n  <<: !!str\n  a: 1\n", option=RT)
    assert doc["m"].keys() == list(doc.to_dict()["m"]) == ["<<", "a"]
    assert len(doc["m"]) == 2
    untagged = yamlrocks.loads("m:\n  <<:\n  a: 1\n", option=RT)
    assert untagged["m"].keys() == ["a"]


def test_a_view_through_a_key_made_an_alias_goes_stale():
    """A view taken through a key that `make_alias` then rewrites does not write elsewhere."""
    doc = yamlrocks.loads("seed: &k b\n&old a: {x: 1}\n", option=RT)
    view = doc["a"]
    doc.anchors["old"][0].make_alias("k")
    with pytest.raises(KeyError, match="stale view"):
        view["x"] = 2
    assert doc.to_yaml() == b"seed: &k b\n*k : {x: 1}\n"


def test_a_view_through_an_alias_key_goes_stale_when_its_definition_changes():
    """A view taken through `*k :` stops working once `&k` reads as another key."""
    doc = yamlrocks.loads("k: &k a\n*k : {x: 1}\n", option=RT)
    view = doc["a"]
    doc.node["k"].value = "b"
    with pytest.raises(KeyError, match="stale view"):
        view["x"]
    with pytest.raises(KeyError, match="stale view"):
        view["x"] = 2
    assert reemit.emit_both_ways(doc) == b"k: &k b\n*k : {x: 1}\n"


def test_a_view_past_an_alias_through_an_alias_key_goes_stale_too():
    """The same holds for an alias key inside a definition a view reached through an alias."""
    doc = yamlrocks.loads("k: &k a\nd: &d {*k : {x: 1}}\nr: *d\n", option=RT)
    view = doc["r"]["a"]
    assert view["x"] == 1
    doc.node["k"].value = "b"
    with pytest.raises(KeyError, match="stale view"):
        view["x"]


def test_walk_of_a_view_at_an_alias_is_one_leaf():
    """`walk()` of a view at an alias lists it as `doc.walk()` does, one resolved leaf."""
    doc = yamlrocks.loads("base: &x {v: 1}\nref: *x\n", option=RT)
    assert doc["ref"].walk() == [((), {"v": 1})]
    assert doc.walk()[-1] == (("ref",), {"v": 1})


MERGED_LITERAL = "base: &b {'<<': literal, x: 1}\nm: {<<: *b}\n"


def test_a_merged_literal_merge_string_is_read_like_any_merged_key():
    """`"<<"` reads the literal a merge brings in, as `items()` and `to_dict()` do."""
    doc = yamlrocks.loads(MERGED_LITERAL, option=RT)
    assert doc["m"]["<<"] == doc["m"].get("<<") == doc.to_dict()["m"]["<<"] == "literal"
    assert doc["m"][_MergeString("<<")] == "literal"
    assert "<<" in doc["m"]


def test_writing_a_merged_literal_merge_string_overrides_it_here():
    """Assigning `"<<"` next to a merged literal adds a local override, keeping the merge."""
    doc = yamlrocks.loads(MERGED_LITERAL, option=RT)
    doc["m"]["<<"] = "mine"
    assert doc.to_yaml() == (
        b"base: &b {'<<': literal, x: 1}\nm: {<<: *b, \"<<\": mine}\n"
    )
    assert doc.to_dict()["m"] == {"<<": "mine", "x": 1}


def test_deleting_a_merged_literal_merge_string_is_refused():
    """`del` of a `"<<"` the mapping only has through a merge raises and keeps the merge."""
    doc = yamlrocks.loads(MERGED_LITERAL, option=RT)
    with pytest.raises(ValueError, match="only through a merge key"):
        del doc["m"]["<<"]
    assert doc.to_yaml() == MERGED_LITERAL.encode()


KEPT_IN_SOURCE = "m: {<<: {<<: 5, x: 1}}\n"


def test_a_merge_value_kept_in_a_merged_mapping_is_read_as_merged():
    """`"<<"` reads the `<<: 5` a merged mapping keeps, as `items()` and `to_dict()` do."""
    doc = yamlrocks.loads(KEPT_IN_SOURCE, option=RT)
    assert (
        doc["m"]["<<"] == doc["m"][_MergeString("<<")] == doc.to_dict()["m"]["<<"] == 5
    )
    assert doc["m"].items() == [("<<", 5), ("x", 1)]
    assert doc.node["m"]["<<"].value == doc.locate(["m", "<<"]).value == 5


def test_a_merge_value_kept_in_a_merged_mapping_is_overridden_not_replaced():
    """Assigning that `"<<"` adds an override and keeps the merge; deleting it raises."""
    doc = yamlrocks.loads(KEPT_IN_SOURCE, option=RT)
    doc["m"]["<<"] = "mine"
    assert doc.to_yaml() == b'm: {<<: {<<: 5, x: 1}, "<<": mine}\n'
    assert doc.to_dict()["m"] == {"<<": "mine", "x": 1}

    doc = yamlrocks.loads(KEPT_IN_SOURCE, option=RT)
    with pytest.raises(ValueError, match="only through a merge key"):
        del doc["m"]["<<"]
    assert doc.to_yaml() == KEPT_IN_SOURCE.encode()


def test_a_kept_merge_value_wins_over_a_later_merged_literal():
    """A `<<: 5` that claimed `"<<"` first keeps it over a literal a later merge brings in."""
    doc = yamlrocks.loads("base: &b {'<<': literal}\nm: {<<: 5, <<: *b}\n", option=RT)
    assert doc["m"]["<<"] == doc.to_dict()["m"]["<<"] == 5
    assert doc["m"].items() == [("<<", 5)]


def test_a_merged_view_goes_stale_when_its_key_becomes_an_alias():
    """A view of a merged key that `make_alias` then rewrites goes stale; a fresh one reads."""
    doc = yamlrocks.loads(
        "seed: &k a\nbase: &b {&old a: {x: 1}}\nm: {<<: *b}\n", option=RT
    )
    view = doc["m"]["a"]
    doc.anchors["old"][0].make_alias("k")
    with pytest.raises(KeyError, match="stale view"):
        view["x"]
    assert doc["m"]["a"]["x"] == 1


@pytest.fixture
def int_digit_limit():
    """Pin Python's integer digit limit to 4300, whatever the environment sets."""
    before = sys.get_int_max_str_digits()
    sys.set_int_max_str_digits(4300)
    try:
        yield 4300
    finally:
        sys.set_int_max_str_digits(before)


def test_a_local_key_reads_past_a_merged_key_python_cannot_build(int_digit_limit):
    """A `str` subclass reads and writes a key of the mapping's own next to a huge merged key."""
    big = "1" * (int_digit_limit + 10)
    doc = yamlrocks.loads(
        f"base: &b\n  ? {big}\n  : 1\nm: {{<<: *b, a: 2}}\n", option=RT
    )
    with pytest.raises(ValueError, match="digits"):
        doc.to_dict()
    assert doc["m"].get(_MergeString("a")) == 2
    doc["m"][_MergeString("a")] = 3
    assert doc["m"]["a"] == 3


class _PickyKey(str):
    """A `str` subclass whose `==` refuses to be compared with `"<<"`."""

    def __eq__(self, other):
        if other == "<<":
            raise RuntimeError("compared with <<")
        return str.__eq__(self, other)

    __hash__ = str.__hash__


def test_a_key_of_the_mapping_own_is_matched_before_the_merge_string():
    """A key that is not `"<<"` finds its own entry without being compared with `"<<"`."""
    doc = yamlrocks.loads("m: {'<<': keep, a: 2}\n", option=RT)
    assert doc["m"][_PickyKey("a")] == doc["m"].get(_PickyKey("a")) == 2
    doc["m"][_PickyKey("a")] = 3
    del doc["m"][_PickyKey("a")]
    assert doc.to_yaml() == b"m: {'<<': keep}\n"


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        ("base: &b {<<: 5, <<: 6}\nm: {<<: *b}\n", [5, 6]),
        ("m: {<<: {<<: 5, <<: 6, x: 1}}\n", [5, 6]),
        ("m: {<<: {<<: 5, x: 1}}\n", 5),
        ("m: {<<: 5, '<<': lit, <<: 6}\n", "lit"),
        ("m: {<<: [x, {a: 1}]}\n", ["x"]),
        ("m: {<<: [x, {a: 1}], <<: 7, <<: [[y, {b: 2}]]}\n", ["x", 7, ["y"]]),
    ],
)
def test_merge_values_that_do_not_merge_read_as_to_dict_keeps_them(source, expected):
    """`[]`, `items()` and `values()` give `"<<"` exactly as `to_dict()` collects it."""
    doc = yamlrocks.loads(source, option=RT)
    read = doc["m"]["<<"]
    assert (read.unwrap() if hasattr(read, "unwrap") else read) == expected
    assert doc.to_dict()["m"]["<<"] == expected
    assert dict(doc["m"].items())["<<"] == expected
    assert expected in doc["m"].values()


def test_a_collected_merge_value_is_a_snapshot_without_a_cursor():
    """A `"<<"` collected from several merge values reads as a plain list, with no node."""
    doc = yamlrocks.loads("m: {<<: 5, <<: 6, x: 1}\n", option=RT)
    assert type(doc["m"]["<<"]) is list
    assert doc.locate(["m", "<<"]) is None
    with pytest.raises(ValueError, match="no node holds"):
        doc.node["m"]["<<"]


def test_writing_a_collected_merge_value_adds_an_override():
    """Assigning a collected `"<<"` adds a literal `"<<"`, which `to_dict()` then reads."""
    doc = yamlrocks.loads("m: {<<: 5, <<: 6, x: 1}\n", option=RT)
    doc["m"]["<<"] = "W"
    assert doc.to_yaml() == b'm: {<<: 5, <<: 6, x: 1, "<<": W}\n'
    assert doc.to_dict()["m"] == {"<<": "W", "x": 1}


def test_deleting_a_collected_merge_value_removes_every_directive():
    """`del` of a collected `"<<"` of the mapping's own removes each directive it came from."""
    doc = yamlrocks.loads("m: {<<: 5, x: 1, <<: [y, {a: 2}]}\n", option=RT)
    del doc["m"]["<<"]
    assert doc.to_yaml() == b"m: {x: 1}\n"
    assert "<<" not in doc.to_dict()["m"]


def test_deleting_a_collected_merge_value_a_merge_brings_in_is_refused():
    """A collected `"<<"` the mapping only has through a merge is not deleted here."""
    doc = yamlrocks.loads("base: &b {<<: 5, <<: 6}\nm: {<<: *b}\n", option=RT)
    with pytest.raises(ValueError, match="only through a merge key"):
        del doc["m"]["<<"]


@pytest.mark.parametrize(
    "source",
    [
        "x: &x q\nbase: &b {<<: [*x]}\nm: {<<: *b}\n",
        "m: {<<: {<<: [5]}}\n",
    ],
)
def test_an_inherited_merge_list_is_the_same_view_in_items_and_item_access(source):
    """`items()` and `values()` give the same protected view of an inherited `"<<"` as `[]`."""
    doc = yamlrocks.loads(source, option=RT)
    views = [doc["m"]["<<"], doc["m"].values()[0], doc["m"].items()[0][1]]
    assert all(isinstance(view, yamlrocks.YAMLRocksDocumentView) for view in views)
    assert all(view.unwrap() == doc.to_dict()["m"]["<<"] for view in views)
    for view in views:
        with pytest.raises(ValueError, match="merge key"):
            view[0] = "changed"


def test_a_merged_merge_string_view_goes_stale_when_its_key_becomes_an_alias():
    """A view of a merged `"<<"` that `make_alias` then rewrites goes stale; a fresh one reads."""
    doc = yamlrocks.loads(
        "seed: &k '<<'\nbase: &b {&old '<<': {x: 1}}\nm: {<<: *b}\n", option=RT
    )
    view = doc["m"]["<<"]
    doc.anchors["old"][0].make_alias("k")
    with pytest.raises(KeyError, match="stale view"):
        view["x"]
    assert doc["m"]["<<"]["x"] == 1


@pytest.mark.parametrize("hops", [99, 150])
def test_a_kept_merge_list_reads_through_as_many_aliases_as_to_dict(hops):
    """A list a merge list keeps reads through a long alias chain to its end, as `to_dict()` does."""
    lines = ["a0: &a0 [leaf]"]
    lines += [f"a{i}: &a{i} [*a{i - 1}]" for i in range(1, hops + 1)]
    lines += [f"m: {{<<: [*a{hops}, {{}}]}}"]
    doc = yamlrocks.loads("\n".join(lines) + "\n", option=RT)
    expected = doc.to_dict()["m"]["<<"]

    value = expected
    for _ in range(hops + 2):
        value = value[0]
    assert value == "leaf"
    assert doc["m"]["<<"] == expected
    assert dict(doc["m"].items())["<<"] == expected


def test_a_kept_merge_list_reads_aliases_to_converted_definitions_for_free():
    """Aliases to definitions converted already cost nothing, so a kept list reads in budget."""
    lines = ["a0: &a0 [leaf]"]
    lines += [f"a{i}: &a{i} [*a{i - 1}, *a{i - 1}]" for i in range(1, 19)]
    lines += ["m: {<<: [*a18, tail, {}]}"]
    doc = yamlrocks.loads("\n".join(lines) + "\n", option=RT)
    expected = doc.to_dict()["m"]["<<"]
    assert len(expected) == 2
    assert expected[1] == "tail"
    assert doc["m"]["<<"] == expected
    assert dict(doc["m"].items())["<<"] == expected


# Each level repeats the last one twice, so the scalar `x` the first merge list
# keeps is repeated 2**39 times under `m`'s `<<`. Building that just to know
# which keys `m` has aborted the interpreter. Run in a subprocess, so a
# regression fails this test instead of taking pytest down with it.
_MERGE_LEFTOVER_BOMB = """
import yamlrocks
lines = ["a0: &a0 [x, {}]"]
lines += [f"a{i}: &a{i} [*a{i - 1}, *a{i - 1}]" for i in range(1, 40)]
lines += ["m: {<<: *a39, k: 1}"]
doc = yamlrocks.loads("\\n".join(lines) + "\\n", option=yamlrocks.OPT_ROUND_TRIP)
m = doc["m"]
assert len(m) == 2
assert m.keys() == ["<<", "k"]
assert m["k"] == m.get("k") == doc.node["m"]["k"].value == 1
assert "<<" in m
assert doc.locate(["m", "<<"]) is None
for read in (lambda: m["<<"], m.items, m.values):
    try:
        read()
    except yamlrocks.YAMLRocksParseError as error:
        assert "too many nodes" in str(error)
    else:
        raise AssertionError("the '<<' value was built")
print("OK")
"""


def test_a_merge_list_aliases_repeat_reads_its_keys_without_building_it():
    """Keys of a mapping whose `<<` keeps an alias-repeated list read without building it."""
    import subprocess

    proc = subprocess.run(
        [sys.executable, "-c", _MERGE_LEFTOVER_BOMB], capture_output=True, timeout=60
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    assert proc.stdout.strip() == b"OK"


# Every level keeps the one before inside a list of its own, so the `<<` value
# nests 20,000 lists deep; reading and freeing it must not recurse that deep.
_MERGE_LEFTOVER_DEEP = """
import threading, yamlrocks
lines = ["a0: &a0 [x, {}]"]
lines += [f"a{i}: &a{i} [*a{i - 1}, {{}}]" for i in range(1, 20000)]
lines += ["m: {<<: *a19999, k: 1}"]
doc = yamlrocks.loads("\\n".join(lines) + "\\n", option=yamlrocks.OPT_ROUND_TRIP)
# An exception in a thread does not fail the process, so the worker reports
# that it got to the end, and only then is the run OK.
finished = []
def work():
    assert len(doc["m"]) == 2
    value = doc["m"]["<<"]
    depth = 0
    while isinstance(value, list):
        value, depth = value[0], depth + 1
    assert (value, depth) == ("x", 20000)
    finished.append(True)
threading.stack_size(256 * 1024)
thread = threading.Thread(target=work)
thread.start()
thread.join()
print("OK" if finished else "FAILED")
"""


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX thread stack sizing")
def test_a_deeply_nested_merge_list_leftover_reads_on_a_small_stack():
    """A `<<` value nested 20,000 lists deep reads and frees on a 256 KB thread stack."""
    import subprocess

    proc = subprocess.run(
        [sys.executable, "-c", _MERGE_LEFTOVER_DEEP], capture_output=True, timeout=60
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    assert proc.stdout.strip() == b"OK"


# -- Iteration and the mapping protocol ---------------------------------------------


def test_iterating_a_mapping_document_yields_its_keys():
    """`list(doc)` is the keys of a mapping document, as `list(dict)` is."""
    doc = yamlrocks.loads("a: 1\nb: {c: 2}\n", option=RT)
    assert list(doc) == ["a", "b"]
    assert list(doc["b"]) == ["c"]


def test_iterating_a_mapping_with_a_merge_yields_the_merged_keys():
    """Iteration follows `to_dict()` order, merged keys included."""
    doc = yamlrocks.loads(ALIASED, option=RT)
    assert list(doc["m"]) == list(doc.to_dict()["m"])


def test_iterating_a_sequence_document_yields_its_items():
    """`list(doc)` is the items of a sequence document, containers as views."""
    doc = yamlrocks.loads("- 1\n- {a: 2}\n", option=RT)
    first, second = doc
    assert first == 1
    assert second["a"] == 2


def test_items_and_values_follow_keys():
    """`items()` and `values()` pair up with `keys()`, values as `[]` reads them."""
    doc = yamlrocks.loads(ALIASED, option=RT)
    assert [key for key, _ in doc.items()] == doc.keys()
    assert doc["m"].values() == [1, 2]
    assert dict(doc["m"].items()) == {"v": 1, "w": 2}


def test_items_hands_out_live_views():
    """A container from `items()` is a view: it writes to the document."""
    doc = yamlrocks.loads("a: {b: 1}\n", option=RT)
    ((_, view),) = doc.items()
    view["b"] = 2
    assert doc.to_dict() == {"a": {"b": 2}}


def test_values_of_a_merged_container_refuse_writes():
    """A container `values()` reads through a merge refuses writes, as `[]`'s does."""
    doc = yamlrocks.loads("a: &a {x: {y: 1}}\nm: {<<: *a}\n", option=RT)
    (merged,) = doc["m"].values()
    with pytest.raises(ValueError, match="merge key"):
        merged["y"] = 2


def test_keys_values_and_items_need_a_mapping():
    """`keys()`, `values()` and `items()` on a sequence raise `TypeError`."""
    doc = yamlrocks.loads("l: [1]\n", option=RT)
    for method in ("keys", "values", "items"):
        with pytest.raises(TypeError, match="not a mapping"):
            getattr(doc["l"], method)()


# -- Negative indices -------------------------------------------------------------


def test_a_negative_index_reads_from_the_end():
    """`d[-1]` reads the last item, of a sequence document and of a view."""
    doc = yamlrocks.loads("- a\n- [b, c]\n", option=RT)
    assert doc[-1][-1] == "c"
    assert doc[-2] == "a"
    assert doc.get(-1)[0] == "b"


def test_a_negative_index_writes_and_deletes_from_the_end():
    """`d[-1] = x` and `del d[-1]` address the last item, as in a list."""
    doc = yamlrocks.loads("l: [a, b, c]\n", option=RT)
    doc["l"][-1] = "z"
    del doc["l"][-3]
    assert doc.to_dict() == {"l": ["b", "z"]}


@pytest.mark.parametrize("index", [3, -4, 10**30, -(10**30)])
def test_an_index_out_of_range_raises_index_error(index: int):
    """An index past either end raises `IndexError` on read, write and delete."""
    doc = yamlrocks.loads("l: [a, b, c]\n", option=RT)
    with pytest.raises(IndexError):
        doc["l"][index]
    with pytest.raises(IndexError):
        doc["l"][index] = 1
    with pytest.raises(IndexError):
        del doc["l"][index]
    assert doc["l"].get(index) is None


# -- Growing and shrinking a sequence ---------------------------------------------


def test_append_insert_and_extend_work_like_a_list():
    """`append`, `insert` and `extend` change a sequence as they change a list."""
    doc = yamlrocks.loads("l:\n  - a\n  - b\n", option=RT)
    expected = ["a", "b"]
    for target in (doc["l"], expected):
        target.append({"k": [1]})
        target.insert(1, "c")
        target.extend(iter(["d", 2]))
        target.insert(-1, "e")

    assert doc.to_dict() == {"l": expected}
    assert yamlrocks.loads(doc.to_yaml()) == {"l": expected}


@pytest.mark.parametrize("index", [-(10**30), -10, -3, -1, 0, 2, 3, 10, 10**30])
def test_insert_clamps_its_index_like_a_list(index: int):
    """An index past either end inserts at that end, as `list.insert` does."""
    doc = yamlrocks.loads("l:\n  - a\n  - b\n", option=RT)
    expected = ["a", "b"]
    doc["l"].insert(index, "n")
    # A list raises OverflowError past what fits in a C index; this clamps.
    expected.insert(max(-10, min(index, 10)), "n")
    assert doc.to_dict() == {"l": expected}
    assert yamlrocks.loads(doc.to_yaml()) == {"l": expected}


@pytest.mark.parametrize("index", [None, 0, 1, -1, -3, True])
def test_pop_removes_and_returns_the_item(index: int | None):
    """`pop()` takes the last item, `pop(i)` the one at `i`, and returns it as data."""
    doc = yamlrocks.loads("l:\n  - a\n  - {k: [1, 2]}\n  - 3\n", option=RT)
    expected: list = ["a", {"k": [1, 2]}, 3]
    if index is None:
        assert doc["l"].pop() == expected.pop()
    else:
        assert doc["l"].pop(index) == expected.pop(index)
    assert doc.to_dict() == {"l": expected}
    assert yamlrocks.loads(doc.to_yaml()) == {"l": expected}


def test_pop_returns_plain_data():
    """A popped collection is a plain `dict` or `list`, the value an alias points at."""
    doc = yamlrocks.loads("b: &x {k: [1]}\nl:\n  - *x\n  - [1, 2]\n", option=RT)
    assert type(doc["l"].pop()) is list
    popped = doc["l"].pop()
    assert popped == {"k": [1]}
    assert type(popped) is dict
    assert doc.to_dict() == {"b": {"k": [1]}, "l": []}


def test_pop_from_an_empty_sequence_raises_index_error():
    """`pop()` on an empty sequence raises the `IndexError` a list raises."""
    doc = yamlrocks.loads("l: []\n", option=RT)
    with pytest.raises(IndexError, match="pop from empty list"):
        doc["l"].pop()


@pytest.mark.parametrize("index", [3, -4, 10**30, -(10**30)])
def test_pop_out_of_range_raises_index_error(index: int):
    """`pop(i)` past either end raises `IndexError` and changes nothing."""
    doc = yamlrocks.loads("l: [a, b, c]\n", option=RT)
    with pytest.raises(IndexError, match="pop index out of range"):
        doc["l"].pop(index)
    assert doc.to_yaml() == b"l: [a, b, c]\n"


@pytest.mark.parametrize("on_document", [False, True], ids=["view", "document"])
def test_pop_with_none_raises_type_error(on_document: bool):
    """`pop(None)` raises `TypeError`, as for a list, and leaves the items alone."""
    doc = yamlrocks.loads("- a\n- b\n" if on_document else "l: [a, b]\n", option=RT)
    target = doc if on_document else doc["l"]
    with pytest.raises(TypeError, match="'NoneType' object cannot be interpreted"):
        target.pop(None)
    with pytest.raises(TypeError, match="at most 1 argument"):
        target.pop(0, 1)
    assert list(target) == ["a", "b"]


def test_setting_one_past_the_end_still_raises_index_error():
    """`s[len(s)] = x` stays an `IndexError`; `append` is the way to grow."""
    doc = yamlrocks.loads("l: [a]\n", option=RT)
    with pytest.raises(IndexError):
        doc["l"][1] = "b"


@pytest.mark.parametrize(
    "call",
    [
        lambda seq: seq.pop("1"),
        lambda seq: seq.pop(1.0),
        lambda seq: seq.insert("1", "x"),
        lambda seq: seq.insert(1.5, "x"),
    ],
    ids=["pop-str", "pop-float", "insert-str", "insert-float"],
)
def test_an_index_that_is_no_integer_raises_type_error(call):
    """An index must be an integer, as for a list."""
    doc = yamlrocks.loads("l: [a, b]\n", option=RT)
    with pytest.raises(TypeError, match="cannot be interpreted as an integer"):
        call(doc["l"])
    assert doc.to_dict() == {"l": ["a", "b"]}


def test_an_index_with_dunder_index_is_accepted():
    """Anything with `__index__` serves as an index, as for a list."""

    class Two:
        def __index__(self) -> int:
            return 2

    doc = yamlrocks.loads("l: [a, b, c]\n", option=RT)
    assert doc["l"].pop(Two()) == "c"
    doc["l"].insert(Two(), "z")
    assert doc.to_dict() == {"l": ["a", "b", "z"]}


def test_extend_converts_every_value_before_adding_any():
    """`extend` with a value it cannot convert raises and adds nothing."""
    doc = yamlrocks.loads("l:\n  - a\n", option=RT)
    with pytest.raises(TypeError, match="cannot convert"):
        doc["l"].extend(["b", object()])
    with pytest.raises(TypeError, match="not iterable"):
        doc["l"].extend(5)
    assert doc.to_yaml() == b"l:\n  - a\n"


@pytest.mark.parametrize(
    "call",
    [
        lambda view: view.append(1),
        lambda view: view.insert(0, 1),
        lambda view: view.extend([1]),
        lambda view: view.pop(),
    ],
    ids=["append", "insert", "extend", "pop"],
)
def test_list_methods_on_a_mapping_raise_type_error(call):
    """The list methods are for sequences; on a mapping they raise `TypeError`."""
    doc = yamlrocks.loads("m: {x: 1}\n", option=RT)
    # An insert without a neighbouring key asks for one instead.
    message = r"\(\) needs a sequence, not a mapping|needs before= or after="
    with pytest.raises(TypeError, match=message):
        call(doc["m"])
    with pytest.raises(TypeError, match=message):
        call(doc)
    assert doc.to_yaml() == b"m: {x: 1}\n"


def test_list_methods_on_a_stream_raise_type_error():
    """A document of several documents is no sequence: index one first."""
    doc = yamlrocks.loads("a: 1\n---\n- b\n", option=RT)
    with pytest.raises(TypeError, match="only available on a single sequence"):
        doc.append(1)
    with pytest.raises(TypeError, match="only available on a single sequence"):
        doc.pop()
    doc[1].append("c")
    assert doc.to_yaml() == b"a: 1\n---\n- b\n- c\n"


def test_list_methods_on_a_document_that_is_a_sequence():
    """A document whose root is a sequence grows and shrinks like a view of one."""
    doc = yamlrocks.loads("- a\n", option=RT)
    doc.append("b")
    doc.insert(0, "z")
    doc.extend(["c"])
    assert doc.pop(0) == "z"
    assert doc.to_dict() == ["a", "b", "c"]
    assert doc.to_yaml() == b"- a\n- b\n- c\n"


def test_a_value_is_converted_as_for_an_assignment():
    """A new item is converted, or refused, as `view[i] = x` converts it."""
    values = [None, True, 1.5, "yes", "", [1], {"k": [1, {"n": None}]}, (1, 2)]
    for value in values:
        assigned = yamlrocks.loads("l: [0]\n", option=RT)
        appended = yamlrocks.loads("l: []\n", option=RT)
        try:
            assigned["l"][0] = value
        except TypeError:
            with pytest.raises(TypeError):
                appended["l"].append(value)
            continue
        appended["l"].append(value)
        assert appended.to_dict() == assigned.to_dict()


def test_appending_through_an_alias_is_refused():
    """A list reached through an alias is edited at its anchor, not here."""
    doc = yamlrocks.loads("b: &x [1]\nc: *x\n", option=RT)
    with pytest.raises(ValueError, match="cannot write through the alias"):
        doc["c"].append(2)
    doc["b"].append(2)
    assert doc.to_dict() == {"b": [1, 2], "c": [1, 2]}


def test_popping_an_anchor_an_alias_still_uses_is_refused():
    """`pop` refuses an item whose anchor an alias elsewhere still needs."""
    doc = yamlrocks.loads("l:\n  - &y v\nr: *y\n", option=RT)
    with pytest.raises(ValueError, match="would remove anchor '&y'"):
        doc["l"].pop()
    assert doc.to_dict() == {"l": ["v"], "r": "v"}


# -- Inserting a key next to another ---------------------------------------------

MAPPING = "m:\n  a: 1\n  b: 2\n  c: 3\n"


@pytest.mark.parametrize(
    ("neighbour", "order"),
    [
        pytest.param({"before": "a"}, ["n", "a", "b", "c"], id="before-the-first"),
        pytest.param({"before": "b"}, ["a", "n", "b", "c"], id="before-the-middle"),
        pytest.param({"after": "b"}, ["a", "b", "n", "c"], id="after-the-middle"),
        pytest.param({"after": "c"}, ["a", "b", "c", "n"], id="after-the-last"),
    ],
)
def test_insert_puts_the_key_next_to_its_neighbour(neighbour, order):
    """`insert(key, value, before=k)` or `after=k` places the key next to `k`."""
    doc = yamlrocks.loads(MAPPING, option=RT)
    doc["m"].insert("n", {"x": [1]}, **neighbour)

    assert list(doc["m"]) == order
    assert list(doc.to_dict()["m"]) == order
    assert doc.to_dict()["m"]["n"] == {"x": [1]}
    reloaded = yamlrocks.loads(doc.to_yaml())
    assert list(reloaded["m"]) == order
    assert reloaded == doc.to_dict()


def test_insert_on_a_document_that_is_a_mapping():
    """A document whose root is a mapping takes a keyed insert like a view of one."""
    doc = yamlrocks.loads("a: 1\nb: 2\n", option=RT)
    doc.insert("n", 0, after="a")
    doc.insert("z", 9, before="a")
    assert list(doc.to_dict()) == ["z", "a", "n", "b"]
    assert doc.to_yaml() == b"z: 9\na: 1\nn: 0\nb: 2\n"


@pytest.mark.parametrize(
    ("call", "error", "message"),
    [
        pytest.param(
            lambda m: m.insert("n", 1),
            TypeError,
            "needs before= or after=",
            id="no-neighbour",
        ),
        pytest.param(
            lambda m: m.insert("n", 1, before="a", after="b"),
            TypeError,
            "before= or after=, not both",
            id="both-neighbours",
        ),
        pytest.param(
            lambda m: m.insert("n", 1, beside="a"),
            TypeError,
            "unexpected keyword argument 'beside'",
            id="unknown-keyword",
        ),
        pytest.param(
            lambda m: m.insert(key="n", value=1, after="a"),
            TypeError,
            "missing 2 required positional arguments",
            id="key-by-keyword",
        ),
        pytest.param(
            lambda m: m.insert("n", 1, after="nope"),
            KeyError,
            "nope",
            id="missing-neighbour",
        ),
        pytest.param(
            lambda m: m.insert("n", 1, after=None),
            KeyError,
            "None",
            id="none-names-the-null-key",
        ),
        pytest.param(
            lambda m: m.insert("b", 1, after="a"),
            ValueError,
            "has it already",
            id="key-present",
        ),
        pytest.param(
            lambda m: m.insert("n", object(), after="a"),
            TypeError,
            "cannot convert",
            id="value-not-convertible",
        ),
        pytest.param(
            lambda m: m.insert(("t", 1), 1, after="a"),
            TypeError,
            "a collection key can't be added this way",
            id="collection-key",
        ),
    ],
)
def test_a_refused_insert_raises_and_changes_nothing(call, error, message):
    """A keyed insert the mapping cannot take raises and leaves the document alone."""
    doc = yamlrocks.loads(MAPPING, option=RT)
    with pytest.raises(error, match=message):
        call(doc["m"])
    assert doc.to_yaml() == MAPPING.encode()
    assert list(doc["m"]) == ["a", "b", "c"]


@pytest.mark.parametrize(
    ("source", "path", "kind"),
    [
        pytest.param("l: [a, b]\n", ("l",), "a sequence", id="sequence"),
        pytest.param("- a\n- b\n", (), "a sequence", id="document-of-a-sequence"),
    ],
)
def test_a_keyed_insert_into_no_mapping_raises_type_error(source, path, kind):
    """`before=` and `after=` are for mappings; anything else raises `TypeError`."""
    doc = yamlrocks.loads(source, option=RT)
    target = doc
    for step in path:
        target = target[step]
    with pytest.raises(TypeError, match=f"needs a mapping, not {kind}"):
        target.insert("n", 1, after="a")
    assert doc.to_yaml() == source.encode()


def test_a_keyed_insert_into_a_stream_raises_type_error():
    """A document of several documents takes no insert: index one first."""
    doc = yamlrocks.loads("a: 1\n---\nb: 2\n", option=RT)
    with pytest.raises(TypeError, match="only available on a single mapping"):
        doc.insert("n", 1, after="a")
    doc[1].insert("n", 1, after="b")
    assert doc.to_yaml() == b"a: 1\n---\nb: 2\nn: 1\n"


def test_a_key_found_only_through_a_merge_is_no_neighbour():
    """A key a mapping has only through `<<` has no entry to insert next to."""
    doc = yamlrocks.loads("base: &b {x: 1}\nm:\n  <<: *b\n  a: 1\n", option=RT)
    with pytest.raises(KeyError, match="only through a merge key"):
        doc["m"].insert("n", 1, after="x")
    assert doc.to_dict() == {"base": {"x": 1}, "m": {"x": 1, "a": 1}}


def test_a_key_found_only_through_a_merge_can_be_inserted():
    """A merged key inserted is a local override, as an assignment makes it."""
    source = "base: &b {x: 1, y: 2}\nm:\n  <<: *b\n  a: 1\n"
    inserted = yamlrocks.loads(source, option=RT)
    assigned = yamlrocks.loads(source, option=RT)
    inserted["m"].insert("x", 9, after="a")
    assigned["m"]["x"] = 9

    assert inserted.to_dict() == assigned.to_dict()
    assert inserted.to_dict()["m"] == {"x": 9, "y": 2, "a": 1}
    assert yamlrocks.loads(inserted.to_yaml()) == inserted.to_dict()
    assert inserted.to_yaml() == source.encode() + b"  x: 9\n"


def test_the_merge_key_is_a_neighbour():
    """`before="<<"` puts a key above the merge key, as `view["<<"]` addresses it."""
    doc = yamlrocks.loads("base: &b {x: 1}\nm:\n  <<: *b\n  a: 1\n", option=RT)
    doc["m"].insert("n", 0, before="<<")
    assert doc.to_yaml() == b"base: &b {x: 1}\nm:\n  n: 0\n  <<: *b\n  a: 1\n"
    assert doc.to_dict()["m"] == {"n": 0, "x": 1, "a": 1}

    # The merge key is there already, so it is no key to insert.
    with pytest.raises(ValueError, match="has it already"):
        doc["m"].insert("<<", {"y": 2}, after="a")


INHERITED_MERGE_LITERAL = "base: &b {'<<': 1}\nm: {<<: *b, a: 1}\n"


@pytest.mark.parametrize(
    ("where", "expected"),
    [
        ("before", "m: {n: 9, <<: *b, a: 1}\n"),
        ("after", "m: {<<: *b, n: 9, a: 1}\n"),
    ],
)
def test_the_merge_key_is_a_neighbour_when_it_merges_a_literal_merge_key(
    where, expected
):
    """A `'<<'` merged in does not hide the local merge key as the place to insert."""
    doc = yamlrocks.loads(INHERITED_MERGE_LITERAL, option=RT)
    doc["m"].insert("n", 9, **{where: "<<"})
    assert doc.to_yaml() == ("base: &b {'<<': 1}\n" + expected).encode()
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


def test_a_merged_literal_merge_key_still_cannot_be_deleted():
    """Deleting `"<<"` still means the merged literal, which has no entry here."""
    doc = yamlrocks.loads(INHERITED_MERGE_LITERAL, option=RT)
    with pytest.raises(ValueError, match="only through a merge key"):
        del doc["m"]["<<"]
    assert doc.to_yaml() == INHERITED_MERGE_LITERAL.encode()


def test_a_merged_literal_merge_key_without_a_local_one_is_no_neighbour():
    """With no `<<` entry of its own, the mapping has nothing to insert next to."""
    doc = yamlrocks.loads("base: &b {'<<': 1}\nm: {a: 1}\n", option=RT)
    with pytest.raises(KeyError):
        doc["m"].insert("n", 9, before="<<")


class _NeverEqualText(str):
    """A text that equals nothing, itself included."""

    __hash__ = str.__hash__

    def __eq__(self, other):
        return False


class _NeverEqualNumber(int):
    """A number that equals nothing, itself included."""

    __hash__ = int.__hash__

    def __eq__(self, other):
        return False


@pytest.mark.parametrize(
    ("source", "key"),
    [
        pytest.param("a: 1\n", _NeverEqualText("a"), id="text-subclass"),
        pytest.param("1: 1\n", _NeverEqualNumber(1), id="number-subclass"),
        pytest.param("1: 1\n", 1.0, id="float-of-an-integer"),
        pytest.param("1: 1\n", True, id="bool-of-an-integer"),
        pytest.param("1.0: 1\n", 1, id="integer-of-a-float"),
        pytest.param("'a': 1\n", "a", id="quoted"),
        pytest.param("~: 1\n", None, id="null"),
    ],
)
def test_a_key_is_present_as_it_is_written_not_as_python_compares_it(source, key):
    """The written key decides: an insert refuses it, an assignment replaces it."""
    doc = yamlrocks.loads(source, option=RT)
    with pytest.raises(ValueError, match="has it already"):
        doc.insert(key, 2, before=next(iter(doc)))
    assert doc.to_yaml() == source.encode()

    doc[key] = 2
    assert doc.to_yaml().count(b"\n") == 1
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(("source", "key"), [("1: x\n", "1"), ("'1': x\n", 1)])
def test_a_text_key_and_a_number_key_are_different_keys(source, key):
    """`"1"` and `1` stay two keys for an insert, as for an assignment."""
    inserted = yamlrocks.loads(source, option=RT)
    assigned = yamlrocks.loads(source, option=RT)
    inserted.insert(key, 2, before=next(iter(inserted)))
    assigned[key] = 2
    assert inserted.to_yaml().count(b"\n") == assigned.to_yaml().count(b"\n") == 2
    assert sorted(map(repr, inserted.to_dict())) == sorted(
        map(repr, assigned.to_dict())
    )


def test_a_merged_key_of_a_never_equal_text_can_be_inserted():
    """A key the mapping has only through `<<` is still a new local override."""
    doc = yamlrocks.loads("base: &b {x: 1}\nm:\n  <<: *b\n  a: 1\n", option=RT)
    doc["m"].insert(_NeverEqualText("x"), 9, after="a")
    assert doc.to_yaml() == b"base: &b {x: 1}\nm:\n  <<: *b\n  a: 1\n  x: 9\n"


def test_a_duplicated_neighbour_is_its_first_entry():
    """With a key twice, the new key goes next to its first entry, as `list()` has it."""
    doc = yamlrocks.loads("a: 1\nb: 2\na: 3\n", option=RT)
    doc.insert("n", 0, after="a")
    assert doc.to_yaml() == b"a: 1\nn: 0\nb: 2\na: 3\n"


@pytest.mark.parametrize("key", [None, 1, True, 1.5, "", "<<", "- x", "k: v", "# c"])
def test_any_key_can_be_inserted(key):
    """A key of any type an assignment takes is inserted, and reads back as itself."""
    doc = yamlrocks.loads("a: 0\nz: 0\n", option=RT)
    doc.insert(key, "v", before="z")
    data = doc.to_dict()
    assert list(data) == ["a", key, "z"]
    assert (
        yamlrocks.loads(doc.to_yaml(), option=yamlrocks.OPT_ROUND_TRIP).to_dict()
        == data
    )


def test_inserting_through_an_alias_is_refused():
    """A mapping reached through an alias is edited at its anchor, not here."""
    doc = yamlrocks.loads("b: &x {a: 1}\nc: *x\n", option=RT)
    with pytest.raises(ValueError, match="cannot write through the alias"):
        doc["c"].insert("n", 2, after="a")
    doc["b"].insert("n", 2, after="a")
    assert doc.to_dict() == {"b": {"a": 1, "n": 2}, "c": {"a": 1, "n": 2}}


def test_a_keyed_insert_converts_as_an_assignment():
    """A new value is converted, or refused, as `view[k] = x` converts it."""
    values = [None, True, 1.5, "yes", "", [1], {"k": [1, {"n": None}]}, (1, 2)]
    for value in values:
        assigned = yamlrocks.loads("a: 0\n", option=RT)
        inserted = yamlrocks.loads("a: 0\n", option=RT)
        try:
            assigned["n"] = value
        except TypeError:
            with pytest.raises(TypeError):
                inserted.insert("n", value, after="a")
            continue
        inserted.insert("n", value, after="a")
        assert inserted.to_dict() == assigned.to_dict()


# -- How deep a new value may nest ------------------------------------------------


def _nested(depth: int) -> object:
    """A scalar inside `depth` lists."""
    value: object = 0
    for _ in range(depth):
        value = [value]
    return value


@pytest.mark.parametrize(
    ("source", "edit", "deepest"),
    [
        pytest.param(b"- a\n", lambda doc, value: doc.append(value), 998, id="append"),
        pytest.param(
            b"- a\n", lambda doc, value: doc.insert(0, value), 998, id="insert"
        ),
        pytest.param(
            b"a:\n  b:\n    - x\n",
            lambda doc, value: doc["a"]["b"].extend([value]),
            996,
            id="extend-nested",
        ),
        pytest.param(
            b"a: 1\n",
            lambda doc, value: doc.__setitem__("a", value),
            998,
            id="assigned",
        ),
        pytest.param(
            b"a: 1\n",
            lambda doc, value: doc.__setitem__("n", value),
            998,
            id="new-key",
        ),
        pytest.param(
            b"a:\n  b:\n    - x\n",
            lambda doc, value: doc["a"]["b"].__setitem__(0, value),
            996,
            id="assigned-item",
        ),
        pytest.param(
            b"a: 1\n",
            lambda doc, value: doc.insert("n", value, after="a"),
            998,
            id="inserted-key",
        ),
    ],
)
def test_a_new_value_nests_no_deeper_than_reads_back(source, edit, deepest):
    """The deepest value that fits reloads; one level more raises and changes nothing."""
    doc = yamlrocks.loads(source, option=RT)
    edit(doc, _nested(deepest))
    yamlrocks.loads(doc.to_yaml())

    doc = yamlrocks.loads(source, option=RT)
    with pytest.raises(ValueError, match=r"maximum nesting depth \(1000\)"):
        edit(doc, _nested(deepest + 1))
    assert doc.to_yaml() == source


def test_a_merge_key_text_that_equals_nothing_names_the_merge_key():
    """A `<<` text that is never equal still reads as the mapping's merge key."""
    source = "base: &b {x: 1}\nm:\n  <<: *b\n  a: 1\n"
    doc = yamlrocks.loads(source, option=RT)
    with pytest.raises(ValueError, match="has it already"):
        doc["m"].insert(_NeverEqualText("<<"), 9, after="a")
    assert doc.to_yaml() == source.encode()

    doc["m"][_NeverEqualText("<<")] = 9
    assert doc.to_dict() == {"base": {"x": 1}, "m": {"<<": 9, "a": 1}}
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


def test_a_merge_key_text_that_equals_nothing_overrides_a_merged_literal():
    """Where a merge brings in a literal `<<`, a never-equal `<<` overrides it too."""
    source = "base: &b {'<<': literal, x: 1}\nm:\n  <<: *b\n  a: 1\n"
    for edit in (
        lambda m: m.insert(_NeverEqualText("<<"), 9, after="a"),
        lambda m: m.__setitem__(_NeverEqualText("<<"), 9),
    ):
        doc = yamlrocks.loads(source, option=RT)
        edit(doc["m"])
        assert doc["m"].to_dict() == {"<<": 9, "x": 1, "a": 1}
        assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


# -- Value objects assigned into a document ----------------------------------------

_S = yamlrocks.YAMLRocksScalar
_T = yamlrocks.YAMLRocksTag
_Q = yamlrocks.YAMLRocksSequence
_M = yamlrocks.YAMLRocksMapping


@pytest.mark.parametrize(
    ("value", "tag", "style", "data"),
    [
        pytest.param(lambda: _S("x", style="double"), None, "double", "x", id="styled"),
        pytest.param(
            lambda: _S("5", tag="!!str"), "!!str", "single", "5", id="core-tag"
        ),
        pytest.param(lambda: _S("x", tag="!c"), "!c", "single", "x", id="custom-tag"),
        pytest.param(lambda: _T("!c", 5), "!c", "plain", "5", id="tag-object"),
        pytest.param(lambda: _S("5", style="plain"), None, "plain", 5, id="plain-text"),
    ],
)
def test_a_value_object_is_read_back_as_written(value, tag, style, data):
    """An assigned value object keeps its tag and style, and reads as its text."""
    doc = yamlrocks.loads(b"a: 1\n", option=yamlrocks.OPT_ROUND_TRIP)
    doc["a"] = value()

    assert (doc.node["a"].tag, doc.node["a"].style) == (tag, style)
    assert doc["a"] == data
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    "edit",
    [
        pytest.param(lambda doc: doc["a"].append(_T("!t", [1])), id="append"),
        pytest.param(
            lambda doc: doc["a"].insert(0, _S("x", style="literal")), id="insert"
        ),
        pytest.param(
            lambda doc: doc["a"].extend(
                [_S("y", style="double"), _M([("p", 1)], flow=True)]
            ),
            id="extend",
        ),
        pytest.param(
            lambda doc: doc.insert("n", _Q([1], tag="!s"), before="a"),
            id="keyed-insert",
        ),
    ],
)
def test_a_value_object_goes_in_through_every_edit(edit):
    """append, insert, extend and keyed insert take value objects like assignment does."""
    doc = yamlrocks.loads(b"a:\n- 1\n", option=yamlrocks.OPT_ROUND_TRIP)
    edit(doc)
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("value", "error", "message"),
    [
        pytest.param(
            lambda: _M([("x", 1), (_S("x"), 2)]), ValueError, "same key", id="duplicate"
        ),
        pytest.param(
            lambda: {_S("x"): 1, "x": 2},
            ValueError,
            "same key",
            id="duplicate-in-a-dict",
        ),
        pytest.param(
            lambda: _M([(_S("x", style="literal"), 1)]),
            ValueError,
            "mapping key",
            id="literal-key",
        ),
        pytest.param(
            lambda: _M([(_Q([1]), 1)]), ValueError, "mapping key", id="collection-key"
        ),
        pytest.param(
            lambda: _M([([1], "first"), ([1], "second")]),
            ValueError,
            "mapping key",
            id="list-keys",
        ),
        pytest.param(
            lambda: _M([({"k": 1}, 1)]), ValueError, "mapping key", id="dict-key"
        ),
        pytest.param(
            lambda: _M([(_T("!t", [1]), 1)]),
            ValueError,
            "mapping key",
            id="tagged-list-key",
        ),
        pytest.param(
            lambda: {"v": _M([([1], 1)])},
            ValueError,
            "mapping key",
            id="nested-list-key",
        ),
        pytest.param(
            lambda: _M([((1,), 1)]), TypeError, "cannot convert", id="tuple-key"
        ),
        pytest.param(
            lambda: _S("x", comment="c"), ValueError, "comments", id="comment"
        ),
        pytest.param(
            lambda: _T("!t", _T("!u", 1)),
            TypeError,
            "already carries a tag",
            id="nested-tag",
        ),
        pytest.param(
            lambda: _T("!!merge", 1), ValueError, "merge key tag", id="merge-tag"
        ),
        pytest.param(
            lambda: _S("abc", tag="!!int"),
            ValueError,
            "does not read as !!int",
            id="non-conforming",
        ),
    ],
)
def test_a_refused_value_object_leaves_the_document_as_it_was(value, error, message):
    """A value object the document cannot hold as it is raises and changes nothing."""
    source = b"a: 1\nb: 2\n"
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    with pytest.raises(error, match=message):
        doc["a"] = value()
    assert doc.to_yaml() == source


@pytest.mark.parametrize(
    ("value", "message"),
    [
        pytest.param(
            lambda: _S("x", style="literal"),
            "inside a flow collection",
            id="block-scalar",
        ),
        pytest.param(
            lambda: _S("a,b", style="plain"), "flow indicator", id="plain-comma"
        ),
        pytest.param(
            lambda: _Q([1], flow=False), "block collection", id="block-collection"
        ),
    ],
)
def test_a_value_object_that_cannot_be_written_in_flow_is_refused(value, message):
    """Inside a flow collection, a value object has to be writable in flow."""
    source = b"a: [1, 2]\n"
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    with pytest.raises(ValueError, match=message):
        doc["a"][0] = value()
    assert doc.to_yaml() == source


def test_a_value_object_with_a_tag_of_the_load_options_is_refused(tmp_path):
    """A `!secret` value object is refused where the options resolve secrets."""
    doc = yamlrocks.loads(
        b"a: 1\n",
        option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_SECRETS,
        include_dir=tmp_path,
    )
    with pytest.raises(ValueError, match="resolved by the load options"):
        doc["a"] = _T("!secret", "x")


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        pytest.param(
            lambda: _S("5", tag="!!str"),
            b"a: !<tag:yaml.org,2002:str> '5'\n",
            id="scalar",
        ),
        pytest.param(
            lambda: _S("5", tag="tag:yaml.org,2002:str"),
            b"a: !<tag:yaml.org,2002:str> '5'\n",
            id="scalar-uri",
        ),
        pytest.param(
            lambda: _T("!!str", 5), b"a: !<tag:yaml.org,2002:str> 5\n", id="tag-object"
        ),
        pytest.param(
            lambda: _Q([1], tag="tag:yaml.org,2002:seq"),
            b"a: !<tag:yaml.org,2002:seq>\n- 1\n",
            id="sequence-uri",
        ),
        pytest.param(
            lambda: _M([("x", 1)], tag="!!map"),
            b"a: !<tag:yaml.org,2002:map>\n  x: 1\n",
            id="mapping",
        ),
    ],
)
def test_a_core_tag_under_a_redefined_secondary_handle(value, expected):
    """A value object's core tag stays core where `%TAG !!` says otherwise, written verbatim."""
    header = b"%TAG !! tag:other,2000:\n---\n"
    doc = yamlrocks.loads(header + b"a: 1\n", option=yamlrocks.OPT_ROUND_TRIP)
    doc["a"] = value()

    assert doc.to_yaml() == header + expected
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        pytest.param(lambda: _S("5", tag="!!str"), "5", id="core-tag"),
        pytest.param(lambda: _S("5", tag="tag:yaml.org,2002:str"), "5", id="core-uri"),
        pytest.param(lambda: _T("!!str", 5), "5", id="tag-object"),
        pytest.param(lambda: _S("x", tag="!c"), "x", id="custom-tag"),
    ],
)
def test_a_value_object_tag_overrides_the_tag_it_replaces(value, expected):
    """The tag a value object names wins over the one of the value it replaces."""
    doc = yamlrocks.loads(b"a: !!int 1\n", option=yamlrocks.OPT_ROUND_TRIP)
    doc["a"] = value()

    assert doc["a"] == expected
    assert b"!!int" not in doc.to_yaml()
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


def test_a_plain_value_keeps_the_tag_it_replaces():
    """A plain value takes over the tag of the value it replaces, and reads by it."""
    doc = yamlrocks.loads(b"a: !!int 1\n", option=yamlrocks.OPT_ROUND_TRIP)
    doc["a"] = "5"

    assert doc.to_yaml() == b'a: !!int "5"\n'
    assert doc.to_dict() == yamlrocks.loads(doc.to_yaml()) == {"a": 5}


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        pytest.param(
            lambda: _S("2024-01-02", tag="!!str"),
            b"a: !!str 2024-01-02\n",
            id="core-tag",
        ),
        pytest.param(lambda: _S("2024-01-02"), b'a: "2024-01-02"\n', id="untagged"),
    ],
)
def test_a_date_shaped_string_value_object_stays_a_string(value, expected):
    """With timestamps on, a date-shaped string value object still reads as the string."""
    option = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_TIMESTAMPS
    doc = yamlrocks.loads(b"a: 1\n", option=option)
    doc["a"] = value()

    assert doc.to_yaml() == expected
    assert doc["a"] == "2024-01-02"
    assert yamlrocks.loads(doc.to_yaml(), option=yamlrocks.OPT_TIMESTAMPS) == {
        "a": "2024-01-02"
    }
