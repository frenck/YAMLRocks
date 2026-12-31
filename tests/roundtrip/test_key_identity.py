"""Which entry a key addresses on a round-trip document.

A key is the value it reads as under the document's schema, the key
``to_dict()`` and ``loads`` give it, never the way it is spelled. So ``"1"``
and ``1`` are two entries, ``yes`` is ``True`` under YAML 1.1 (and a plain
string under 1.2), ``~``/``null`` is ``None``, and ``1``/``1.0`` are one key,
as in a Python ``dict``. Reads, ``get``, ``in``, writes, deletes, the node
cursor, ``locate`` and the anchors all agree on that.
"""

from __future__ import annotations

from decimal import Decimal
from fractions import Fraction

import pytest

import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP


def load(text: str, option: int = 0) -> yamlrocks.YAMLRocksDocument:
    """Load `text` as a round-trip document."""
    return yamlrocks.loads(text, option=RT | option)


# -- Quoted and plain keys --------------------------------------------------------

QUOTED_AND_PLAIN = '"1": a\n1: b\n'


def test_a_quoted_and_a_plain_number_are_two_keys():
    """`d["1"]` reads the quoted key and `d[1]` the plain one, as `to_dict()` does."""
    doc = load(QUOTED_AND_PLAIN)
    assert doc.to_dict() == yamlrocks.loads(QUOTED_AND_PLAIN) == {"1": "a", 1: "b"}
    assert doc["1"] == "a"
    assert doc[1] == "b"
    assert doc.get("1") == "a"
    assert doc.get(1) == "b"
    assert doc.node["1"].value == "a"
    assert doc.node[1].value == "b"
    assert doc.locate(["1"]).value == "a"
    assert doc.locate([1]).value == "b"


def test_writing_a_quoted_key_changes_only_its_own_entry():
    """Assigning through `"1"` edits the quoted entry and leaves the rest byte-for-byte."""
    doc = load(QUOTED_AND_PLAIN)
    doc["1"] = "c"
    assert doc.to_yaml() == b'"1": c\n1: b\n'

    doc = load(QUOTED_AND_PLAIN)
    doc[1] = "c"
    assert doc.to_yaml() == b'"1": a\n1: c\n'


def test_deleting_a_quoted_key_removes_only_its_own_entry():
    """`del d["1"]` removes the quoted entry, `del d[1]` the plain one."""
    doc = load(QUOTED_AND_PLAIN)
    del doc["1"]
    assert doc.to_yaml() == b"1: b\n"

    doc = load(QUOTED_AND_PLAIN)
    del doc[1]
    assert doc.to_yaml() == b'"1": a\n'


def test_a_nested_view_tells_quoted_and_plain_keys_apart():
    """A view addresses its keys by value too, on reads and writes."""
    text = 'top: x\nm:\n  "1": a  # quoted\n  1: b  # plain\nend: y\n'
    doc = load(text)
    assert doc["m"]["1"] == "a"
    assert doc["m"][1] == "b"
    assert "1" in doc["m"]
    assert 1 in doc["m"]

    doc["m"][1] = "c"
    assert doc.to_yaml() == text.replace("1: b", "1: c").encode()


def test_a_view_stays_on_the_entry_it_was_taken_from():
    """A view of the quoted key's value keeps reading that value, not the plain key's."""
    doc = load('"1": {x: a}\n1: {x: b}\n')
    quoted = doc["1"]
    plain = doc[1]
    assert quoted["x"] == "a"
    assert plain["x"] == "b"

    plain["x"] = "c"
    assert quoted["x"] == "a"
    assert doc.to_dict() == {"1": {"x": "a"}, 1: {"x": "c"}}


def test_a_plain_number_key_is_not_its_string():
    """`1: one` is the key `1`: `1 in d`, the cursor reaches it, and `"1"` does not."""
    doc = load("1: one\n")
    assert 1 in doc
    assert "1" not in doc
    assert doc.node[1].value == "one"
    with pytest.raises(KeyError):
        doc.node["1"]
    with pytest.raises(KeyError):
        doc["1"]
    assert doc.locate(["1"]) is None


def test_a_single_quoted_key_is_the_same_string_as_a_double_quoted_one():
    """The quoting style does not change which string a key is."""
    doc = load("'k': a\n\"k\": b\nk: c\nz: d\n")
    assert doc.to_dict() == {"k": "c", "z": "d"}
    assert doc["k"] == "c"
    del doc["k"]
    assert doc.to_yaml() == b"z: d\n"


# -- Numbers --------------------------------------------------------------------


def test_an_int_and_an_equal_float_are_one_key():
    """`1` and `1.0` are one key, the last one wins, as in `to_dict()`."""
    doc = load("1: a\n1.0: b\n1.5: c\n")
    assert doc.to_dict() == {1: "b", 1.5: "c"}
    assert doc[1] == doc[1.0] == "b"
    assert doc[1.5] == "c"
    assert 1.0 in doc
    assert 2 not in doc
    assert doc.node[1].value == "b"

    doc[1] = "d"
    assert doc.to_yaml() == b"1: a\n1.0: d\n1.5: c\n"


def test_a_string_lookup_does_not_reach_a_float_key():
    """`"1.5"` is not the float key `1.5`."""
    doc = load("1.5: a\n")
    assert "1.5" not in doc
    assert doc.get("1.5") is None
    assert doc[1.5] == "a"


def test_true_is_the_key_one():
    """`True == 1` in Python, so the key `1` answers to `True` too."""
    doc = load("1: a\n")
    assert True in doc
    assert doc[True] == "a"


class AsIndex:
    """An object that is an integer to the document, and only itself to Python."""

    def __init__(self, number: int) -> None:
        """Hold the `number` it converts to."""
        self.number = number

    def __index__(self) -> int:
        """The integer it is written as."""
        return self.number


class AsFloat:
    """An object that is a float to the document, and only itself to Python."""

    def __init__(self, number: float) -> None:
        """Hold the `number` it converts to."""
        self.number = number

    def __float__(self) -> float:
        """The float it is written as."""
        return self.number


class Name(str):
    """A string that equals nothing but itself."""

    __slots__ = ()
    __hash__ = object.__hash__

    def __eq__(self, other: object) -> bool:
        """Whether `other` is this very string."""
        return self is other


class NumberedName(str):
    """A string that compares as one, but is an integer to the document."""

    __slots__ = ()

    def __index__(self) -> int:
        """The integer it is written as."""
        return 1


@pytest.mark.parametrize("nested", [False, True], ids=["mapping", "nested"])
@pytest.mark.parametrize(
    "entries",
    [
        {Decimal("0.1"): 1, 0.1: 2},
        {0.1: 1, Decimal("0.1"): 2},
        {Decimal("0.1"): 1, Decimal("0.10000000000000000001"): 2},
        {AsIndex(1): 1, 1: 2},
        {AsIndex(1): 1, AsIndex(1): 2},
        {AsIndex(1): 1, 1.0: 2},
        {AsIndex(1): 1, True: 2},
        {AsFloat(1.5): 1, 1.5: 2},
        {Fraction(1, 3): 1, 1 / 3: 2},
        {Name("a"): 1, "a": 2},
        {NumberedName("a"): 1, 1: 2},
    ],
    ids=[
        "decimal",
        "decimal-last",
        "two-decimals",
        "index",
        "two-indexes",
        "index-and-float",
        "index-and-bool",
        "float",
        "fraction",
        "str-subclass",
        "str-with-index",
    ],
)
def test_two_keys_that_are_written_the_same_are_refused(entries, nested):
    """Python tells these keys apart and the document does not: writing both
    would lose the first, so neither goes in."""
    assert len(entries) == 2
    doc = load("k: a\n")
    with pytest.raises(ValueError, match="read as the same key"):
        doc["k"] = [entries] if nested else entries
    assert doc.to_yaml() == b"k: a\n"


def test_keys_that_are_written_apart_all_go_in():
    """Objects with a value of their own are fine next to any other key."""
    entries = {Decimal("0.1"): 1, 0.2: 2, AsIndex(3): 3, "3": 4, None: 5, True: 6}
    doc = load("k: a\n")
    doc["k"] = entries
    assert doc.to_dict() == {"k": {0.1: 1, 0.2: 2, 3: 3, "3": 4, None: 5, True: 6}}


def test_the_keys_of_annotated_data_go_in():
    """The keys of annotated data are of a `str` subclass, and still the same
    strings."""
    data = yamlrocks.loads("a: 1\nb: 2\n", option=yamlrocks.OPT_ANNOTATED)
    doc = load("k: x\n")
    doc["k"] = data
    assert doc.to_yaml() == b"k:\n  a: 1\n  b: 2\n"


def test_a_repeated_nan_counts_as_a_repeat_next_to_another_type():
    """Where the keys are checked, a second NaN is a repeat, as it is on a load
    under ``OPT_DUPLICATE_KEYS_ERROR``."""
    doc = load("k: a\n")
    with pytest.raises(ValueError, match="read as the same key"):
        doc["k"] = {float("nan"): 1, Decimal("nan"): 2}
    assert doc.to_yaml() == b"k: a\n"


def test_a_nan_key_is_never_found():
    """A NaN equals nothing, so it is never found, as in a `dict`."""
    doc = load(".nan: a\n")
    assert float("nan") not in doc
    assert doc.get(float("nan")) is None


# -- Booleans under each schema --------------------------------------------------


@pytest.mark.parametrize(
    ("text", "option"),
    [("%YAML 1.1\n---\nyes: 1\n", 0), ("yes: 1\n", yamlrocks.OPT_YAML_1_1)],
)
def test_yes_is_true_under_yaml_1_1(text: str, option: int):
    """Under 1.1, `yes` is the key `True`, not the string `"yes"`."""
    doc = load(text, option)
    assert doc.to_dict() == {True: 1}
    assert True in doc
    assert "yes" not in doc
    assert doc[True] == 1
    assert doc.node[True].value == 1
    assert doc.locate([True]).value == 1


def test_yes_is_a_string_under_yaml_1_2():
    """Under the 1.2 default, `yes` is the string `"yes"`, not `True`."""
    doc = load("yes: 1\n")
    assert doc.to_dict() == {"yes": 1}
    assert "yes" in doc
    assert True not in doc
    assert doc["yes"] == 1


# -- Null keys --------------------------------------------------------------------


@pytest.mark.parametrize("spelling", ["~", "null", "Null"])
def test_a_null_key_is_none(spelling: str):
    """Every spelling of a null key is the key `None`, on every path."""
    doc = load(f"{spelling}: 1\nb: 2\n")
    assert doc.to_dict() == {None: 1, "b": 2}
    assert None in doc
    assert doc[None] == 1
    assert doc.get(None) == 1
    assert doc.node[None].value == 1
    assert spelling not in doc

    doc[None] = 5
    assert doc.to_yaml() == f"{spelling}: 5\nb: 2\n".encode()

    del doc[None]
    assert doc.to_yaml() == b"b: 2\n"


def test_an_empty_key_is_none():
    """An empty explicit key reads as `None`, and is found as one."""
    doc = load("? \n: 1\n")
    assert doc.to_dict() == {None: 1}
    assert None in doc
    assert doc.node[None].value == 1


# -- Unhashable keys ---------------------------------------------------------------


def test_a_list_key_is_refused_on_write():
    """A write keyed by a list raises `TypeError` and writes nothing."""
    doc = load("a: 1\n")
    with pytest.raises(TypeError, match="unhashable type: 'list'"):
        doc[["a"]] = 1
    with pytest.raises(TypeError, match="unhashable type: 'dict'"):
        doc[{"a": 1}] = 1
    assert doc.to_yaml() == b"a: 1\n"


def test_a_list_key_is_refused_on_a_nested_write():
    """A view refuses a list key the same way."""
    doc = load("m: {a: 1}\n")
    with pytest.raises(TypeError, match="unhashable"):
        doc["m"][["a"]] = 1
    assert doc.to_yaml() == b"m: {a: 1}\n"


def test_a_list_key_is_never_found():
    """No entry answers to a list key, so a read misses it."""
    doc = load("? [a]\n: 1\n")
    with pytest.raises(KeyError):
        doc[["a"]]
    assert ["a"] not in doc
    assert doc.get(["a"], "default") == "default"


# -- Anchors on a repeated key ----------------------------------------------------

SHADOWED_ANCHOR = "base: &x {v: 1}\nbase: {v: 2}\nref: *x\n"


def test_an_alias_follows_the_node_its_anchor_is_on():
    """The cursor follows `*x` to the node `&x` is on, not to the later `base`."""
    doc = load(SHADOWED_ANCHOR)
    assert yamlrocks.loads(SHADOWED_ANCHOR) == {"base": {"v": 2}, "ref": {"v": 1}}
    assert doc.to_dict() == {"base": {"v": 2}, "ref": {"v": 1}}
    assert doc.node["ref"]["v"].value == 1
    assert doc.node["ref"].target["v"].value == 1


def test_the_anchors_map_holds_the_anchored_node():
    """`d.anchors["x"][0]` is the shadowed node carrying `&x`, and its aliases point back."""
    doc = load(SHADOWED_ANCHOR)
    anchored = doc.anchors["x"][0]
    assert anchored.anchor == "x"
    assert anchored["v"].value == 1
    assert anchored.line == 1
    assert [alias.line for alias in anchored.aliases] == [3]


def test_editing_through_an_alias_edits_the_anchored_node():
    """A value set through the alias lands on the anchored node and nowhere else."""
    doc = load(SHADOWED_ANCHOR)
    doc.node["ref"]["v"].value = 3
    assert doc.to_yaml() == b"base: &x {v: 3}\nbase: {v: 2}\nref: *x\n"
    assert doc.to_dict() == {"base": {"v": 2}, "ref": {"v": 3}}


def test_the_effective_entry_is_still_the_last_one():
    """Item access on a repeated key still reads and writes the last entry."""
    doc = load(SHADOWED_ANCHOR)
    assert doc["base"]["v"] == 2
    doc["base"]["v"] = 4
    assert doc.to_yaml() == b"base: &x {v: 1}\nbase: {v: 4}\nref: *x\n"


def test_a_handle_on_a_repeat_survives_renaming_another_repeat() -> None:
    """Renaming one repeat of a key leaves handles on another repeat on their own entry."""
    doc = load("&f a: &v {n: 1}\nb: x\n&l a: 2\n")
    key = doc.anchors["f"][0]
    value = doc.anchors["v"][0]

    doc.anchors["l"][0].value = "c"
    assert key.value == "a"
    assert value["n"].value == 1

    value["n"].value = 5
    key.value = "z"
    assert doc.to_yaml() == b"&f z: &v {n: 5}\nb: x\n&l c: 2\n"


@pytest.mark.parametrize(
    ("text", "option", "key"),
    [
        ("+9223372036854775808: a\n", 0, 2**63),
        ("9_223_372_036_854_775_808: a\n", yamlrocks.OPT_YAML_1_1, 2**63),
        ("+9_223_372_036_854_775_808: a\n", yamlrocks.OPT_YAML_1_1, 2**63),
        ("-9223372036854775808: a\n", 0, -(2**63)),
        ("-0x8000000000000000: a\n", 0, -(2**63)),
        ("-0o1000000000000000000000: a\n", 0, -(2**63)),
    ],
)
def test_a_big_integer_key_matches_whatever_its_spelling(
    text: str, option: int, key: int
) -> None:
    """A big or boundary integer key, however spelled, is found, replaced and deleted by its int."""
    doc = load(text, option)
    assert doc.to_dict() == {key: "a"}
    assert key in doc
    assert doc[key] == "a"

    doc[key] = "b"
    assert doc.to_dict() == {key: "b"}

    del doc[key]
    assert doc.to_dict() == {}


def test_an_empty_key_tagged_merge_is_the_key_merge() -> None:
    """`? !!merge` reads as `<<`, so `doc["<<"]` finds, replaces and deletes that entry."""
    doc = load("? !!merge\n: 1\nb: 2\n")
    assert doc.to_dict() == {"<<": 1, "b": 2}
    assert "<<" in doc
    assert doc["<<"] == 1

    doc["<<"] = 3
    assert doc.to_dict() == {"<<": 3, "b": 2}

    del doc["<<"]
    assert doc.to_dict() == {"b": 2}


def test_an_anchor_under_an_empty_merge_key_is_reachable() -> None:
    """An anchored value under `? !!merge` resolves through the anchors to that value."""
    doc = load("? !!merge\n: &a [1]\nr: *a\n")
    assert doc.anchors["a"][0].value == [1]


# -- The literal key "<<" and a merge directive ----------------------------------

MERGES = ["? !!merge\n: {x: 1}\n", "<<: {x: 1}\n", "!!merge <<: {x: 1}\n"]


class Text(str):
    """A `str` subclass, which a lookup compares with `==` rather than in Rust."""

    __slots__ = ()


@pytest.mark.parametrize("merge", MERGES)
def test_a_literal_merge_string_key_is_not_the_merge(merge: str) -> None:
    """`doc["<<"]` reads, writes and deletes the literal `"<<"` key, never the merge."""
    text = '"<<": literal\n' + merge
    doc = load(text)
    assert doc.to_dict() == {"<<": "literal", "x": 1}
    assert doc["<<"] == "literal"
    assert doc.get("<<") == "literal"
    assert "<<" in doc
    assert doc.node["<<"].value == "literal"
    assert doc.locate(["<<"]).value == "literal"

    doc["<<"] = "new"
    assert doc.to_dict() == {"<<": "new", "x": 1}
    assert doc.to_yaml() == ('"<<": new\n' + merge).encode()

    doc = load(text)
    del doc["<<"]
    assert doc.to_yaml() == merge.encode()


def test_without_a_literal_key_the_merge_string_reaches_the_merge() -> None:
    """With no literal `"<<"` key, `doc["<<"]` still reaches a `<<: *base` entry."""
    doc = load("base: &b {x: 1}\nm:\n  <<: *b\n  y: 2\n")
    assert "<<" in doc["m"]
    assert doc["m"].node["<<"].is_alias
    assert doc["m"].node["<<"]["x"].value == 1

    del doc["m"]["<<"]
    assert doc.to_yaml() == b"base: &b {x: 1}\nm:\n  y: 2\n"


@pytest.mark.parametrize("merge", MERGES)
def test_a_str_subclass_merge_string_key_is_not_the_merge(merge: str) -> None:
    """A `str` subclass `"<<"` addresses the literal `"<<"` key too, never the merge."""
    text = '"<<": literal\n' + merge
    doc = load(text)
    key = Text("<<")
    assert doc[key] == "literal"
    assert doc.get(key) == "literal"
    assert key in doc
    assert doc.node[key].value == "literal"
    assert doc.locate([key]).value == "literal"

    doc[key] = "new"
    assert doc.to_yaml() == ('"<<": new\n' + merge).encode()

    doc = load(text)
    del doc[key]
    assert doc.to_yaml() == merge.encode()


def test_without_a_literal_key_a_str_subclass_reaches_the_merge() -> None:
    """With no literal `"<<"` key, a `str` subclass `"<<"` reaches the merge directive."""
    doc = load("base: &b {x: 1}\nm:\n  <<: *b\n  y: 2\n")
    key = Text("<<")
    assert key in doc["m"]
    assert doc["m"].node[key].is_alias

    del doc["m"][key]
    assert doc.to_yaml() == b"base: &b {x: 1}\nm:\n  y: 2\n"


def test_a_new_merge_string_key_is_written_as_the_literal() -> None:
    """Adding `doc["<<"]` writes a quoted literal key, not a merge directive."""
    doc = load("a: 1\n")
    doc["<<"] = "new"
    assert doc.to_dict() == {"a": 1, "<<": "new"}
    assert yamlrocks.loads(doc.to_yaml()) == {"a": 1, "<<": "new"}


# -- Handles on a rewritten key ---------------------------------------------------


def test_a_cursor_on_a_rewritten_key_goes_stale() -> None:
    """A key cursor whose key was rewritten never moves to another entry with the old key."""
    doc = load("1: first\n&k 0x1: second\n")
    key = doc.anchors["k"][0]
    key.value = 2
    assert doc.to_yaml() == b"1: first\n&k 2: second\n"

    with pytest.raises(KeyError, match="stale node"):
        key.value = 3
    assert doc.to_yaml() == b"1: first\n&k 2: second\n"


@pytest.mark.parametrize(
    ("text", "key"),
    [
        ("1: first\n&k 0x1: {v: second}\n", 1),
        ("a: first\n&k a: {v: second}\n", "a"),
    ],
)
def test_a_handle_through_a_key_rewritten_elsewhere_goes_stale(
    text: str, key: object
) -> None:
    """A view or cursor through a key another handle rewrote does not reach the other entry."""
    doc = load(text)
    cursor = doc.node[key]
    view = doc[key]
    doc.anchors["k"][0].value = "z"

    with pytest.raises(KeyError, match="stale node"):
        cursor["v"]
    with pytest.raises(KeyError, match="stale view"):
        view["v"]


def test_a_cursor_on_a_key_an_edit_wrote_never_moves_to_another() -> None:
    """Two keys an edit wrote stay apart, though neither has a source position."""
    doc = load("&x a: first\n&y b: second\n")
    doc.anchors["x"][0].value = 1
    doc.anchors["y"][0].value = 2
    key = doc.anchors["y"][0]
    key.value = 3
    doc.anchors["x"][0].value = 2
    assert doc.to_yaml() == b"&x 2: first\n&y 3: second\n"

    with pytest.raises(KeyError, match="stale node"):
        key.value = 4
    assert doc.to_yaml() == b"&x 2: first\n&y 3: second\n"


def test_handles_on_a_renamed_key_do_not_reach_a_new_key_of_its_old_name() -> None:
    """After a rename, handles taken through the old key do not land on a new key of that name."""
    doc = load("&a src: {v: old}\n")
    doc.anchors["a"][0].value = "k"
    key = doc.anchors["a"][0]
    view = doc["k"]
    cursor = doc.node["k"]

    key.value = "m"
    doc["k"] = {"v": "new"}

    with pytest.raises(KeyError, match="stale view"):
        view["v"]
    with pytest.raises(KeyError, match="stale node"):
        cursor["v"]
    with pytest.raises(KeyError, match="stale node"):
        key.value = "z"
    assert doc.to_dict() == {"m": {"v": "old"}, "k": {"v": "new"}}


def test_a_view_on_a_deleted_key_does_not_reach_a_new_key_of_its_name() -> None:
    """A view on a key added from Python goes stale once that key is deleted and added again."""
    doc = load("a: 1\n")
    doc["k"] = {"v": "old"}
    view = doc["k"]
    del doc["k"]
    doc["k"] = {"v": "new"}

    with pytest.raises(KeyError, match="stale view"):
        view["v"]


def test_detaching_keeps_keys_an_edit_added_apart() -> None:
    """Keys added from Python stay addressable after the alias holding them is detached."""
    doc = load("base: &x {}\nref: *x\n")
    doc["base"]["a"] = 1
    doc["base"]["b"] = 2
    doc.node["ref"].detach()

    assert doc["ref"]["a"] == 1
    assert doc["ref"]["b"] == 2
    assert doc.to_dict() == {"base": {"a": 1, "b": 2}, "ref": {"a": 1, "b": 2}}


def test_locate_reads_a_str_subclass_with_an_index_as_a_position() -> None:
    """A `str` subclass with `__index__` locates a sequence item, as cursor indexing does."""

    class Position(str):
        def __index__(self) -> int:
            return 0

    doc = load("- first\n- second\n")
    located = doc.locate([Position("x")])
    assert located is not None
    assert located.value == "first"
    assert doc.locate(["0"]) is None


def test_a_self_containing_list_key_is_refused_as_unhashable() -> None:
    """A list key that contains itself raises the same `TypeError` as any list key."""
    key: list[object] = []
    key.append(key)
    doc = load("a: 1\n")

    with pytest.raises(TypeError, match="unhashable type: 'list'"):
        doc[key] = 1
    assert doc.to_dict() == {"a": 1}


@pytest.mark.parametrize(
    "directive", ["!include_dir_merge_named", "!include_dir_named"]
)
def test_detaching_keeps_keys_from_included_files_apart(
    tmp_path, directive: str
) -> None:
    """Keys from several included files stay addressable after the alias is detached."""
    packages = tmp_path / "packages"
    packages.mkdir()
    (packages / "a.yaml").write_text("a: 1\n")
    (packages / "b.yaml").write_text("b: 2\n")
    doc = yamlrocks.loads(
        f"base: &x {directive} packages\nref: *x\n".encode(),
        option=RT | yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )
    expected = doc.to_dict()["base"]
    doc.node["ref"].detach()

    for key in expected:
        assert key in doc["ref"]
        assert doc.locate(["ref", key]) is not None
    assert doc.to_dict()["ref"] == expected


def test_an_alias_key_to_a_redefined_anchor_is_that_key() -> None:
    """An alias key to a redefined anchor reuses the key it refers to, even a NaN."""
    doc = load("old: &x 0\n&x .nan: first\n*x : second\n")
    data = doc.to_dict()
    assert len(data) == 2
    assert list(data.values()) == [0, "second"]


# -- An alias used as a key -----------------------------------------------------------

ALIAS_KEY = "k: &k a\n*k : 1\n"


def test_an_alias_key_is_the_key_its_definition_reads_as():
    """`*k : 1` with `&k a` is the key `"a"`, for `[]`, `get` and `in` alike."""
    doc = load(ALIAS_KEY)
    assert doc.to_dict() == {"k": "a", "a": 1}
    assert doc["a"] == 1
    assert doc.get("a") == 1
    assert "a" in doc
    assert doc.node["a"].value == 1
    assert doc.locate(["a"]).value == 1


def test_an_alias_key_is_not_its_anchor_name():
    """The alias key is found by what it reads as, not by the anchor's name."""
    doc = load(ALIAS_KEY)
    assert "k" in doc
    assert doc["k"] == "a"
    assert doc.get("*k") is None


def test_a_later_alias_key_wins_over_an_earlier_plain_one():
    """`a: 0` then `*k : 1` reading as `a` is one key, the later entry wins."""
    doc = load("k: &k a\na: 0\n*k : 1\n")
    assert doc.to_dict() == {"k": "a", "a": 1}
    assert doc["a"] == 1
    assert len(doc) == 2


def test_writing_an_alias_key_replaces_its_value():
    """`d["a"] = 2` replaces the value of `*k : 1`, keeping the alias key."""
    doc = load(ALIAS_KEY)
    doc["a"] = 2
    assert doc.to_yaml() == b"k: &k a\n*k : 2\n"


def test_deleting_an_alias_key_removes_its_entry():
    """`del d["a"]` removes the entry keyed by the alias."""
    doc = load(ALIAS_KEY)
    del doc["a"]
    assert doc.to_dict() == {"k": "a"}


def test_an_alias_key_matches_a_python_equal_key():
    """A key compared with `==` (a `str` subclass) finds the alias key too."""

    class Text(str):
        """A `str` subclass, which takes the `==` lookup."""

    doc = load(ALIAS_KEY)
    assert doc[Text("a")] == 1
    assert Text("a") in doc
