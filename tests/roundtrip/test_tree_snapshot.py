"""Bulk snapshots for transformations that need values and presentation."""

import pytest

import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP


def test_snapshot_values_and_metadata():
    """The snapshot includes typed leaves, key comments, styles, and tags."""
    doc = yamlrocks.loads(
        b"# header\na: !custom 'yes' # inline\nb: [true, 42, null]\n", option=RT
    )
    tree = doc.to_tree()
    assert isinstance(tree, yamlrocks.YAMLRocksTreeNode)
    assert tree.kind == "mapping"
    (key, value), (_, sequence) = tree.value
    assert value.comment_before == "header"
    assert key.value == "a"
    assert (value.value, value.style, value.tag) == ("yes", "single", "!custom")
    assert "inline" in value.comment
    assert sequence.kind == "sequence"
    assert sequence.style == "flow"
    assert [child.value for child in sequence.value] == [True, 42, None]


def test_snapshot_retains_aliases_and_merge_keys():
    """A host can choose expansion without reverse engineering YAML syntax."""
    tree = yamlrocks.loads(
        b"base: &b {a: 1}\ncopy: *b\nmerged: {<<: *b}\n", option=RT
    ).to_tree()
    (_, base), (_, alias), (_, merged) = tree.value
    assert base.anchor == "b"
    assert (alias.kind, alias.value) == ("alias", "b")
    merge_key, merge_value = merged.value[0]
    assert merge_key.is_merge_key
    assert (merge_value.kind, merge_value.value) == ("alias", "b")
    literal = yamlrocks.loads(b"'<<': 1\n", option=RT).to_tree().value[0][0]
    assert not literal.is_merge_key


def test_snapshot_is_owned_and_immutable():
    """Editing or releasing the document cannot change an existing snapshot."""
    doc = yamlrocks.loads(b"a: 1\n", option=RT)
    tree = doc.to_tree()
    doc["a"] = 2
    del doc
    assert tree.value[0][1].value == 1
    with pytest.raises(AttributeError):
        tree.style = "flow"
    assert isinstance(tree.value, tuple)


def test_empty_and_multiple_documents():
    """No root is None; multiple roots are never silently truncated."""
    assert yamlrocks.loads(b"", option=RT).to_tree() is None
    with pytest.raises(ValueError, match="one document"):
        yamlrocks.loads(b"a: 1\n---\nb: 2\n", option=RT).to_tree()


@pytest.mark.parametrize(
    "option, expected", [(0, "yes"), (yamlrocks.OPT_YAML_1_1, True)]
)
def test_snapshot_uses_document_schema(option, expected):
    """Scalar resolution stays in YAMLRocks and follows the selected schema."""
    tree = yamlrocks.loads(b"yes", option=RT | option).to_tree()
    assert tree.value == expected


_PARITY_SOURCES = [
    b"# head 1\n# head 2\na: 'x'  # inline a\nb: &shared\n  - 1\n  # foot of list\nc: *shared\n",
    b"# top\nfirst: 1\n# above second\nsecond:  # on key\n  nested: true\n  # nested foot\n",
    b"- # dash note\n  # below dash\n  name: one\n  # above two\n  two: 2\n# above item\n- plain\n",
    b"list:\n  # above item\n  - a\n  - {k: v}  # flow\n  - [1, 2]\n  - ~\n  - |\n    literal\n",
    b"base: &b {a: 1}\nmerged:\n  <<: *b\n  # after merge\n  c: 3\n# end of file\n",
]
_CURSOR_ATTRS = (
    "comment",
    "comment_before",
    "comment_after",
    "style",
    "tag",
    "anchor",
    "line",
    "column",
    "offset",
    "end_offset",
    "file",
)


def _assert_matches_cursor(tree, cursor, where):
    """Recursively compare a snapshot node with the cursor at the same position."""
    for attr in _CURSOR_ATTRS:
        assert getattr(tree, attr) == getattr(cursor, attr), f"{where}.{attr}"
    assert tree.range() == cursor.range(), where
    if tree.kind == "mapping":
        for key, value in tree.value:
            child = cursor[key.value]
            _assert_matches_cursor(value, child, f"{where}[{key.value!r}]")
            assert key.range() == child.key.range(), f"key {key.value!r} of {where}"
    elif tree.kind == "sequence":
        for index, item in enumerate(tree.value):
            _assert_matches_cursor(item, cursor[index], f"{where}[{index}]")


@pytest.mark.parametrize("source", _PARITY_SOURCES)
def test_snapshot_matches_cursor_metadata(source):
    """Every position reports the same comments, style, tag, anchor, and place as the live cursor."""
    doc = yamlrocks.loads(source, option=RT)
    _assert_matches_cursor(doc.to_tree(), doc.node, "root")


def test_snapshot_alias_key_to_a_merge_key_is_a_merge_key():
    """An alias key that stands for `<<` reports `is_merge_key`, as `to_dict()` merges it."""
    doc = yamlrocks.loads(b"m: &m <<\nx: &b {a: 1}\ny:\n  *m : *b\n", option=RT)
    (_, _), (_, _), (_, merged) = doc.to_tree().value
    merge_key, _ = merged.value[0]

    assert (merge_key.kind, merge_key.value) == ("alias", "m")
    assert merge_key.is_merge_key
    assert doc.to_dict()["y"] == {"a": 1}


def test_snapshot_alias_that_is_no_merge_key_is_not_one():
    """An alias to a quoted `'<<'`, or one in value position, is no merge key."""
    doc = yamlrocks.loads(b"m: &m '<<'\nv: &v <<\ny:\n  *m : 1\nz: *v\n", option=RT)
    tree = doc.to_tree()
    (_, _), (_, _), (_, quoted), (_, value) = tree.value
    quoted_key, _ = quoted.value[0]

    assert quoted_key.kind == "alias"
    assert not quoted_key.is_merge_key
    assert value.kind == "alias"
    assert not value.is_merge_key
    assert doc.to_dict()["y"] == {"<<": 1}


def test_snapshot_places_every_key():
    """The walk over the tree has a position for keys no cursor steps to."""
    source = "é: 1\na: 1\na: 2\n!secret b: 3\n? [c, {d: 4}]\n: 5\n<<: {e: 6}\n"
    tree = yamlrocks.loads(source, option=RT).to_tree()
    keys = [key for key, _ in tree.value]

    assert [key.range() for key in keys] == [
        (1, 1, 1, 2),
        (2, 1, 2, 2),
        (3, 1, 3, 2),
        (4, 9, 4, 10),
        (5, 3, 5, 14),
        (7, 1, 7, 3),
    ]
    data = source.encode()
    assert [data[key.offset : key.end_offset].decode() for key in keys] == [
        "é",
        "a",
        "a",
        "b",
        "[c, {d: 4}]",
        "<<",
    ]
    (inner_key, _), *_ = keys[4].value[1].value
    assert inner_key.range() == (5, 8, 5, 9)


def test_snapshot_names_the_file_of_a_key_and_of_its_value(tmp_path):
    """With an include, the key is in one file and the value in another."""
    (tmp_path / "main.yaml").write_bytes(b"part: !include part.yaml\n")
    (tmp_path / "part.yaml").write_bytes(b"\nname: x\n")
    doc = yamlrocks.load(
        tmp_path / "main.yaml",
        option=RT | yamlrocks.OPT_INCLUDES,
        include_dir=tmp_path,
    )
    ((key, value),) = doc.to_tree().value

    assert key.file == str(tmp_path / "main.yaml")
    assert key.range() == (1, 1, 1, 5)
    assert value.file == str(tmp_path / "part.yaml")
    assert value.range() == (2, 1, 2, 8)

    cursor = doc.node["part"]
    assert cursor.key.file == key.file
    assert cursor.file == value.file


def test_snapshot_of_a_string_has_no_file():
    """A document that was read from no file names none."""
    assert yamlrocks.loads(b"a: 1\n", option=RT).to_tree().file is None
