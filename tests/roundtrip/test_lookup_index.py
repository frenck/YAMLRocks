"""Lookups by key stay right while the document changes under them.

A path step remembers where its entry was, and a mapping looked into often
enough gets an index of its keys. Neither may ever show: every lookup, and every
handle taken before an edit, has to give what the document holds now. Each
scenario runs on a small mapping, which is always scanned, and on one large
enough for an index, looked into often enough to have one before each edit.
"""

from __future__ import annotations

import random
from typing import Any

import pytest

import yamlrocks

#: Keys in a mapping that is only ever scanned, and in one that gets an index.
SIZES = [6, 200]

#: More lookups than it takes for an index to be built.
WARM_UP = 80


def load(source: str, option: int = 0) -> yamlrocks.YAMLRocksDocument:
    """Load ``source`` as a round-trip document."""
    return yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP | option)


def flat(size: int, indent: str = "", prefix: str = "k") -> str:
    """Return a block mapping of ``size`` keys, each with its own number."""
    return "".join(f"{indent}{prefix}{index}: {index}\n" for index in range(size))


def warm(container: Any, cursor: Any) -> None:
    """Look into a mapping often enough for every index it can get."""
    for index in range(WARM_UP):
        assert f"missing{index}" not in container
        assert f"missing{index}" not in cursor
    for key in list(container.keys())[:2] * WARM_UP:
        container[key]
        cursor[key]


def assert_reads_as(container: Any, cursor: Any, expected: dict[Any, Any]) -> None:
    """Assert that every way to look up a key agrees with ``expected``, twice over."""
    for _ in range(2):
        assert container.to_dict() == expected
        for key, value in expected.items():
            assert container[key] == value
            assert container.get(key) == value
            assert key in container
            assert key in cursor
            assert cursor[key].value == value
        for missing in ("missing", "k", 987654, None, 1.5):
            assert missing not in container
            assert container.get(missing, "default") == "default"
            with pytest.raises(KeyError):
                container[missing]
            with pytest.raises(KeyError):
                cursor[missing]
        warm(container, cursor)


def value_or_stale(handle: yamlrocks.YAMLRocksNode) -> Any:
    """Return the value a cursor reads, or ``"stale"`` when its entry is gone."""
    try:
        return handle.value
    except KeyError as error:
        assert "stale" in str(error)
        return "stale"


@pytest.mark.parametrize("size", SIZES)
@pytest.mark.parametrize("seed", range(4))
@pytest.mark.parametrize("nested", [False, True], ids=["root", "nested"])
def test_random_edits_never_mislead_a_lookup(size, seed, nested):
    """Random edits leave every lookup and every earlier handle on the right entry."""
    rng = random.Random(seed)
    doc = load("m:\n" + flat(size, "  ") if nested else flat(size))
    container = doc["m"] if nested else doc
    cursor = doc.node["m"] if nested else doc.node
    model: dict[str, Any] = {f"k{index}": index for index in range(size)}
    # Every handle taken so far, with the entry it stands for. An entry is a
    # list, so deleting and adding a key again gives another one.
    entries = {key: [value] for key, value in model.items()}
    handles = [(cursor[key], entry) for key, entry in entries.items()]
    fresh = 0

    for step in range(40):
        warm(container, cursor)
        key = rng.choice(list(model))
        action = rng.choice(
            ["set", "node", "delete", "add", "again", "before", "comment"]
        )
        if action == "set":
            container[key] = model[key] = entries[key][0] = f"set{step}"
        elif action == "node":
            cursor[key].value = model[key] = entries[key][0] = f"node{step}"
        elif action == "comment":
            cursor[key].comment = f"note {step}"
        elif action == "add":
            fresh += 1
            container[f"new{fresh}"] = model[f"new{fresh}"] = step
            entries[f"new{fresh}"] = [step]
            handles.append((cursor[f"new{fresh}"], entries[f"new{fresh}"]))
        elif action == "before":
            fresh += 1
            container.insert(f"new{fresh}", step, before=key)
            model[f"new{fresh}"] = step
            entries[f"new{fresh}"] = [step]
            handles.append((cursor[f"new{fresh}"], entries[f"new{fresh}"]))
        elif len(model) > 3:
            del container[key]
            del model[key]
            entries.pop(key)[0] = "stale"
            if action == "again":
                container[key] = model[key] = f"again{step}"
                entries[key] = [f"again{step}"]
                handles.append((cursor[key], entries[key]))

        for handle, entry in handles:
            assert value_or_stale(handle) == entry[0], (step, action, key)
        assert container.to_dict() == model
        for present, value in model.items():
            assert container[present] == value, (step, action, key)

    assert_reads_as(container, cursor, model)
    text = doc.to_yaml()
    reloaded = yamlrocks.loads(text)
    assert (reloaded["m"] if nested else reloaded) == model


@pytest.mark.parametrize("size", SIZES)
def test_a_renamed_key_is_found_under_its_new_name_only(size):
    """Renaming a key through its key node moves the lookup, and the old handle is stale."""
    doc = load("&a first: 0\n" + flat(size))
    warm(doc, doc.node)
    old = doc.node["first"]
    later = doc.node["k3"]
    doc.anchors["a"][0].value = "renamed"

    assert "first" not in doc
    assert doc["renamed"] == 0
    assert value_or_stale(old) == "stale"
    assert later.value == 3
    assert_reads_as(
        doc, doc.node, {"renamed": 0} | {f"k{index}": index for index in range(size)}
    )


@pytest.mark.parametrize("size", SIZES)
def test_views_and_cursors_follow_their_entry_past_a_delete(size):
    """Views and cursors below entries an edit moved stay on those entries."""
    doc = load("".join(f"k{index}: {{a: {index}}}\n" for index in range(size)))
    warm(doc, doc.node)
    views = [doc[f"k{index}"] for index in range(size)]
    leaves = [doc.node[f"k{index}"]["a"] for index in range(size)]
    lines = [leaf.line for leaf in leaves]
    del doc["k0"]
    del doc["k2"]

    for index in range(size):
        if index in (0, 2):
            with pytest.raises(KeyError, match="stale view"):
                views[index]["a"]
            assert value_or_stale(leaves[index]) == "stale"
            continue
        assert views[index]["a"] == index
        assert views[index].node["a"].value == index
        assert leaves[index].line == lines[index]
        views[index]["a"] = -index
        assert leaves[index].value == -index
        assert doc[f"k{index}"]["a"] == -index


@pytest.mark.parametrize("size", SIZES)
def test_replacing_the_mapping_itself_drops_what_was_known_of_it(size):
    """Lookups in a mapping put in the place of another see only the new one."""
    doc = load("m:\n" + flat(size, "  "))
    view, cursor = doc["m"], doc.node["m"]
    warm(view, cursor)
    entry = cursor["k1"]
    replacement = {f"k{index}": f"new{index}" for index in range(1, size + 3)}
    doc["m"] = replacement

    assert value_or_stale(entry) == "stale"
    assert_reads_as(view, cursor, replacement)


@pytest.mark.parametrize("size", SIZES)
@pytest.mark.parametrize(
    "merge", ["<<: *b", "<<: [*o, *b]", "<<: [{x: 1}, *b]"], ids=["one", "list", "mix"]
)
@pytest.mark.parametrize("own", [1, 100])
def test_edits_around_a_merge_never_mislead_a_lookup(size, merge, own):
    """A merged mapping reads right after edits to it, and to what it merges."""
    doc = load(
        "other: &o {o0: other}\n"
        f"base: &b\n{flat(size, '  ')}"
        f"m:\n  {merge}\n{flat(own, '  ', 'own')}"
    )
    view, cursor = doc["m"], doc.node["m"]

    def check() -> None:
        assert_reads_as(view, cursor, yamlrocks.loads(doc.to_yaml())["m"])

    check()
    merged = cursor["k3"]
    with pytest.raises(ValueError, match="merge key"):
        merged.value = "refused"

    doc["base"]["k3"] = "in the base"
    assert view["k3"] == "in the base"
    assert merged.value == "in the base"
    check()

    del doc["base"]["k1"]
    assert "k1" not in view
    assert merged.value == "in the base"
    check()

    view["k3"] = "override"
    assert view["k3"] == "override"
    assert merged.value == "in the base"
    check()

    del view["k3"]
    assert view["k3"] == "in the base"
    check()

    doc["base"]["added"] = "late"
    assert view["added"] == "late"
    check()

    del view["<<"]
    assert "k3" not in view
    assert view.to_dict() == {f"own{index}": index for index in range(own)}
    check()


@pytest.mark.parametrize("size", SIZES)
def test_a_merged_view_is_stale_once_the_mapping_overrides_it(size):
    """A view through a merge stops reading once the mapping has the key itself."""
    base = "".join(f"  k{index}: {{a: {index}}}\n" for index in range(size))
    doc = load(f"base: &b\n{base}m:\n  <<: *b\n{flat(size, '  ', 'own')}")
    mapping = doc["m"]
    warm(mapping, doc.node["m"])
    views = {index: mapping[f"k{index}"] for index in range(size)}
    for _ in range(WARM_UP):
        assert [view["a"] for view in views.values()] == list(views)

    mapping["k2"] = {"a": "own"}
    with pytest.raises(KeyError, match="stale view"):
        views[2]["a"]
    assert mapping["k2"]["a"] == "own"
    assert views[3]["a"] == 3


@pytest.mark.parametrize("size", SIZES)
def test_the_last_repeat_of_a_key_wins(size):
    """A repeated key reads as its last entry, also once an edit removes them all."""
    doc = load(flat(size) + "k1: again\nk2: twice\nk2: thrice\n")
    expected = {f"k{index}": index for index in range(size)}
    expected |= {"k1": "again", "k2": "thrice"}
    assert_reads_as(doc, doc.node, expected)

    first = doc.node["k3"]
    del doc["k2"]
    del expected["k2"]
    assert first.value == 3
    assert_reads_as(doc, doc.node, expected)


@pytest.mark.parametrize("size", SIZES)
def test_keys_match_by_the_value_they_read_as(size):
    """An index tells keys apart by value, as a scan does: `"1"` is not `1`."""
    doc = load(
        "'1': text\n1: int\n2.0: float\n0x3: hex\ntrue: 'yes'\n~: empty\n1.5: half\n"
        "18446744073709551616: big\n" + flat(size)
    )
    warm(doc, doc.node)
    assert doc["1"] == "text"
    assert doc[2] == "float"
    assert doc[3] == doc[3.0] == "hex"
    assert doc[None] == "empty"
    assert doc[1.5] == "half"
    assert doc[2**64] == "big"
    # `true` and `1` are one key, and the last one wins, as in a `dict`.
    assert doc[1] == doc[True] == "yes"
    for missing in ("true", "~", "2", "0x3", 0, float("nan"), 2**64 + 1):
        assert missing not in doc

    doc = load("yes: 1\n" + flat(size), yamlrocks.OPT_YAML_1_1)
    warm(doc, doc.node)
    assert doc[True] == 1
    assert "yes" not in doc


@pytest.mark.parametrize("size", SIZES)
def test_alias_keys_follow_their_definition(size):
    """An alias key is found by what its definition reads as now."""
    names = "".join(f"  - &a{index} k{index}\n" for index in range(size))
    aliases = "".join(f"  *a{index} : {index}\n" for index in range(size))
    doc = load(f"names:\n{names}m:\n{aliases}")
    view, cursor = doc["m"], doc.node["m"]
    expected = {f"k{index}": index for index in range(size)}
    assert_reads_as(view, cursor, expected)

    second, third = cursor["k2"], cursor["k3"]
    doc["names"][2] = "renamed"
    del expected["k2"]
    expected["renamed"] = 2
    assert "k2" not in view
    assert view["renamed"] == 2
    assert value_or_stale(second) == "stale"
    assert third.value == 3
    assert_reads_as(view, cursor, expected)


@pytest.mark.parametrize("size", SIZES)
def test_alias_values_follow_edits_of_anchors(size):
    """An alias value reads its definition as it is now, whatever was indexed before."""
    doc = load(
        "x: &x 1\n" + "".join(f"k{index}: *x\n" for index in range(size)) + "y: &y 2\n"
    )
    warm(doc, doc.node)
    assert {doc[f"k{index}"] for index in range(size)} == {1}
    doc["x"] = 5
    assert {doc[f"k{index}"] for index in range(size)} == {5}

    doc["z"] = 0
    doc.node["z"].make_alias("y")
    assert doc["z"] == 2
    doc.node["k1"].detach().value = "own"
    assert doc["k1"] == "own"
    assert doc["k2"] == 5


@pytest.mark.parametrize("size", SIZES)
def test_each_document_of_a_stream_has_its_own_index(size):
    """Documents of one stream never answer for each other, or for a deleted one."""
    streams = "".join(
        f"---\nx: &x {number}\n"
        + "".join(f"k{index}: {number * 1000 + index}\n" for index in range(size))
        + "alias: *x\n"
        for number in range(3)
    )
    doc = load(streams)
    for number in range(3):
        warm(doc[number], doc[number].node)
        assert doc[number]["k4"] == number * 1000 + 4
        assert doc[number]["alias"] == number

    stale = doc[1]
    del doc[0]
    with pytest.raises(KeyError, match="stale view"):
        stale["k4"]
    for position, number in enumerate((1, 2)):
        warm(doc[position], doc[position].node)
        assert doc[position]["k4"] == number * 1000 + 4
        assert doc[position]["alias"] == number


def test_included_content_is_looked_up_after_edits(tmp_path):
    """Lookups in an included mapping see edits, and the edits reach its file."""
    included = tmp_path / "included.yaml"
    included.write_text(flat(200))
    root = tmp_path / "root.yaml"
    root.write_text("m: !include included.yaml\n")
    doc = yamlrocks.load(root, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES)
    view, cursor = doc["m"], doc.node["m"]
    warm(view, cursor)
    last = cursor["k199"]
    del view["k0"]
    view["k5"] = "edited"

    expected = {f"k{index}": index for index in range(1, 200)} | {"k5": "edited"}
    assert last.value == 199
    assert_reads_as(view, cursor, expected)
    doc.save()
    assert yamlrocks.loads(included.read_text()) == expected


def test_a_handle_stays_on_its_copy_of_a_secret_merged_twice(tmp_path):
    """Two copies of one secret mapping merged side by side keep handles apart."""
    (tmp_path / "secrets.yaml").write_text("shared:\n  a: 1\n  b: 2\n")
    (tmp_path / "parts").mkdir()
    (tmp_path / "parts" / "one.yaml").write_text("!secret shared\n")
    (tmp_path / "parts" / "two.yaml").write_text("!secret shared\n")
    (tmp_path / "main.yaml").write_text("top: !include_dir_merge_named parts\n")
    document = yamlrocks.load(
        tmp_path / "main.yaml",
        option=yamlrocks.OPT_ROUND_TRIP
        | yamlrocks.OPT_INCLUDES
        | yamlrocks.OPT_SECRETS,
    )
    view, cursor = document["top"], document.node["top"]
    handle = cursor["a"]

    # The entry of each copy moves one place, which puts the handle's last
    # known position right between the two.
    view.insert("first", 0, before="a")
    view["a"] = 5

    assert handle.value == cursor["a"].value == view["a"] == 5


@pytest.mark.parametrize("merged", [1, 3])
def test_a_large_mapping_with_a_small_merge_is_looked_into_right(merged):
    """A large mapping with a few merged keys gives own, merged and missing keys."""
    base = ", ".join(f"m{index}: {-index}" for index in range(merged))
    document = load(f"base: &base {{{base}}}\nmain:\n  <<: *base\n{flat(200, '  ')}")
    view, cursor = document["main"], document.node["main"]

    for _ in range(3):
        warm(view, cursor)
        for index in range(merged):
            assert view[f"m{index}"] == cursor[f"m{index}"].value == -index
        assert view["k150"] == cursor["k150"].value == 150
        assert "m9" not in view
        # An own key now hides a merged one, and the index has to notice.
        view["m0"] = 7
        assert view["m0"] == cursor["m0"].value == 7
        del view["m0"]


def test_lookups_leave_the_text_alone():
    """A document looked into, however often, still emits byte for byte."""
    source = "# head\n" + flat(200) + "b: &b {q: 1}\nm: {<<: *b} # tail\n"
    doc = load(source)
    warm(doc, doc.node)
    warm(doc["m"], doc.node["m"])
    assert doc.to_yaml() == source.encode()


def test_locate_agrees_with_item_access():
    """`locate` finds own and merged keys of large mappings, before and after an edit."""
    doc = load(f"base: &b\n{flat(200, '  ')}m:\n  <<: *b\n  own: 1\n")
    for _ in range(2):
        for index in range(1, 200):
            assert doc.locate(["base", f"k{index}"]).value == index
            assert doc.locate(["m", f"k{index}"]).value == index
            assert doc.locate(["m", f"k{index}"]).line == index + 2
        assert doc.locate(["m", "missing"]) is None
        if "k0" in doc["base"]:
            del doc["base"]["k0"]
    assert doc.locate(["m", "k0"]) is None
