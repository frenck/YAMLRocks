"""The cursor on a mapping key, `node.key`: where the key is, and renaming it."""

from typing import Any

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP


def cursor_at(doc: Any, path: tuple[Any, ...]) -> Any:
    """The cursor at `path` of `doc`."""
    node = doc.node
    for step in path:
        node = node[step]
    return node


@pytest.mark.parametrize(
    ("source", "path", "text", "range_"),
    [
        pytest.param("é: 1\nkey: v\n", ("key",), "key", (2, 1, 2, 4), id="plain"),
        pytest.param("'a b' : v\n", ("a b",), "'a b'", (1, 1, 1, 6), id="quoted"),
        pytest.param("!secret k: v\n", ("k",), "k", (1, 9, 1, 10), id="tagged"),
        pytest.param("&x !t k: v\n", ("k",), "k", (1, 7, 1, 8), id="properties"),
        pytest.param("a: 1\na: 2\n", ("a",), "a", (2, 1, 2, 2), id="last-duplicate"),
        pytest.param("a: &x q\n*x : 2\n", ("q",), "*x", (2, 1, 2, 3), id="alias"),
        pytest.param(
            "a: &x {q: 1}\nb: *x\n", ("b", "q"), "q", (1, 8, 1, 9), id="behind-an-alias"
        ),
        pytest.param(
            "a: &x {q: 1}\nb: {<<: *x}\n", ("b", "q"), "q", (1, 8, 1, 9), id="merged-in"
        ),
        pytest.param(
            "a: &x {q: 1}\nb: {<<: *x}\n", ("b", "<<"), "<<", (2, 5, 2, 7), id="merge"
        ),
        pytest.param("? k\n: v\n", ("k",), "k", (1, 3, 1, 4), id="explicit"),
        pytest.param(
            "? [a, b]\n: v\n", (("a", "b"),), "[a, b]", (1, 3, 1, 9), id="collection"
        ),
        pytest.param("{a: 1, b}\n", ("b",), "b", (1, 8, 1, 9), id="without-a-value"),
        pytest.param("[a: 1]\n", (0, "a"), "a", (1, 2, 1, 3), id="flow-pair"),
        pytest.param("5: x\n", (5,), "5", (1, 1, 1, 2), id="number"),
        pytest.param(": v\n", (None,), "", (1, 1, 1, 1), id="empty"),
    ],
)
def test_a_key_has_a_place_of_its_own(
    source: str, path: tuple[Any, ...], text: str, range_: tuple[int, int, int, int]
) -> None:
    """The key's range and offsets cover the key as written, its tag and anchor left out."""
    key = cursor_at(yamlrocks.loads(source, option=RT), path).key

    assert key.range() == range_
    assert (key.line, key.column) == range_[:2]
    assert source.encode()[key.offset : key.end_offset].decode() == text


def test_a_key_reports_its_own_metadata() -> None:
    """Tag, anchor, style and value are those of the key, not of its value."""
    doc = yamlrocks.loads(b"&k !t 'name': &v \"x\"\n", option=RT)
    key = doc.node["name"].key

    assert (key.value, key.tag, key.anchor, key.style) == ("name", "!t", "k", "single")
    assert doc.node["name"].anchor == "v"


def test_what_is_no_mapping_value_has_no_key() -> None:
    """The root, a sequence item and a key have no key."""
    doc = yamlrocks.loads(b"a: [1]\n", option=RT)

    assert doc.node.key is None
    assert doc.node["a"][0].key is None
    assert doc.node["a"].key.key is None
    assert doc["a"].node.key.value == "a"


def test_the_key_of_a_stale_cursor_raises() -> None:
    """A cursor on a deleted entry has no key to give."""
    doc = yamlrocks.loads(b"a: 1\nb: 2\n", option=RT)
    node = doc.node["a"]
    del doc["a"]

    with pytest.raises(KeyError, match="stale node"):
        _ = node.key


@pytest.mark.parametrize(
    ("source", "path", "new", "expected"),
    [
        pytest.param(
            "# top\na:   1  # x\nb: 2\n", ("a",), "c", "# top\nc:   1  # x\nb: 2\n"
        ),
        pytest.param("a:\n  - 1\n", ("a",), "b", "b:\n  - 1\n"),
        pytest.param("a: 1\n", ("a",), "b: c", '"b: c": 1\n'),
        pytest.param("'a': 1\n", ("a",), "b", "'b': 1\n"),
        pytest.param("'a': 1\n", ("a",), 5, "5: 1\n"),
        pytest.param('{"a":1,"b":2}', ("a",), "c", '{"c":1,"b":2}'),
        pytest.param("? |\n  a\n: 1\n", ("a\n",), "b", "b: 1\n"),
        pytest.param("? >\n  a\n: 1\n", ("a\n",), "b\nc", '"b\\nc": 1\n'),
        pytest.param("a: 1\na: 2\n", ("a",), "b", "a: 1\nb: 2\n"),
    ],
)
def test_setting_the_value_of_a_key_renames_it(
    source: str, path: tuple[Any, ...], new: Any, expected: str
) -> None:
    """A rename keeps the place, the value, the comments and the quotes."""
    doc = yamlrocks.loads(source, option=RT)

    cursor_at(doc, path).key.value = new

    assert reemit.emit_both_ways(doc) == expected.encode()
    assert yamlrocks.loads(expected) == doc.to_dict()


def test_renaming_an_alias_key_replaces_only_the_alias() -> None:
    """A new name in the place of `*x` leaves the anchored value alone."""
    doc = yamlrocks.loads(b"a: &x q\n*x : 2\n", option=RT)

    doc.node["q"].key.value = "c"

    assert doc.to_yaml() == b"a: &x q\nc : 2\n"


@pytest.mark.parametrize(
    ("source", "path", "new", "option"),
    [
        pytest.param("a: 1\nb: 2\n", ("a",), "b", 0, id="string"),
        pytest.param("1: a\n2: b\n", (2,), 1.0, 0, id="equal-number"),
        pytest.param("!!str 1: a\n!!str 2: b\n", ("2",), 1, 0, id="under-its-tag"),
        pytest.param("a: &x q\n*x : 2\n", ("a",), "q", 0, id="alias-key"),
        pytest.param("? [a]\n: 1\nb: 2\n", ("b",), ["a"], 0, id="collection"),
        pytest.param("yes: 1\nb: 2\n", ("b",), True, yamlrocks.OPT_YAML_1_1, id="1.1"),
        pytest.param("x: &x {}\n<<: *x\nb: 2\n", ("b",), "<<", 0, id="merge-key"),
    ],
)
def test_a_key_the_mapping_has_is_refused(
    source: str, path: tuple[Any, ...], new: Any, option: int
) -> None:
    """A rename never writes a key twice, and leaves the document as it was."""
    doc = yamlrocks.loads(source, option=RT | option)

    with pytest.raises(ValueError, match="the mapping has that key already"):
        cursor_at(doc, path).key.value = new
    assert doc.to_yaml() == source.encode()


def test_a_key_the_file_of_the_mapping_has_is_refused(tmp_path: Any) -> None:
    """A key that is another one here but the same one in its own file is refused too."""
    (tmp_path / "part.yaml").write_bytes(b"%YAML 1.1\n---\nyes: 1\nb: 2\n")
    doc = yamlrocks.loads(
        b"part: !include part.yaml\n",
        option=RT | yamlrocks.OPT_INCLUDES,
        include_dir=tmp_path,
    )

    with pytest.raises(ValueError, match="the mapping has that key already"):
        doc.node["part"]["b"].key.value = True


def test_a_key_only_a_merge_brings_in_is_free() -> None:
    """Renaming to a merged key overrides it, as assigning it does."""
    doc = yamlrocks.loads(b"a: &x {q: 1}\nb: {<<: *x, r: 2}\n", option=RT)

    doc.node["b"]["r"].key.value = "q"

    assert doc.to_yaml() == b"a: &x {q: 1}\nb: {<<: *x, q: 2}\n"
    assert doc["b"]["q"] == 2


@pytest.mark.parametrize("source", [b"a: 1\n", b"a: 1\na: 2\n", b"a: 1\n'a': 2\n"])
def test_the_key_it_already_is_changes_nothing(source: bytes) -> None:
    """Setting a key to itself keeps the document as it is, also for a repeated key."""
    doc = yamlrocks.loads(source, option=RT)

    doc.node["a"].key.value = "a"

    assert doc.to_yaml() == source


def test_a_merged_in_key_refuses_a_rename() -> None:
    """The key of an entry a merge brings in is written elsewhere, so it is read only."""
    doc = yamlrocks.loads(b"a: &x {q: 1}\nb: {<<: *x}\n", option=RT)

    with pytest.raises(ValueError, match="a merge key"):
        doc.node["b"]["q"].key.value = "z"


def test_a_rename_leaves_older_handles_stale() -> None:
    """A cursor taken under the old name does not follow the rename."""
    doc = yamlrocks.loads(b"a: {b: 1}\n", option=RT)
    node = doc.node["a"]

    node.key.value = "c"

    with pytest.raises(KeyError, match="stale node"):
        _ = node.value
    assert doc.node["c"]["b"].value == 1


def test_a_key_becomes_an_alias_only_when_it_stays_unique() -> None:
    """`make_alias` on a key is held to the same rule as a rename."""
    source = b"a: &x q\nq: 1\nr: 2\n"
    doc = yamlrocks.loads(source, option=RT)
    with pytest.raises(ValueError, match="has the key it stands for already"):
        doc.node["r"].key.make_alias("x")
    assert doc.to_yaml() == source

    del doc["q"]
    doc.node["r"].key.make_alias("x")
    assert doc.to_yaml() == b"a: &x q\n*x : 2\n"


def test_a_key_becomes_no_alias_that_repeats_a_key_in_its_own_file(
    tmp_path: Any,
) -> None:
    """`make_alias` compares the keys as the file they are in reads them too."""
    (tmp_path / "part.yaml").write_bytes(b"%YAML 1.1\n---\na: &x yes\ntrue: 1\nb: 2\n")
    doc = yamlrocks.loads(
        b"part: !include part.yaml\n",
        option=RT | yamlrocks.OPT_INCLUDES,
        include_dir=tmp_path,
    )

    with pytest.raises(ValueError, match="has the key it stands for already"):
        doc.node["part"]["b"].key.make_alias("x")
    assert doc["part"]["b"] == 2


def test_replacing_a_key_with_an_anchor_in_use_inside_is_refused() -> None:
    """The alias would lose its anchor, so the document stays as it was."""
    source = b"? [&x a]\n: 1\nuse: *x\n"
    doc = yamlrocks.loads(source, option=RT)

    with pytest.raises(ValueError, match="would remove anchor '&x'"):
        doc.node[("a",)].key.value = "b"
    assert doc.to_yaml() == source


def test_replacing_a_key_with_an_unused_anchor_inside() -> None:
    """An anchor nothing refers to goes with the key it is in."""
    doc = yamlrocks.loads(b"? [&x a]\n: 1\n", option=RT)

    doc.node[("a",)].key.value = "b"

    assert yamlrocks.loads(doc.to_yaml()) == {"b": 1}
    assert yamlrocks.loads(reemit.emit_from_tree(doc)) == {"b": 1}


@pytest.mark.parametrize(
    ("source", "path", "new"),
    [
        pytest.param("? [a]\n: 1\n? [b]\n: 2\n", (0,), "b", id="item"),
        pytest.param("? {k: a}\n: 1\n? {k: b}\n: 2\n", ("k",), "b", id="value"),
        pytest.param("? [[a]]\n: 1\n? [[b]]\n: 2\n", (0, 0), "b", id="nested"),
        pytest.param("x: &x b\n? [a]\n: 1\n? [*x]\n: 2\n", (0,), "b", id="alias"),
    ],
)
def test_an_edit_inside_a_key_does_not_repeat_another_key(
    source: str, path: tuple[Any, ...], new: str
) -> None:
    """A collection key is another key after an edit inside it, so that is checked too."""
    doc = yamlrocks.loads(source, option=RT)
    keys = [key for key in doc if isinstance(key, tuple)]
    node = doc.node[keys[0]].key
    for step in path:
        node = node[step]

    with pytest.raises(ValueError, match="would become one the mapping has already"):
        node.value = new
    assert doc.to_yaml() == source.encode()

    node.value = "c"
    assert len(yamlrocks.loads(doc.to_yaml())) == len(doc.keys())


def test_a_key_inside_a_key_does_not_repeat_another_key() -> None:
    """Renaming a key of a mapping used as a key changes that one as well."""
    source = b"? {a: 1}\n: 1\n? {b: 1}\n: 2\n"
    doc = yamlrocks.loads(source, option=RT)
    first, _ = doc.keys()

    with pytest.raises(ValueError, match="would become one the mapping has already"):
        doc.node[first].key["a"].key.value = "b"
    assert doc.to_yaml() == source

    doc.node[first].key["a"].key.value = "c"
    assert doc.to_yaml() == b"? {c: 1}\n: 1\n? {b: 1}\n: 2\n"


def test_an_alias_inside_a_key_does_not_repeat_another_key() -> None:
    """`make_alias` inside a collection key is checked like a new value."""
    source = b"x: &x b\n? [a]\n: 1\n? [b]\n: 2\n"
    doc = yamlrocks.loads(source, option=RT)

    with pytest.raises(ValueError, match="would become one the mapping has already"):
        doc.node[("a",)].key[0].make_alias("x")
    assert doc.to_yaml() == source


def test_aliases_of_one_nan_inside_keys_are_the_same_key() -> None:
    """Two aliases of one `.nan` read as the same object, so `to_dict()` keeps one key."""
    source = b"x: &x .nan\n? [a]\n: 1\n? [*x]\n: 2\n"
    doc = yamlrocks.loads(source, option=RT)

    with pytest.raises(ValueError, match="would become one the mapping has already"):
        doc.node[("a",)].key[0].make_alias("x")
    assert doc.to_yaml() == source


# -- Anchors on and in a collection key ---------------------------------------


def test_an_anchor_set_on_a_collection_key_can_be_aliased() -> None:
    """`make_alias` finds an anchor on a collection key, and one inside it."""
    doc = yamlrocks.loads(b"? [a]\n: 1\nuse: 2\nitem: 3\n", option=RT)
    key = doc.node[("a",)].key
    key.anchor = "whole"
    key[0].anchor = "part"

    doc.node["use"].make_alias("whole")
    doc.node["item"].make_alias("part")

    assert doc.to_yaml() == b"? &whole [&part a]\n: 1\nuse: *whole\nitem: *part\n"
    assert doc.to_dict() == {("a",): 1, "use": ["a"], "item": "a"}


@pytest.mark.parametrize("inside", [False, True], ids=["on", "inside"])
def test_an_anchor_name_of_a_collection_key_is_taken(inside: bool) -> None:
    """A second node can't get the anchor name a collection key uses."""
    doc = yamlrocks.loads(b"? [a]\n: 1\nb: 2\n", option=RT)
    key = doc.node[("a",)].key
    (key[0] if inside else key).anchor = "x"

    with pytest.raises(ValueError, match="already used"):
        doc.node["b"].anchor = "x"


def test_a_target_in_a_collection_key_is_found() -> None:
    """`target` leads to a definition that is a collection key, or in one."""
    source = b"? &x [&y a, *y]\n: 1\nwhole: *x\npart: *y\n"
    doc = yamlrocks.loads(source, option=RT)

    whole, part = doc.node["whole"].target, doc.node["part"].target
    inner = doc.node[("a", "a")].key[1].target
    assert whole is not None
    assert part is not None
    assert inner is not None
    assert (whole.anchor, whole.value) == ("x", ["a", "a"])
    assert (part.anchor, part.offset) == ("y", source.index(b"a"))
    assert inner.offset == part.offset


def test_a_large_key_is_checked_with_a_budget_for_each_read() -> None:
    """A key `to_dict()` reads can be edited, though the check reads it more than once."""
    aliases = ", ".join(["*b"] * 6000)
    source = f"b: &b [{', '.join('a' * 1000)}]\n? [q, {aliases}]\n: 1\n? [z]\n: 2\n"
    doc = yamlrocks.loads(source.encode(), option=RT)
    key = next(key for key in doc.to_dict() if key[0] == "q")

    doc.node[key].key[0].value = "r"
    assert doc.to_yaml() == source.replace("[q", "[r").encode()


# -- Keys that read the edited node through an alias --------------------------


def rename(*path: Any) -> Any:
    """An edit renaming the key at `path` to `b`."""

    def change(doc: yamlrocks.YAMLRocksDocument) -> None:
        node_at(doc, path).key.value = "b"

    return change


def set_value(*path: Any) -> Any:
    """An edit setting the value at `path` to `b`."""

    def change(doc: yamlrocks.YAMLRocksDocument) -> None:
        node_at(doc, path).value = "b"

    return change


def make_alias(*path: Any) -> Any:
    """An edit making the node at `path` an alias of `z`."""

    def change(doc: yamlrocks.YAMLRocksDocument) -> None:
        node_at(doc, path).make_alias("z")

    return change


def node_at(
    doc: yamlrocks.YAMLRocksDocument, path: tuple[Any, ...]
) -> yamlrocks.YAMLRocksNode:
    """The cursor at `path`."""
    node = doc.node
    for step in path:
        node = node[step]
    return node


@pytest.mark.parametrize(
    ("source", "change"),
    [
        pytest.param("&x a: 1\nn: {*x : 2, b: 3}\n", rename("a"), id="rename"),
        pytest.param("a: &x a\nn: {*x : 2, b: 3}\n", set_value("a"), id="value"),
        pytest.param("a: &x a\nn: {[*x]: 2, [b]: 3}\n", set_value("a"), id="in_a_key"),
        pytest.param("a: &x [a]\nn: {*x : 2, [b]: 3}\n", set_value("a", 0), id="part"),
        pytest.param(
            "q: &q a\na: &x [*q]\nn: {*x : 2, [b]: 3}\n", set_value("q"), id="chain"
        ),
        pytest.param(
            "z: &z b\na: &x [a]\nn: {*x : 2, [b]: 3}\n",
            make_alias("a", 0),
            id="make_alias",
        ),
        pytest.param(
            "a: &x a\nn: {[*x, *x]: 2, [*x, b]: 3}\n", set_value("a"), id="two_keys"
        ),
    ],
)
def test_a_key_elsewhere_that_reads_the_node_does_not_repeat_another_key(
    source: str, change: Any
) -> None:
    """An alias key follows its anchor, so an edit there is checked as well."""
    doc = yamlrocks.loads(source, option=RT)

    with pytest.raises(ValueError, match="would become one the mapping has already"):
        change(doc)
    assert doc.to_yaml() == source.encode()

    # With another name for the other entry, the same edit is fine.
    source = (
        source.replace("b: 3", "c: 3").replace("[b]", "[c]").replace("b]: 3", "c]: 3")
    )
    doc = yamlrocks.loads(source, option=RT)
    change(doc)
    assert len(yamlrocks.loads(doc.to_yaml())["n"]) == 2


def test_an_edit_of_an_anchored_node_ignores_keys_repeated_already() -> None:
    """A repeated key in the file that the edit has nothing to do with is left alone."""
    source = b"a: &x a\nn: {*x : 2, c: 3, c: 4}\n"
    doc = yamlrocks.loads(source, option=RT)

    doc.node["a"].value = "b"
    assert doc.to_yaml() == b"a: &x b\nn: {*x : 2, c: 3, c: 4}\n"


@pytest.mark.parametrize("new", ["b", float("nan")], ids=["text", "nan"])
@pytest.mark.parametrize("key", ["*x ", "[*x]"], ids=["alias", "in_a_key"])
def test_keys_that_were_the_same_already_do_not_refuse_an_edit(
    key: str, new: str | float
) -> None:
    """Two keys that read the node and were the same before the edit still are after it."""
    source = f"x: &x a\nn:\n  ? {key}\n  : 1\n  ? {key}\n  : 2\n"
    doc = yamlrocks.loads(source.encode(), option=RT)

    doc.node["x"].value = new
    assert len(doc.to_dict()["n"]) == 1


def test_an_alias_made_again_in_a_repeated_key_is_no_change() -> None:
    """`make_alias` with the alias the node is already makes no new repeated key."""
    doc = yamlrocks.loads(b"x: &x a\n? [*x]\n: 1\n? [*x]\n: 2\n", option=RT)
    item = doc.node[("a",)].key[0]
    doc.node["x"].value = float("nan")
    before = doc.to_yaml()

    item.make_alias("x")
    assert doc.to_yaml() == before


@pytest.mark.parametrize(
    ("source", "key", "expected"),
    [
        (b"&x a: 1\n", "a", b"&x a: *x\n"),
        (b"? &x [a]\n: 1\n", ("a",), b"? &x [a]\n: *x\n"),
        (b"? [&x a]\n: 1\n", ("a",), b"? [&x a]\n: *x\n"),
    ],
    ids=["scalar", "collection", "inside"],
)
def test_a_value_can_be_an_alias_of_its_own_key(
    source: bytes, key: Any, expected: bytes
) -> None:
    """A key comes before its value, so an anchor there is defined in time."""
    doc = yamlrocks.loads(source, option=RT)
    doc.node[key].make_alias("x")
    assert doc.to_yaml() == expected
    assert doc.to_dict() == yamlrocks.loads(expected)


def test_a_key_can_not_be_an_alias_of_its_own_value() -> None:
    """The value comes after the key, so an anchor there is too late."""
    source = b"a: &x 1\n"
    doc = yamlrocks.loads(source, option=RT)
    with pytest.raises(ValueError, match="must be defined before"):
        doc.node["a"].key.make_alias("x")
    assert doc.to_yaml() == source


def test_an_alias_key_made_again_is_no_change() -> None:
    """A repeated alias key can be made the alias it is already."""
    source = b"x: &x a\n*x : 1\n*x : 2\n"
    doc = yamlrocks.loads(source, option=RT)

    doc.node["a"].key.make_alias("x")
    assert doc.to_yaml() == source


def test_a_key_can_be_renamed_to_a_second_nan() -> None:
    """Two separate `.nan` keys are two keys in Python, so neither value is lost."""
    doc = yamlrocks.loads(b".nan: 1\nb: 2\n", option=RT)

    doc.node["b"].key.value = float("nan")
    assert doc.to_yaml() == b".nan: 1\n.nan: 2\n"
    assert list(doc.to_dict().values()) == [1, 2]


@pytest.mark.parametrize(
    "value",
    ["!include part.yaml", "[{k: !include part.yaml}]", "!secret token"],
    ids=["include", "inside", "secret"],
)
@pytest.mark.parametrize("inside", [False, True], ids=["key", "in_a_key"])
def test_a_key_is_no_alias_of_a_directive(
    tmp_path: Any, value: str, inside: bool
) -> None:
    """A directive can't be used in a key, so an alias of one is refused there."""
    (tmp_path / "part.yaml").write_bytes(b"a: 1\n")
    (tmp_path / "secrets.yaml").write_bytes(b"token: s3cret\n")
    source = f"part: &x {value}\n? [q]\n: 1\n".encode()
    options = RT | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS
    doc = yamlrocks.loads(source, option=options, include_dir=tmp_path)
    key = doc.node[("q",)].key

    with pytest.raises(ValueError, match="cannot be used in a mapping key"):
        (key[0] if inside else key).make_alias("x")
    assert doc.to_yaml() == source


@pytest.mark.parametrize(
    "value", ["!include part.yaml", "!secret token"], ids=["include", "secret"]
)
def test_a_directive_is_not_copied_into_a_key(tmp_path: Any, value: str) -> None:
    """A node written as a directive can't be assigned inside a key either."""
    (tmp_path / "part.yaml").write_bytes(b"a: 1\n")
    (tmp_path / "secrets.yaml").write_bytes(b"token: s3cret\n")
    source = f"part: {value}\n? [q]\n: 1\n".encode()
    options = RT | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS
    doc = yamlrocks.loads(source, option=options, include_dir=tmp_path)

    with pytest.raises(ValueError, match="cannot be used in a mapping key"):
        doc.node[("q",)].key[0].value = doc.node["part"]
    assert doc.to_yaml() == source


@pytest.mark.parametrize(
    ("source", "path", "copied"),
    [
        pytest.param(
            "x: &x !secret token\nfrom: *x\n? [q]\n: 1\n", None, "from", id="alias"
        ),
        pytest.param(
            "from: !secret token\nbase: &b [a]\n? *b\n: 1\n",
            "base",
            "from",
            id="anchor",
        ),
    ],
)
def test_a_directive_does_not_reach_a_key_through_an_alias(
    tmp_path: Any, source: str, path: str | None, copied: str
) -> None:
    """What an alias stands for counts as well, on either side of the edit."""
    (tmp_path / "secrets.yaml").write_bytes(b"token: s3cret\n")
    options = RT | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS
    doc = yamlrocks.loads(source.encode(), option=options, include_dir=tmp_path)
    container = doc.node[("q",)].key if path is None else doc.node[path]

    with pytest.raises(ValueError, match="cannot be used in a mapping key"):
        container[0].value = doc.node[copied]
    assert doc.to_yaml() == source.encode()


def test_a_merge_key_does_not_become_a_repeated_key() -> None:
    """A merge key is no key named `<<`, so turning it into one is a new repeat."""
    source = b'k: &x <<\nn: {*x : {a: 1}, "<<": 2}\n'
    doc = yamlrocks.loads(source, option=RT)

    with pytest.raises(ValueError, match="would become one the mapping has already"):
        doc.node["k"].value = "<<"
    assert doc.to_yaml() == source


def test_a_repeated_collection_key_can_be_set_to_itself() -> None:
    """Setting a collection key to what it is makes no new repeated key."""
    source = b"? [a]\n: 1\n? [a]\n: 2\n? [b]\n: 3\n"
    doc = yamlrocks.loads(source, option=RT)

    doc.node[("a",)].key.value = ["a"]
    assert yamlrocks.loads(doc.to_yaml()) == {("a",): 2, ("b",): 3}

    with pytest.raises(ValueError, match="cannot rename this key"):
        doc.node[("a",)].key.value = ["b"]
    assert yamlrocks.loads(doc.to_yaml()) == {("a",): 2, ("b",): 3}


def test_a_literal_merge_key_does_not_replace_what_did_not_merge() -> None:
    """A value a merge key can't merge is kept under `<<`, so that key is taken."""
    source = b"x: &x a\nn: {*x : 1, <<: 2}\n"
    doc = yamlrocks.loads(source, option=RT)

    with pytest.raises(ValueError, match="would become one the mapping has already"):
        doc.node["x"].value = "<<"
    assert doc.to_yaml() == source


@pytest.mark.parametrize(
    ("value", "merged"),
    [
        ("{b: 2}", {"b": 2}),
        ("[{b: 2}, {c: 3}]", {"b": 2, "c": 3}),
        ("null", {}),
        ("", {}),
        ("[~, {b: 2}]", {"b": 2}),
        ("[]", {}),
    ],
)
def test_a_literal_merge_key_next_to_a_merge_is_allowed(
    value: str, merged: dict[str, int]
) -> None:
    """A merge key that leaves nothing under `<<` leaves that key free."""
    source = f"x: &x a\nn:\n  *x : 1\n  <<: {value}\n"
    doc = yamlrocks.loads(source.encode(), option=RT)

    doc.node["x"].value = "<<"
    assert doc.to_dict()["n"] == {"<<": 1, **merged}


@pytest.mark.parametrize(
    "change",
    [
        pytest.param(lambda key: setattr(key, "value", "two"), id="value"),
        pytest.param(lambda key: setattr(key, "anchor", "x"), id="anchor"),
        pytest.param(lambda key: setattr(key, "comment", "note"), id="comment"),
        pytest.param(lambda key: setattr(key, "comment_before", "note"), id="before"),
        pytest.param(lambda key: setattr(key, "comment_after", "note"), id="after"),
        pytest.param(lambda key: key.make_alias("x"), id="alias"),
    ],
)
def test_a_key_that_is_a_file_name_is_not_changed(tmp_path: Any, change: Any) -> None:
    """`!include_dir_named` has no key to write to, so `save()` would lose the change."""
    (tmp_path / "d").mkdir()
    (tmp_path / "d" / "one.yaml").write_bytes(b"k: 1\n")
    doc = yamlrocks.loads(
        b"a: !include_dir_named d\n",
        option=RT | yamlrocks.OPT_INCLUDES,
        include_dir=tmp_path,
    )

    with pytest.raises(ValueError, match="it is the name of a file"):
        change(doc.node["a"]["one"].key)
    assert list(doc.to_dict()["a"]) == ["one"]

    # The keys in the file are its own.
    doc.node["a"]["one"]["k"].key.value = "new"
    assert doc.to_dict() == {"a": {"one": {"new": 1}}}
