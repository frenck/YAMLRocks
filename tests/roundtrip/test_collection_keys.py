"""Entries of a round-trip document keyed by a collection (``? [a, b]``).

``to_dict()`` keys such an entry by a tuple, and that tuple addresses it on
the document, its views and its cursors. The tuple finds an entry, it never
makes one: it does not say whether the key is a sequence or a mapping.
"""

from __future__ import annotations

import collections
import datetime
import pathlib
import subprocess
import sys
import textwrap
from collections.abc import Callable
from typing import Any

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP


def load(text: str, option: int = 0) -> yamlrocks.YAMLRocksDocument:
    """Load `text` as a round-trip document."""
    return yamlrocks.loads(text, option=RT | option)


def plain(value: Any) -> Any:
    """A view as plain data, and any other value as it is."""
    if isinstance(value, yamlrocks.YAMLRocksDocumentView):
        return value.to_dict()
    return value


def assert_reads_back(doc: yamlrocks.YAMLRocksDocument) -> None:
    """The document as written loads, and holds the data the document has."""
    assert yamlrocks.loads(doc.to_yaml()) == doc.to_dict()


# -- Reading ------------------------------------------------------------------

KEYS = {
    "block_key": ("? [a, b]\n: 1\n", ("a", "b")),
    "implicit_flow_key": ("[a, b]: 1\n", ("a", "b")),
    "in_a_flow_mapping": ("{[a, b]: 1}\n", ("a", "b")),
    "block_sequence": ("?\n  - a\n  - b\n: 1\n", ("a", "b")),
    "mapping": ("? {a: 1}\n: 1\n", (("a", 1),)),
    "nested": ("? [a, {b: [c]}]\n: 1\n", ("a", (("b", ("c",)),))),
    "empty_sequence": ("? []\n: 1\n", ()),
    "empty_mapping": ("? {}\n: 1\n", ()),
    "commented": ("# above\n? [a] # key\n: 1 # value\n", ("a",)),
    "anchored": ("? &k [a]\n: 1\n", ("a",)),
    "tagged": ("? !t [a]\n: 1\n", ("a",)),
    "tagged_merge": ("? !!merge [a]\n: 1\n", ("a",)),
    "numbers_fold": ("? [1.0, yes]\n: 1\n", (1, "yes")),
    "alias_inside": ("x: &x a\n? [*x]\n: 1\n", ("a",)),
    "alias_key": ("x: &x [a]\n*x : 1\n", ("a",)),
    "alias_of_a_key": ("? &x [a]\n: 0\n*x : 1\n", ("a",)),
}


@pytest.mark.parametrize(("source", "key"), KEYS.values(), ids=KEYS.keys())
def test_a_tuple_reads_the_entry_it_equals(source: str, key: tuple[Any, ...]) -> None:
    """`[]`, `get()`, `in` and the cursor find the entry `to_dict()` keys by the tuple."""
    doc = load(source)

    assert doc.to_dict()[key] == 1
    assert doc[key] == 1
    assert doc.get(key, "default") == 1
    assert key in doc
    assert key in doc.node
    assert doc.node[key].value == 1
    assert doc.to_yaml() == source.encode()


@pytest.mark.parametrize(("source", "key"), KEYS.values(), ids=KEYS.keys())
def test_a_tuple_replaces_the_value_and_keeps_the_key(
    source: str, key: tuple[Any, ...]
) -> None:
    """Assigning by the tuple changes the value alone: no entry is added, no key rewritten."""
    doc = load(source)
    keys = doc.keys()

    doc[key] = {"new": [1, "2"]}

    assert doc.keys() == keys
    assert plain(doc[key]) == {"new": [1, "2"]}
    assert_reads_back(doc)


@pytest.mark.parametrize(("source", "key"), KEYS.values(), ids=KEYS.keys())
def test_a_tuple_deletes_the_entry(source: str, key: tuple[Any, ...]) -> None:
    """`del` by the tuple removes the entry, and the rest still loads."""
    doc = load("first: 1\n" + source if not source.startswith("{") else source)

    del doc[key]

    assert key not in doc
    assert_reads_back(doc)


def test_a_tuple_key_the_mapping_does_not_have_is_missing() -> None:
    """A tuple no key equals reads and deletes like any missing key."""
    doc = load("? [a]\n: 1\na: 2\n")

    with pytest.raises(KeyError):
        doc[("b",)]
    with pytest.raises(KeyError) as missing:
        del doc[("b",)]
    assert missing.value.args == (("b",),)
    assert doc.get(("b",)) is None
    assert ("b",) not in doc


def test_only_a_tuple_finds_a_collection_key() -> None:
    """A list or a mapping is no key, and an object that equals anything sees only scalars."""

    class EqualsAnything:
        compared: list[Any] = []  # noqa: RUF012

        def __eq__(self, other: object) -> bool:
            self.compared.append(other)
            return False

        __hash__ = None  # type: ignore[assignment]

    doc = load("a: 1\n? [a]\n: 2\nb: 3\n")

    assert ["a"] not in doc
    assert EqualsAnything() not in doc
    assert EqualsAnything.compared == ["b", "a"]


def test_a_tuple_with_an_unhashable_element_is_missing() -> None:
    """Keys are compared, never hashed, so a list in a tuple only makes it unequal."""
    doc = load("? [[a]]\n: 1\n")

    assert (["a"],) not in doc
    assert doc.get((["a"],), "default") == "default"
    assert doc[(("a",),)] == 1


def test_a_namedtuple_finds_the_entry_it_equals() -> None:
    """A tuple subclass that equals the key is as good as the plain tuple."""
    point = collections.namedtuple("point", "x y")
    doc = load("? [1, 2]\n: here\n")

    assert doc[point(1, 2)] == "here"
    with pytest.raises(TypeError, match="can't be added this way"):
        doc[point(3, 4)] = "there"


def test_a_tuple_subclass_can_equal_a_scalar_key_too() -> None:
    """A tuple subclass with its own `__eq__` is compared with every key, the last first."""

    class Named(tuple):
        def __eq__(self, other: object) -> bool:
            return other == "a" or tuple.__eq__(self, other)

        __hash__ = tuple.__hash__

    assert load("a: 1\n? [x]\n: 2\n")[Named(("x",))] == 2
    assert load("? [x]\n: 2\na: 1\n")[Named(("x",))] == 1


def test_a_collection_key_reads_by_the_schema_and_timestamps() -> None:
    """The parts of the key are the values `to_dict()` gives them under the load's options."""
    doc = load("? [yes, 0o7]\n: 1\n", yamlrocks.OPT_YAML_1_1)
    assert doc[(True, "0o7")] == 1
    assert ("yes", "0o7") not in doc

    doc = load("? [2024-01-02]\n: 1\n", yamlrocks.OPT_TIMESTAMPS)
    assert doc[(datetime.date(2024, 1, 2),)] == 1
    assert ("2024-01-02",) not in doc


def test_items_gives_a_live_view_under_a_collection_key() -> None:
    """`items()` and `values()` give the view `[]` gives, so a change through it is kept."""
    doc = load("? [a]\n: {x: 1}\n? [b]\n: [1]\n")

    dict(doc.items())[("a",)]["x"] = 2
    doc.values()[1][0] = 3

    assert reemit.emit_both_ways(doc) == b"? [a]\n: {x: 2}\n? [b]\n: [3]\n"


def test_a_document_of_a_stream_is_addressed_the_same() -> None:
    """A view of one document of a stream finds and edits its own collection keys."""
    doc = load("? [a]\n: 1\n---\n? [a]\n: {x: 2}\n")

    doc[1][("a",)]["x"] = 3

    assert reemit.emit_both_ways(doc) == b"? [a]\n: 1\n---\n? [a]\n: {x: 3}\n"


# -- Repeated and merged keys -------------------------------------------------


def test_the_last_repeat_wins_and_a_delete_removes_them_all() -> None:
    """A repeated collection key reads and writes its last entry, and goes as a whole."""
    doc = load("? [a]\n: 1\nb: 2\n[a]: 3\nk: &k [a]\n*k : 4\n")
    assert doc[("a",)] == 4

    doc[("a",)] = 5
    assert (
        reemit.emit_both_ways(doc) == b"? [a]\n: 1\nb: 2\n[a]: 3\nk: &k [a]\n*k : 5\n"
    )

    del doc[("a",)]
    assert reemit.emit_both_ways(doc) == b"b: 2\nk: &k [a]\n"


MERGED = """\
one: &one
  ? [a]
  : 1
  ? [b]
  : {x: 1}
two: &two
  ? [a]
  : 2
  ? [c]
  : 2
all:
  <<: [*one, *two]
  ? [a]
  : own
"""


def test_merged_collection_keys_follow_the_precedence_of_scalar_keys() -> None:
    """The mapping's own key beats a merged one, and an earlier merge beats a later one."""
    doc = load(MERGED)
    assert doc["all"][("a",)] == "own"
    assert doc["all"][("c",)] == 2
    assert doc.node["all"][("c",)].line == 10

    del doc["all"][("a",)]
    assert doc["all"][("a",)] == 1
    assert {key: plain(value) for key, value in doc["all"].items()} == doc[
        "all"
    ].to_dict()


def test_a_merged_collection_key_is_not_overridden_or_deleted() -> None:
    """A key only a merge brings in is refused by name, on a write as on a delete."""
    doc = load(MERGED)
    with pytest.raises(
        TypeError, match=r"cannot assign to \('c',\).*through a merge key"
    ):
        doc["all"][("c",)] = 1
    with pytest.raises(ValueError, match=r"cannot delete \('c',\).*through a merge"):
        del doc["all"][("c",)]
    with pytest.raises(ValueError, match="cannot write into a value a merge key"):
        doc["all"][("b",)]["x"] = 2
    with pytest.raises(ValueError, match="a merge key"):
        doc.node["all"][("b",)].value = 2

    assert doc.to_yaml() == MERGED.encode()


@pytest.mark.parametrize("key", [("b",), (), (("a", 1),)])
def test_a_new_collection_key_is_refused(key: tuple[Any, ...]) -> None:
    """A tuple does not say sequence or mapping, so no entry is added for one."""
    doc = load("? [a]\n: 1\n")
    with pytest.raises(TypeError, match="a collection key can't be added this way"):
        doc[key] = 1
    assert doc.to_yaml() == b"? [a]\n: 1\n"


# -- Paths below a collection key ---------------------------------------------


def test_a_view_below_a_collection_key_goes_stale_with_its_entry() -> None:
    """A view under a deleted collection key is stale, and one under a repeat is not."""
    doc = load("? [a]\n: {x: 1}\n? [b]\n: {x: 2}\n")
    first, second = doc.values()

    del doc[("a",)]

    with pytest.raises(KeyError, match="stale view"):
        first["x"]
    assert second["x"] == 2


def test_a_view_through_a_merge_goes_stale_once_another_entry_wins() -> None:
    """When a source merged earlier brings in an equal key, the old view is stale."""
    doc = load(
        "one: &one {}\ntwo: &two\n  ? [k]\n  : {v: two}\n"
        "three: &three\n  ? [k]\n  : {v: three}\nall: {<<: [*one, *two]}\n"
    )
    view = doc["all"][("k",)]
    assert view["v"] == "two"

    doc["all"]["<<"].node[0].make_alias("three")

    assert doc["all"][("k",)]["v"] == "three"
    with pytest.raises(KeyError, match="stale view"):
        view["v"]
    assert_reads_back(doc)


def test_a_view_through_a_merge_goes_stale_once_the_mapping_has_the_key() -> None:
    """An own key that comes to equal the merged one takes over from the old view."""
    doc = load(
        "part: &part a\nbase: &base\n  ? [b]\n  : {v: merged}\n"
        "all:\n  <<: *base\n  ? [*part]\n  : {v: own}\n"
    )
    view = doc["all"][("b",)]
    assert view["v"] == "merged"

    doc["part"] = "b"

    assert doc["all"][("b",)]["v"] == "own"
    with pytest.raises(KeyError, match="stale view"):
        view["v"]


def test_a_view_under_an_alias_key_goes_stale_once_its_definition_is_replaced() -> None:
    """An alias key reads as its definition, so a new definition is another key."""
    doc = load("k: &k [a]\n*k : {x: 1}\n")
    view = doc[("a",)]

    doc["k"] = ["b"]

    with pytest.raises(KeyError, match="stale view"):
        view["x"]
    assert doc[("b",)]["x"] == 1


def test_a_view_stays_on_an_entry_whose_key_holds_an_edited_alias() -> None:
    """The entry is still there under its new key, and its view still writes to it."""
    doc = load("k: &k a\n? [*k]\n: {x: 1}\n")
    view = doc[("a",)]

    doc["k"] = "b"
    view["x"] = 2

    assert ("a",) not in doc
    assert reemit.emit_both_ways(doc) == b"k: &k b\n? [*k]\n: {x: 2}\n"


def test_a_scalar_key_turned_into_a_collection_makes_its_view_stale() -> None:
    """A view under a key node rewritten as a collection is stale, and two such keys stay apart."""
    doc = load("&a a: {x: 1}\n&b b: {x: 2}\n")
    view = doc["a"]

    doc.anchors["a"][0].value = [1]
    doc.anchors["b"][0].value = [2]

    with pytest.raises(KeyError, match="stale view"):
        view["x"]
    doc[(1,)]["x"] = "one"
    doc[(2,)]["x"] = "two"
    assert doc.to_dict() == {(1,): {"x": "one"}, (2,): {"x": "two"}}
    assert_reads_back(doc)


# -- Anchors and aliases under a collection key -------------------------------


def delete(*path: Any) -> Callable[[yamlrocks.YAMLRocksDocument], Any]:
    """An edit deleting the entry at `path`."""

    def change(doc: yamlrocks.YAMLRocksDocument) -> None:
        container: Any = doc
        for key in path[:-1]:
            container = container[key]
        del container[path[-1]]

    return change


def assign(*path: Any) -> Callable[[yamlrocks.YAMLRocksDocument], Any]:
    """An edit assigning a plain value to the entry at `path`."""

    def change(doc: yamlrocks.YAMLRocksDocument) -> None:
        container: Any = doc
        for key in path[:-1]:
            container = container[key]
        container[path[-1]] = "new"

    return change


def set_anchor(
    name: str | None, *path: Any
) -> Callable[[yamlrocks.YAMLRocksDocument], Any]:
    """An edit setting the anchor of the node at `path`."""

    def change(doc: yamlrocks.YAMLRocksDocument) -> None:
        node = doc.node
        for key in path:
            node = node[key]
        node.anchor = name

    return change


def make_alias(name: str, *path: Any) -> Callable[[yamlrocks.YAMLRocksDocument], Any]:
    """An edit turning the node at `path` into an alias of `name`."""

    def change(doc: yamlrocks.YAMLRocksDocument) -> None:
        node = doc.node
        for key in path:
            node = node[key]
        node.make_alias(name)

    return change


REFUSED_EDITS = {
    "delete_orphans": ("? [a]\n: &x 1\nb: *x\n", delete(("a",)), "would remove"),
    "delete_rebinds": (
        "o: &x 0\n? [a]\n: &x 1\nb: *x\n",
        delete(("a",)),
        "would then read an earlier",
    ),
    "delete_orphans_in_the_key": (
        "? &x [a]\n: 1\n? [*x]\n: 2\n",
        delete(("a",)),
        "would remove",
    ),
    "delete_below_orphans": (
        "? [a]\n: {n: &x 1}\n? [*x]\n: 2\n",
        delete(("a",), "n"),
        "would remove",
    ),
    "assign_orphans": ("? [a]\n: [&x 1]\nb: *x\n", assign(("a",)), "would remove"),
    "assign_rebinds": (
        "o: &x 0\n? [a]\n: {n: [&x 1]}\nb: *x\n",
        assign(("a",), "n"),
        "would then read an earlier",
    ),
    "clear_anchor": (
        "? [a]\n: &x 1\n? [b]\n: *x\n",
        set_anchor(None, ("a",)),
        "would remove",
    ),
    "rename_anchor": (
        "? [a]\n: &x 1\n? [b]\n: *x\n",
        set_anchor("y", ("a",)),
        "would remove",
    ),
    "anchor_name_taken": (
        "? [a]\n: &x 1\nb: 2\n",
        set_anchor("x", "b"),
        "already used",
    ),
    "anchor_name_taken_below": (
        "b: &x 1\n? [a]\n: {n: 2}\n",
        set_anchor("x", ("a",), "n"),
        "already used",
    ),
    "alias_before_its_anchor": (
        "? [a]\n: 0\n? [b]\n: &x 1\n",
        make_alias("x", ("a",)),
        "must be defined before",
    ),
    "alias_in_its_anchor": (
        "? [a]\n: &x {n: 1}\n",
        make_alias("x", ("a",), "n"),
        "cycle",
    ),
    "alias_drops_an_anchor": (
        "o: &y 0\n? [a]\n: &x 1\nb: *x\n",
        make_alias("y", ("a",)),
        "would remove",
    ),
}


@pytest.mark.parametrize(
    ("source", "change", "message"), REFUSED_EDITS.values(), ids=REFUSED_EDITS.keys()
)
def test_an_edit_that_would_break_an_alias_is_refused(
    source: str, change: Callable[[yamlrocks.YAMLRocksDocument], Any], message: str
) -> None:
    """No edit at or below a collection key orphans, rebinds or precedes an anchor."""
    doc = load(source)
    with pytest.raises(ValueError, match=message):
        change(doc)
    assert doc.to_yaml() == source.encode()


def test_a_replaced_value_keeps_its_anchor_comment_and_place() -> None:
    """Aliases of the value under a collection key follow a new value."""
    doc = load("a: 0\n\n# above\n? [k]\n: &x 1 # trailing\nb: *x\n")

    doc[("k",)] = 2

    assert (
        reemit.emit_both_ways(doc)
        == b"a: 0\n\n# above\n? [k]\n: &x 2 # trailing\nb: *x\n"
    )
    assert doc["b"] == 2


def test_anchors_and_aliases_under_a_collection_key_are_listed() -> None:
    """`anchors`, `aliases` and `target` reach a value under a collection key, not the key."""
    doc = load("? &key [a]\n: &x {v: 1}\n? [*x]\n: *x\nref: [*x]\n")

    assert list(doc.anchors) == ["x"]
    definition = doc.anchors["x"][0]
    assert definition.value == {"v": 1}
    assert [alias.line for alias in definition.aliases] == [4, 5]

    target = doc.node["ref"][0].target
    assert target is not None
    target["v"].value = 2
    assert doc[("a",)]["v"] == 2
    assert reemit.emit_both_ways(doc) == (
        b"? &key [a]\n: &x {v: 2}\n? [*x]\n: *x\nref: [*x]\n"
    )


def test_an_alias_can_be_made_and_detached_under_a_collection_key() -> None:
    """The anchor order counts a collection key's entry where it stands in the mapping."""
    doc = load("? [a]\n: &x {v: 1}\n? [b]\n: 0\nc: 0\n")

    doc.node[("b",)].make_alias("x")
    doc.node["c"].make_alias("x")
    assert doc.to_yaml() == b"? [a]\n: &x {v: 1}\n? [b]\n: *x\nc: *x\n"

    copy = doc.node[("b",)].detach()
    copy["v"].value = 2
    assert doc.to_yaml() == b"? [a]\n: &x {v: 1}\n? [b]\n: {v: 2}\nc: *x\n"


def test_locate_follows_an_alias_to_a_value_under_a_collection_key() -> None:
    """A path of strings reaches the definition an alias reads from there."""
    doc = load("? [a]\n: &x {v: 1}\nref: *x\n")
    node = doc.locate(["ref", "v"])
    assert node is not None
    assert (node.line, node.value) == (2, 1)


# -- Comments and spacing -----------------------------------------------------


def test_deleting_the_first_entry_keeps_the_comments_of_the_next() -> None:
    """The next collection key keeps its comment, and opens the document without a blank line."""
    doc = load("? [a]\n: 1\n\n# two\n? [b] # key\n: 2 # value\n")

    del doc[("a",)]

    assert yamlrocks.loads(doc.to_yaml()) == {("b",): 2}
    assert doc.to_yaml().startswith(b"# two\n?")
    assert b"# key" in doc.to_yaml()
    assert b"# value" in doc.to_yaml()


def test_a_cursor_sets_comments_around_a_collection_key() -> None:
    """`comment_before` goes above the `?`, and `comment` after the value."""
    doc = load("a: 0\n? [k]\n: 1\n")
    node = doc.node[("k",)]

    node.comment_before = "above"
    node.comment = "after"

    assert doc.to_yaml() == b"a: 0\n# above\n? [k]\n: 1 # after\n"
    assert (node.comment_before, node.comment) == ("above", "after")


# -- Includes and upgrades ----------------------------------------------------


def test_an_edit_below_a_collection_key_is_saved_to_its_own_file(
    tmp_path: pathlib.Path,
) -> None:
    """Each edit lands in the file its entry is from, directory members included."""
    root = tmp_path / "root.yaml"
    root.write_text("? [r]\n: !include a.yaml\nd: !include_dir_merge_named dir\n")
    (tmp_path / "a.yaml").write_text("? [k]\n: {v: 1}\n")
    (tmp_path / "dir").mkdir()
    (tmp_path / "dir" / "1.yaml").write_text("? [p]\n: 1\nq: 1\n")
    (tmp_path / "dir" / "2.yaml").write_text("? [s]\n: &x 2\nw: *x\n")
    doc = yamlrocks.load(str(root), option=RT | yamlrocks.OPT_INCLUDES)

    assert doc.node[("r",)][("k",)].file == str(tmp_path / "a.yaml")
    doc[("r",)][("k",)]["v"] = 2
    del doc["d"][("p",)]
    doc["d"][("s",)] = 3
    with pytest.raises(ValueError, match="would remove anchor '&x'"):
        del doc["d"][("s",)]
    doc.save()

    assert root.read_text() == (
        "? [r]\n: !include a.yaml\nd: !include_dir_merge_named dir\n"
    )
    assert (tmp_path / "a.yaml").read_text() == "? [k]\n: {v: 2}\n"
    assert (tmp_path / "dir" / "1.yaml").read_text() == "q: 1\n"
    assert (tmp_path / "dir" / "2.yaml").read_text() == "? [s]\n: &x 3\nw: *x\n"


def test_a_directive_under_a_collection_key_can_be_replaced(
    tmp_path: pathlib.Path,
) -> None:
    """Assigning over an include rewrites the file with the directive, not the included one."""
    root = tmp_path / "root.yaml"
    root.write_text("? [r]\n: !include a.yaml\n")
    (tmp_path / "a.yaml").write_text("a: 1\n")
    doc = yamlrocks.load(str(root), option=RT | yamlrocks.OPT_INCLUDES)

    doc[("r",)] = 1
    doc.save()

    assert root.read_text() == "? [r]\n: 1\n"
    assert (tmp_path / "a.yaml").read_text() == "a: 1\n"


def test_an_upgraded_document_is_addressed_by_its_1_2_values() -> None:
    """After an upgrade a key holds the canonical spelling, and the same tuple finds it."""
    doc = load("? [yes]\n: &x {v: no}\nr: *x\n", yamlrocks.OPT_UPGRADE_1_1)

    doc[(True,)]["v"] = "no"

    assert doc.to_yaml() == b'%YAML 1.2\n---\n? [true]\n: &x {v: "no"}\nr: *x\n'


# -- Python code in a key, and limits -----------------------------------------


def test_a_key_element_may_use_the_document_while_it_is_compared() -> None:
    """Comparisons run with the document free, and a change made in one fails the lookup."""
    doc = load("? [a]\n: 1\nb: 2\n")

    class Reads:
        def __eq__(self, other: object) -> bool:
            return doc["b"] == 2 and other == "a"

        __hash__ = None  # type: ignore[assignment]

    class Writes:
        def __eq__(self, other: object) -> bool:
            doc["b"] = doc["b"] + 1
            return other == "a"

        __hash__ = None  # type: ignore[assignment]

    assert doc[(Reads(),)] == 1
    for use in (
        lambda: doc[(Writes(),)],
        lambda: doc.get((Writes(),)),
        lambda: doc.__setitem__((Writes(),), 1),
        lambda: doc.__delitem__((Writes(),)),
    ):
        with pytest.raises(RuntimeError, match="changed while the key"):
            use()
    assert doc[("a",)] == 1


def test_an_error_in_a_comparison_is_raised() -> None:
    """A key element whose `__eq__` fails fails the lookup, also for `get()`."""

    class Fails:
        def __eq__(self, other: object) -> bool:
            raise ZeroDivisionError

        __hash__ = None  # type: ignore[assignment]

    doc = load("? [a]\n: 1\n")
    with pytest.raises(ZeroDivisionError):
        doc.get((Fails(),), "default")
    with pytest.raises(ZeroDivisionError):
        doc[(Fails(),)] = 1


_ALIAS_BOMB_SCRIPT = """
import sys
import yamlrocks

levels = "".join(f"a{i}: &a{i} [{', '.join([f'*a{i - 1}'] * 10)}]\\n" for i in range(1, 9))
source = f"a0: &a0 [x]\\n{levels}m: &m\\n  ? [*a8]\\n  : 1\\nall: {{<<: *m}}\\n"
doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
assert doc["m"].get("x", "missing") == "missing"


def error_of(read):
    try:
        read()
    except yamlrocks.YAMLRocksDecodeError as error:
        return str(error)
    raise SystemExit("not refused")


expected = error_of(doc["m"].keys)
for name in ("m", "all"):
    view = doc[name]
    assert error_of(lambda: view[("x",)]) == expected
    assert error_of(lambda: ("x",) in view) == expected
    assert error_of(lambda: view.get(("x",))) == expected
    assert error_of(lambda: view.__setitem__(("x",), 1)) == expected
    assert error_of(lambda: view.__delitem__(("x",))) == expected
"""


def test_an_alias_bomb_in_a_key_is_refused_as_keys_refuses_it() -> None:
    """A tuple lookup charges what aliases repeat in a key to the budget `keys()` has."""
    # In a process of its own: without the budget this would fill memory.
    subprocess.run(
        [sys.executable, "-c", textwrap.dedent(_ALIAS_BOMB_SCRIPT)],
        check=True,
        timeout=60,
    )


def test_a_write_below_a_merged_key_does_not_suggest_an_impossible_override() -> None:
    """The refusals for a merged value say a collection key can't be overridden."""
    doc = load("base: &b\n  ? [a]\n  : {n: 1}\nall:\n  <<: *b\n")

    with pytest.raises(ValueError, match="not possible for a key that is a collection"):
        doc["all"][("a",)]["n"] = 2
    with pytest.raises(ValueError, match="not possible for a key that is a collection"):
        doc.node["all"][("a",)]["n"].value = 2
