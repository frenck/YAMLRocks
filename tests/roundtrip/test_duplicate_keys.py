"""Round-trip handling of duplicate mapping keys.

YAML allows the same key twice in a mapping; the decoder keeps the last value
(last-wins), exactly as ``loads`` and a Python ``dict`` would. The round-trip
cursor presents that same logical mapping: reads, ``locate``, item access,
``keys``, ``len``, set, and delete all act on the effective (last) entry, while
the source structure is still preserved for re-emission. A duplicate key is
unusual (and rejected outright under ``OPT_DUPLICATE_KEYS_ERROR``), but when one
slips through, the cursor must not disagree with ``loads``.
"""

from __future__ import annotations

import re

import pytest

import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP
DUP = b"trigger: state\ntrigger: time\nname: app\n"


def test_loads_is_last_wins():
    """Baseline: the fast path keeps the last value of a duplicate key."""
    assert yamlrocks.loads(DUP) == {"trigger": "time", "name": "app"}


def test_read_resolves_to_the_last_occurrence():
    """Item access, the node cursor, and locate all read the effective value."""
    doc = yamlrocks.loads(DUP, option=RT)
    assert doc["trigger"] == "time"
    assert doc.node["trigger"].value == "time"
    assert doc.locate(["trigger"]).value == "time"


def test_locate_points_at_the_last_occurrence_position():
    """The located node's position is the effective (second) entry, not the first."""
    node = yamlrocks.loads(DUP, option=RT).locate(["trigger"])
    assert (node.line, node.column) == (2, 10)  # the value 'time' on line 2


def test_dict_keys_and_len_collapse_duplicates():
    """to_dict, keys(), and len() present one logical entry per key."""
    doc = yamlrocks.loads(DUP, option=RT)
    assert doc.to_dict() == {"trigger": "time", "name": "app"}
    assert doc.keys() == ["trigger", "name"]
    assert len(doc) == 2  # not 3: the duplicate 'trigger' counts once


def test_set_updates_the_effective_entry():
    """Assigning a duplicate key updates its last occurrence and re-reads back."""
    doc = yamlrocks.loads(DUP, option=RT)
    doc["trigger"] = "webhook"
    assert doc["trigger"] == "webhook"
    assert yamlrocks.loads(doc.to_yaml())["trigger"] == "webhook"


def test_delete_removes_every_occurrence():
    """Deleting a duplicate key removes it entirely (no shadowed entry resurfaces)."""
    doc = yamlrocks.loads(DUP, option=RT)
    del doc["trigger"]
    assert "trigger" not in doc
    assert doc.to_dict() == {"name": "app"}
    assert yamlrocks.loads(doc.to_yaml()) == {"name": "app"}


def test_keys_that_resolve_equal_collapse_like_to_dict():
    """Keys spelled differently but resolving equal (yes/true under 1.1) collapse."""
    y11 = RT | yamlrocks.OPT_YAML_1_1
    doc = yamlrocks.loads(b"yes: a\ntrue: b\n", option=y11)
    assert doc.to_dict() == {True: "b"}
    assert doc.keys() == [True]  # not [True, True]
    assert len(doc) == 1
    assert doc[True] == "b"


def test_delete_matches_by_resolved_key():
    """del uses the resolved key, like read/set: del doc[True] removes a yes: entry."""
    doc = yamlrocks.loads(b"yes: a\nname: x\n", option=RT | yamlrocks.OPT_YAML_1_1)
    del doc[True]
    assert doc.to_dict() == {"name": "x"}


def test_unique_keys_are_unaffected():
    """A normal mapping (no duplicates) behaves exactly as before."""
    doc = yamlrocks.loads(b"a: 1\nb: 2\n", option=RT)
    assert doc.keys() == ["a", "b"]
    assert len(doc) == 2
    assert doc.locate(["b"]).value == 2


def test_duplicate_complex_key_error_names_the_key_as_yaml():
    """A repeated collection key is named in flow YAML in the round-trip error."""
    src = "? [1, {a: b}]\n: x\n? [1.0, {a: b}]\n: y\n"
    option = RT | yamlrocks.OPT_DUPLICATE_KEYS_ERROR
    with pytest.raises(
        yamlrocks.YAMLRocksDuplicateKeyError,
        match=r"^duplicate mapping key: \[1\.0, \{a: b\}\] at line 3",
    ):
        yamlrocks.loads(src, option=option)


def test_duplicate_alias_key_is_named_as_the_value_it_stands_for(caplog):
    """A repeated alias key is named by the value its anchor holds, as on the fast path."""
    src = "base: &k [x]\nm:\n  ? *k\n  : 1\n  ? *k\n  : 2\n"
    with caplog.at_level("WARNING", logger="yamlrocks"):
        yamlrocks.loads(src, option=RT | yamlrocks.OPT_DUPLICATE_KEYS_WARN)
    messages = [r.message for r in caplog.records]
    assert messages == [
        "duplicate mapping key '[x]' at line 5, column 5; keeping the last value"
    ]


@pytest.mark.parametrize(
    "option", [0, RT, yamlrocks.OPT_ANNOTATED], ids=["fast", "round-trip", "annotated"]
)
def test_empty_str_key_and_null_key_are_two_keys(option):
    """An empty ``!!str`` key and a null key are different keys on every path."""
    src = "? !!str\n: 1\n? ~\n: 2\n"
    yamlrocks.loads(src, option=option | yamlrocks.OPT_DUPLICATE_KEYS_ERROR)


@pytest.mark.parametrize(
    "option", [0, RT, yamlrocks.OPT_ANNOTATED], ids=["fast", "round-trip", "annotated"]
)
def test_duplicate_empty_str_key_is_named_as_an_empty_string(option):
    """A repeated empty ``!!str`` key is named as ``""`` on every path."""
    src = "? !!str\n: 1\n? !!str\n: 2\n"
    with pytest.raises(
        yamlrocks.YAMLRocksDuplicateKeyError, match=r'^duplicate mapping key: "" at'
    ):
        yamlrocks.loads(src, option=option | yamlrocks.OPT_DUPLICATE_KEYS_ERROR)


# One instant, spelled two ways.
TIMESTAMPS = "2001-12-15 02:59:43Z: 1\n2001-12-15T02:59:43+00:00: 2\n"


@pytest.mark.parametrize("option", [0, RT], ids=["fast", "round-trip"])
def test_two_spellings_of_one_timestamp_repeat_with_timestamps(option):
    """With OPT_TIMESTAMPS, two spellings of one instant are one key on both paths."""
    with pytest.raises(
        yamlrocks.YAMLRocksDuplicateKeyError,
        match=r"^duplicate mapping key: 2001-12-15T02:59:43\+00:00 at line 2",
    ):
        yamlrocks.loads(
            TIMESTAMPS,
            option=option
            | yamlrocks.OPT_TIMESTAMPS
            | yamlrocks.OPT_DUPLICATE_KEYS_ERROR,
        )


@pytest.mark.parametrize(
    "option", [0, RT, yamlrocks.OPT_ANNOTATED], ids=["fast", "round-trip", "annotated"]
)
def test_two_spellings_of_one_timestamp_repeat_under_pyyaml_compat(option):
    """Under OPT_PYYAML_COMPAT, two spellings of one instant are one key on every path."""
    with pytest.raises(
        yamlrocks.YAMLRocksDuplicateKeyError,
        match=r"^duplicate mapping key: 2001-12-15T02:59:43\+00:00 at line 2",
    ):
        yamlrocks.loads(
            TIMESTAMPS,
            option=option
            | yamlrocks.OPT_PYYAML_COMPAT
            | yamlrocks.OPT_DUPLICATE_KEYS_ERROR,
        )


def test_annotated_timestamps_stay_strings_and_do_not_repeat():
    """Annotated mode types timestamps by schema, so OPT_TIMESTAMPS alone keeps two keys."""
    option = (
        yamlrocks.OPT_ANNOTATED
        | yamlrocks.OPT_TIMESTAMPS
        | yamlrocks.OPT_DUPLICATE_KEYS_ERROR
    )
    assert len(yamlrocks.loads(TIMESTAMPS, option=option)) == 2


@pytest.mark.parametrize(
    "option", [0, RT, yamlrocks.OPT_ANNOTATED], ids=["fast", "round-trip", "annotated"]
)
def test_two_spellings_of_one_timestamp_are_two_keys_without_timestamps(option):
    """Without timestamp resolution, two spellings of one instant are two string keys."""
    yamlrocks.loads(TIMESTAMPS, option=option | yamlrocks.OPT_DUPLICATE_KEYS_ERROR)


# -- Alias keys ------------------------------------------------------------------
#
# An alias is the very node its anchor names, so an alias key repeats the key
# that anchor is on. Every path reads it that way, names it by its value, and
# places it where the repeat is written.

ALL_PATHS = pytest.mark.parametrize(
    "option", [0, RT, yamlrocks.OPT_ANNOTATED], ids=["fast", "round-trip", "annotated"]
)

ALIAS_REPEATS = [
    pytest.param("&k a: 1\n*k : 2\n", "a", 2, id="scalar"),
    pytest.param("&k [a]: 1\n*k : 2\n", "[a]", 2, id="sequence"),
    pytest.param("&k {a: b}: 1\n*k : 2\n", "{a: b}", 2, id="mapping"),
    pytest.param("&k a: 1\n[*k, b]: 2\n[a, b]: 3\n", "[a, b]", 3, id="inside-a-key"),
    pytest.param("v: &k [a]\n*k : 1\n[a]: 2\n", "[a]", 3, id="anchor-on-a-value"),
    pytest.param("&k a: 1\n&k b: 2\n*k : 3\n", "b", 3, id="redefined-anchor"),
    pytest.param("&k 1: a\n*k : b\n", "1", 2, id="integer"),
    pytest.param("&k '': 1\n*k : 2\n", '""', 2, id="empty-string"),
]


@ALL_PATHS
@pytest.mark.parametrize(("src", "name", "line"), ALIAS_REPEATS)
def test_alias_key_repeats_its_anchor(option, src, name, line):
    """An alias key repeating its anchor's key is rejected with the same message on every path."""
    with pytest.raises(
        yamlrocks.YAMLRocksDuplicateKeyError,
        match=rf"^duplicate mapping key: {re.escape(name)} at line {line}, column 1$",
    ):
        yamlrocks.loads(src, option=option | yamlrocks.OPT_DUPLICATE_KEYS_ERROR)


@ALL_PATHS
@pytest.mark.parametrize(("src", "name", "line"), ALIAS_REPEATS)
def test_alias_key_repeat_warns(option, src, name, line, caplog):
    """In warn mode, an alias key repeating its anchor's key logs the same warning on every path."""
    with caplog.at_level("WARNING", logger="yamlrocks"):
        yamlrocks.loads(src, option=option | yamlrocks.OPT_DUPLICATE_KEYS_WARN)
    assert [record.message for record in caplog.records] == [
        f"duplicate mapping key '{name}' at line {line}, column 1; keeping the last value"
    ]


@ALL_PATHS
@pytest.mark.parametrize(
    "src",
    ["? &k [a]\n: 1\n? *k\n: 2\n", "? &k {a: b}\n: 1\n? *k\n: 2\n"],
    ids=["sequence", "mapping"],
)
def test_explicit_alias_key_repeats_its_anchor(option, src):
    """An alias written as an explicit ``? *k`` key repeats its anchor's key on every path."""
    with pytest.raises(yamlrocks.YAMLRocksDuplicateKeyError, match=r" at line 3, "):
        yamlrocks.loads(src, option=option | yamlrocks.OPT_DUPLICATE_KEYS_ERROR)


@ALL_PATHS
@pytest.mark.parametrize(
    "src",
    [
        pytest.param("&k a: 1\n&j b: 2\nm:\n  *k : 3\n", id="another-mapping"),
        pytest.param(
            "&k [a]: 1\n&j [b]: 2\nm:\n  *j : 3\n  *k : 4\n", id="two-anchors"
        ),
        pytest.param("a: &k [a, b]\n*k : 1\n", id="anchor-on-a-value"),
        pytest.param("&k a: 1\nm: &k b\n*k : 3\n", id="redefined-on-a-value"),
        pytest.param("&k [a]: 1\n[*k]: 2\n", id="nested-in-a-key"),
        pytest.param("a: 1\nb: &k {<<: {c: 1}}\n*k : 2\n", id="merge-in-the-anchor"),
    ],
)
def test_alias_key_that_does_not_repeat_loads(option, src):
    """An alias key naming a value no other key holds is no repeat on any path."""
    yamlrocks.loads(src, option=option | yamlrocks.OPT_DUPLICATE_KEYS_ERROR)


@ALL_PATHS
def test_alias_key_repeat_follows_the_schema(option):
    """Whether an alias key repeats depends on how its anchor's scalar resolves."""
    src = "&k yes: a\ntrue: b\n*k : c\n"
    duplicates = option | yamlrocks.OPT_DUPLICATE_KEYS_ERROR

    # Under 1.2 `yes` is a string, so only the alias repeats it.
    with pytest.raises(
        yamlrocks.YAMLRocksDuplicateKeyError,
        match=r"^duplicate mapping key: yes at line 3, column 1$",
    ):
        yamlrocks.loads(src, option=duplicates)

    # Under 1.1 `yes` is `True`, so `true` already repeats it.
    with pytest.raises(
        yamlrocks.YAMLRocksDuplicateKeyError,
        match=r"^duplicate mapping key: true at line 2, column 1$",
    ):
        yamlrocks.loads(src, option=duplicates | yamlrocks.OPT_YAML_1_1)


@ALL_PATHS
def test_alias_key_resolves_in_its_own_document(option):
    """An alias key repeats its own document's definition, not an earlier document's."""
    # Read through the first document's anchor, `*k` would repeat `a` instead.
    src = "&k a: 1\n---\n&k b: 1\na: 2\n*k : 3\n"
    with pytest.raises(
        yamlrocks.YAMLRocksDuplicateKeyError,
        match=r"^duplicate mapping key: b at line 5, column 1$",
    ):
        yamlrocks.loads_all(src, option=option | yamlrocks.OPT_DUPLICATE_KEYS_ERROR)


@ALL_PATHS
def test_alias_key_repeats_inside_an_included_file(option, tmp_path):
    """An alias key in an included file repeats its anchor's key there too."""
    (tmp_path / "part.yaml").write_text("&k [a]: 1\n*k : 2\n")
    with pytest.raises(
        yamlrocks.YAMLRocksDuplicateKeyError,
        match=r"^duplicate mapping key: \[a\] at line 2, column 1$",
    ):
        yamlrocks.loads(
            "x: !include part.yaml\n",
            option=option | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_DUPLICATE_KEYS_ERROR,
            include_dir=str(tmp_path),
        )


@pytest.mark.parametrize(
    "option", [0, RT, yamlrocks.OPT_ANNOTATED], ids=["fast", "round-trip", "annotated"]
)
@pytest.mark.parametrize(
    ("first", "second"),
    [("{}", "[]"), ("[[a, 1]]", "{a: 1}"), ("[{a: {}}]", "[[[a, []]]]")],
)
def test_a_mapping_key_repeats_the_sequence_of_its_pairs(first, second, option):
    """Both are the same tuple in the ``dict``, so the second would replace the first."""
    src = f"? {first}\n: 1\n? {second}\n: 2\n"
    with pytest.raises(
        yamlrocks.YAMLRocksDuplicateKeyError,
        match=f"^duplicate mapping key: {re.escape(second)} at line 3",
    ):
        yamlrocks.loads(src, option=option | yamlrocks.OPT_DUPLICATE_KEYS_ERROR)


def test_a_mapping_key_and_a_sequence_key_under_a_handled_tag_are_two_keys():
    """A handler sees a mapping apart from a sequence, so neither repeats the other."""
    src = "? !kind {}\n: 1\n? !kind []\n: 2\n"
    result = yamlrocks.loads(
        src,
        option=yamlrocks.OPT_DUPLICATE_KEYS_ERROR,
        tags={"!kind": lambda value: type(value).__name__},
    )
    assert len(result) == 2
