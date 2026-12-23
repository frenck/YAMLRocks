"""A tag is transparent to structure: tagged keys and merge sources.

A tag nothing handles is dropped, so a tagged collection used as a key, or as
a merge source, must read exactly as the untagged one does, on every load path.
The round-trip ``to_dict()`` is the reference.
"""

from __future__ import annotations

import threading
from typing import TYPE_CHECKING, Any

import pytest

import yamlrocks

if TYPE_CHECKING:
    from collections.abc import Callable


def _loads(source, option, _tmp_path, **kwargs):
    return yamlrocks.loads(source, option=option, **kwargs)


def _loads_all(source, option, _tmp_path, **kwargs):
    return yamlrocks.loads_all(source, option=option, **kwargs)[0]


def _annotated(source, option, _tmp_path, **kwargs):
    return yamlrocks.loads(source, option=option | yamlrocks.OPT_ANNOTATED, **kwargs)


def _annotated_all(source, option, _tmp_path, **kwargs):
    option |= yamlrocks.OPT_ANNOTATED
    return yamlrocks.loads_all(source, option=option, **kwargs)[0]


def _includes(source, option, tmp_path, **kwargs):
    option |= yamlrocks.OPT_INCLUDES
    return yamlrocks.loads(source, option=option, include_dir=str(tmp_path), **kwargs)


def _round_trip(source, option, _tmp_path, **kwargs):
    option |= yamlrocks.OPT_ROUND_TRIP
    return yamlrocks.loads(source, option=option, **kwargs).to_dict()


def _round_trip_all(source, option, _tmp_path, **kwargs):
    option |= yamlrocks.OPT_ROUND_TRIP
    return yamlrocks.loads_all(source, option=option, **kwargs)[0].to_dict()


# Each load path, as `load(source, option, tmp_path, **kwargs)`.
LOAD_PATHS: dict[str, Callable[..., Any]] = {
    "loads": _loads,
    "loads_all": _loads_all,
    "annotated": _annotated,
    "annotated_all": _annotated_all,
    "includes": _includes,
    "round_trip": _round_trip,
    "round_trip_all": _round_trip_all,
}

# The paths that build Python data with the data rules, so they honor
# `OPT_REJECT_COMPLEX_KEYS` and run tag handlers. A round-trip document keeps a
# complex key as written and runs no handler.
DATA_PATHS = [path for path in LOAD_PATHS if not path.startswith("round_trip")]

# Each tagged document, with what it loads as. The untagged spelling of each
# loads to the same value, which `test_tagged_reads_as_untagged` checks.
TAGGED_DOCUMENTS = {
    "sequence-key-through-an-alias": (
        "k: !t &x\n  - a\n? *x\n: v\n",
        "k: &x\n  - a\n? *x\n: v\n",
        {"k": ["a"], ("a",): "v"},
    ),
    "sequence-key": ("? !t [a]\n: v\n", "? [a]\n: v\n", {("a",): "v"}),
    "mapping-key": ("!t {a: 1}: v\n", "{a: 1}: v\n", {(("a", 1),): "v"}),
    "mapping-key-through-an-alias": (
        "k: &x !t {a: 1}\n? *x\n: v\n",
        "k: &x {a: 1}\n? *x\n: v\n",
        {"k": {"a": 1}, (("a", 1),): "v"},
    ),
    "verbatim-tag-key": (
        "? !<tag:example.com,2000:x> [a]\n: v\n",
        "? [a]\n: v\n",
        {("a",): "v"},
    ),
    "nested-tagged-keys": (
        "? [!t [a], !u {b: 1}]\n: v\n",
        "? [[a], {b: 1}]\n: v\n",
        {(("a",), (("b", 1),)): "v"},
    ),
    "merge-source": ("<<: !t\n  - {a: 1}\n", "<<:\n  - {a: 1}\n", {"a": 1}),
    "merge-source-through-an-alias": (
        "x: &m !t {a: 1}\ny:\n  <<: *m\n",
        "x: &m {a: 1}\ny:\n  <<: *m\n",
        {"x": {"a": 1}, "y": {"a": 1}},
    ),
    "merge-source-list": (
        "x: &m {b: 2}\ny:\n  <<: [!t {a: 1}, *m]\n",
        "x: &m {b: 2}\ny:\n  <<: [{a: 1}, *m]\n",
        {"x": {"b": 2}, "y": {"a": 1, "b": 2}},
    ),
    "verbatim-tag-merge-source": (
        "<<: !<tag:example.com,2000:x> {a: 1}\nb: 2\n",
        "<<: {a: 1}\nb: 2\n",
        {"a": 1, "b": 2},
    ),
    "merge-source-keeps-explicit-keys": (
        "<<: !t {a: 1, b: 1}\nb: 2\n",
        "<<: {a: 1, b: 1}\nb: 2\n",
        {"a": 1, "b": 2},
    ),
}


@pytest.mark.parametrize("path", LOAD_PATHS)
@pytest.mark.parametrize("name", TAGGED_DOCUMENTS)
def test_tagged_reads_as_untagged(name, path, tmp_path):
    """A tagged collection key or merge source loads as its untagged spelling."""
    tagged, untagged, expected = TAGGED_DOCUMENTS[name]
    load = LOAD_PATHS[path]

    assert load(tagged, 0, tmp_path) == expected
    assert load(untagged, 0, tmp_path) == expected


@pytest.mark.parametrize("path", DATA_PATHS)
@pytest.mark.parametrize(
    ("source", "collection", "line"),
    [
        ("? !t [a]\n: v\n", "a sequence", 1),
        ("!t {a: 1}: v\n", "a mapping", 1),
        ("k: !t &x\n  - a\n? *x\n: v\n", "a sequence", 3),
        ("? !<tag:example.com,2000:x> {a: 1}\n: v\n", "a mapping", 1),
        ("b: &b !t {x: 1}\nu:\n  <<: *b\n  ? !t [k]\n  : v\n", "a sequence", 4),
    ],
)
def test_reject_complex_keys_looks_through_a_tag(
    source, collection, line, path, tmp_path
):
    """`OPT_REJECT_COMPLEX_KEYS` rejects a tagged collection key as an untagged one."""
    with pytest.raises(yamlrocks.YAMLRocksComplexKeyError) as error:
        LOAD_PATHS[path](source, yamlrocks.OPT_REJECT_COMPLEX_KEYS, tmp_path)

    assert f"({collection} used as a key)" in str(error.value)
    assert error.value.line == line


@pytest.mark.parametrize("option", [0, yamlrocks.OPT_ANNOTATED])
def test_reject_complex_keys_ignores_what_a_handler_returns(option):
    """A tag handler turning a collection key into a hashable value is still rejected."""
    with pytest.raises(yamlrocks.YAMLRocksComplexKeyError):
        yamlrocks.loads(
            "? !t [a]\n: v\n",
            option=option | yamlrocks.OPT_REJECT_COMPLEX_KEYS,
            tag_handler=lambda _tag, value: tuple(value),
        )


@pytest.mark.parametrize("path", DATA_PATHS)
def test_reject_complex_keys_still_accepts_a_tagged_scalar_key(path, tmp_path):
    """A tagged scalar key and a tagged merge source pass the complex-key check."""
    source = "b: &b !t {x: 1}\nu:\n  !t k: v\n  <<: *b\n"

    loaded = LOAD_PATHS[path](source, yamlrocks.OPT_REJECT_COMPLEX_KEYS, tmp_path)

    assert loaded == {"b": {"x": 1}, "u": {"k": "v", "x": 1}}


@pytest.mark.parametrize("option", [0, yamlrocks.OPT_ANNOTATED])
def test_a_handled_merge_source_goes_to_its_handler(option):
    """A merge source under a tag a handler resolves reaches that handler unmerged."""
    seen = []

    def handler(tag, value):
        seen.append((tag, value))
        return tuple(value)

    loaded = yamlrocks.loads("<<: !t\n  - {a: 1}\n", option=option, tag_handler=handler)

    assert loaded == {"<<": ({"a": 1},)}
    assert seen == [("!t", [{"a": 1}])]


@pytest.mark.parametrize("option", [0, yamlrocks.OPT_ANNOTATED])
def test_only_the_registered_tag_is_kept_from_a_merge(option):
    """With a `tags` registry, an unregistered tag still merges and a registered one does not."""
    source = "x:\n  <<: !other {a: 1}\ny:\n  <<: !t {a: 1}\n"

    loaded = yamlrocks.loads(source, option=option, tags={"!t": lambda value: "seen"})

    assert loaded == {"x": {"a": 1}, "y": {"<<": "seen"}}


@pytest.mark.parametrize("path", DATA_PATHS)
@pytest.mark.parametrize(
    ("source", "expected"),
    [
        ("? !t [a, b]\n: v\n", {"['a', 'b']": "v"}),
        ("? !t {a: b}\n: v\n", {"{'a': 'b'}": "v"}),
        ("? [1, !t b]\n: v\n", {(1, "'b'"): "v"}),
        ("? {a: !t [b]}\n: v\n", {(("a", "['b']"),): "v"}),
        ("? !t [!t a]\n: v\n", {"[\"'a'\"]": "v"}),
        ("a: &a !t [b]\n? *a\n: v\n", {"a": "['b']", "['b']": "v"}),
        ("b:\n  <<: {? !t [a] : v}\n", {"b": {"['a']": "v"}}),
    ],
    ids=["sequence", "mapping", "scalar-in", "nested-in", "both", "alias", "merged"],
)
@pytest.mark.parametrize("as_registry", [True, False], ids=["registry", "handler"])
def test_a_handler_runs_on_and_in_a_collection_key(
    source, expected, as_registry, path, tmp_path
):
    """Every load path hands a tag on or inside a collection key to its handler."""
    handling = (
        {"tags": {"!t": repr}}
        if as_registry
        else {"tag_handler": lambda _tag, value: repr(value)}
    )

    assert LOAD_PATHS[path](source, 0, tmp_path, **handling) == expected


@pytest.mark.parametrize("path", DATA_PATHS)
def test_passthrough_wraps_a_tag_on_and_in_a_collection_key(path, tmp_path):
    """`OPT_PASSTHROUGH_TAG` keeps the tags of a collection key, so two stay two keys."""
    option = yamlrocks.OPT_PASSTHROUGH_TAG
    source = "? !a [1]\n: x\n? !b [1]\n: y\n? [!c 1]\n: z\n"

    tagged_a, tagged_b, (inner,) = LOAD_PATHS[path](source, option, tmp_path)

    assert [(key.tag, key.value) for key in (tagged_a, tagged_b)] == [
        ("!a", [1]),
        ("!b", [1]),
    ]
    assert inner.tag == "!c"


@pytest.mark.parametrize("path", DATA_PATHS)
@pytest.mark.parametrize("source", ["? !t [a]\n: v\n", "!t k: v\n"], ids=["seq", "str"])
def test_a_handler_making_an_unhashable_key_raises(source, path, tmp_path):
    """A key a handler turns into a `list` is a decode error, with Python's as its cause."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="not hashable") as raised:
        LOAD_PATHS[path](source, 0, tmp_path, tags={"!t": lambda value: [value]})

    assert isinstance(raised.value.__cause__, TypeError)


@pytest.mark.parametrize("path", DATA_PATHS)
@pytest.mark.parametrize("key", ["*last", "[*last]", "!vec {*last : x}"])
def test_a_handled_key_nested_past_the_limit_by_aliases_raises(key, path, tmp_path):
    """Aliases cannot nest a handled key past the limit, as hashing its tuples recurses."""
    chain = "a0: &a0 !vec [x]\n" + "".join(
        f"a{level}: &{'last' if level == 1000 else f'a{level}'} !vec [*a{level - 1}]\n"
        for level in range(1, 1001)
    )

    with pytest.raises(yamlrocks.YAMLRocksParseError, match="maximum nesting depth"):
        LOAD_PATHS[path](f"{chain}? {key}\n: 1\n", 0, tmp_path, tags={"!vec": tuple})


def _on_a_roomy_stack(load: Callable[[], Any]) -> Any:
    """What `load` returns, run on a thread with a 16 MB stack."""
    outcome: list[Any] = []
    previous = threading.stack_size(16 * 1024 * 1024)
    try:
        thread = threading.Thread(target=lambda: outcome.append(load()))
        thread.start()
        thread.join()
    finally:
        threading.stack_size(previous)

    return outcome[0]


@pytest.mark.parametrize("path", DATA_PATHS)
def test_a_handled_key_nested_up_to_the_limit_by_aliases_loads(path, tmp_path):
    """A handled key of exactly the nesting the parser reads still loads."""
    chain = "a0: &a0 !vec [x]\n" + "".join(
        f"a{level}: &a{level} !vec [*a{level - 1}]\n" for level in range(1, 999)
    )

    # A handler only runs on the thread's own stack, and the main thread of
    # Windows has too little of it for this depth.
    loaded = _on_a_roomy_stack(
        lambda: LOAD_PATHS[path](
            f"{chain}? *a998\n: 1\n", 0, tmp_path, tags={"!vec": tuple}
        )
    )

    assert len(loaded) == 1000


@pytest.mark.parametrize("path", ["annotated", "annotated_all", "includes"])
def test_a_key_inside_a_handled_key_is_charged_once(path, tmp_path):
    """Aliases in a key inside a handled key count once towards the alias budget."""
    # `a5` expands to 1.1 million nodes: five of them fit the budget of 10
    # million, ten do not.
    chain = "a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n" + "".join(
        f"a{level}: &a{level} [{', '.join([f'*a{level - 1}'] * 10)}]\n"
        for level in range(1, 6)
    )
    source = f"{chain}? !t {{? !t [*a5, *a5, *a5, *a5, *a5] : 1}}\n: 1\n"

    loaded = LOAD_PATHS[path](source, 0, tmp_path, tags={"!t": lambda _: "key"})

    assert loaded["key"] == 1


def test_a_handler_gets_annotated_objects_inside_a_key():
    """On an annotated load a handler sees where the part of a key it gets was written."""
    seen = []

    def keep(value):
        seen.append(value)
        return "key"

    loaded = yamlrocks.loads(
        "a: 1\n? [x, !t [b]]\n: v\n",
        option=yamlrocks.OPT_ANNOTATED,
        tags={"!t": keep},
    )

    assert loaded == {"a": 1, ("x", "key"): "v"}
    assert type(next(key for key in loaded if key != "a")[0]) is str
    (value,) = seen
    assert (value.__line__, value[0].__line__) == (2, 2)


def test_a_passed_through_collection_key_and_its_alias_are_one_key_when_annotated():
    """An anchored key and its alias are one object, so the later value wins."""
    source = "? &k !t [a]\n: 1\n? *k\n: 2\n"

    loaded = yamlrocks.loads(
        source, option=yamlrocks.OPT_ANNOTATED | yamlrocks.OPT_PASSTHROUGH_TAG
    )

    assert list(loaded.values()) == [2]


@pytest.mark.parametrize("path", DATA_PATHS)
def test_a_merge_stays_as_written_in_what_a_handler_gets_inside_a_key(path, tmp_path):
    """A `<<` merges in a value and not in a key, also when one anchor is used as both."""
    source = "a: &a {x: 1}\nb: &b {<<: *a}\n? !t [*b]\n: v\nc: !t [*b]\n"

    loaded = LOAD_PATHS[path](source, 0, tmp_path, tags={"!t": repr})

    assert loaded == {
        "a": {"x": 1},
        "b": {"x": 1},
        "[{'<<': {'x': 1}}]": "v",
        "c": "[{'x': 1}]",
    }


@pytest.mark.parametrize("path", LOAD_PATHS)
@pytest.mark.parametrize(
    "source", ["o:\n  k:\n- a\n", "o:\n  k: !t\n- a\n"], ids=["untagged", "tagged"]
)
def test_dedented_sequence_entry_names_the_entry(source, path, tmp_path):
    """A `-` entry dedented below an empty value is reported as a sequence entry, not a key."""
    with pytest.raises(yamlrocks.YAMLRocksParseError) as error:
        LOAD_PATHS[path](source, 0, tmp_path)

    assert str(error.value) == (
        "expected a mapping key, but found a '-' sequence entry at line 3, column 1"
    )


@pytest.mark.parametrize("path", LOAD_PATHS)
@pytest.mark.parametrize(
    ("source", "expected"),
    [
        ("o:\n  k:\n  - a\n", {"o": {"k": ["a"]}}),
        ("o:\n  k: !t\n  - a\n", {"o": {"k": ["a"]}}),
    ],
    ids=["untagged", "tagged"],
)
def test_sequence_entry_at_the_key_indent_is_the_value(
    source, expected, path, tmp_path
):
    """A `-` entry at the key's own indentation is still that key's sequence value."""
    assert LOAD_PATHS[path](source, 0, tmp_path) == expected


@pytest.mark.parametrize("path", LOAD_PATHS)
@pytest.mark.parametrize(
    ("source", "key", "line"),
    [
        ("? !t [a]\n: 1\n? [a]\n: 2\n", "[a]", 3),
        ("!t a: 1\na: 2\n", "a", 2),
        ("!<tag:example.com,2000:x> a: 1\na: 2\n", "a", 2),
    ],
    ids=["sequence", "scalar", "verbatim"],
)
def test_duplicate_keys_look_through_a_tag(source, key, line, path, tmp_path):
    """A key under a tag nothing handles repeats its untagged spelling."""
    with pytest.raises(yamlrocks.YAMLRocksDuplicateKeyError) as error:
        LOAD_PATHS[path](source, yamlrocks.OPT_DUPLICATE_KEYS_ERROR, tmp_path)

    assert f"duplicate mapping key: {key} at line {line}" in str(error.value)


# Keys that read as the string `<<` but are not merge directives, so a
# repeat is a duplicate.
LITERAL_MERGE_TEXT_KEYS = {
    "tagged": "!t <<: 1\n!t <<: 2\n",
    "quoted": '"<<": 1\n"<<": 2\n',
}


@pytest.mark.parametrize("path", LOAD_PATHS)
@pytest.mark.parametrize(
    "source", LITERAL_MERGE_TEXT_KEYS.values(), ids=LITERAL_MERGE_TEXT_KEYS
)
def test_a_repeated_literal_merge_text_key_is_a_duplicate(source, path, tmp_path):
    """A tagged or quoted `<<` is an ordinary key, so repeating it is a duplicate."""
    with pytest.raises(yamlrocks.YAMLRocksDuplicateKeyError):
        LOAD_PATHS[path](source, yamlrocks.OPT_DUPLICATE_KEYS_ERROR, tmp_path)


@pytest.mark.parametrize("path", LOAD_PATHS)
@pytest.mark.parametrize(
    "source", LITERAL_MERGE_TEXT_KEYS.values(), ids=LITERAL_MERGE_TEXT_KEYS
)
def test_a_repeated_literal_merge_text_key_warns(source, path, tmp_path, caplog):
    """In warn mode a repeated tagged or quoted `<<` logs a duplicate and keeps the last."""
    with caplog.at_level("WARNING", logger="yamlrocks"):
        loaded = LOAD_PATHS[path](source, yamlrocks.OPT_DUPLICATE_KEYS_WARN, tmp_path)

    assert loaded == {"<<": 2}
    assert any("duplicate mapping key" in record.message for record in caplog.records)


@pytest.mark.parametrize("path", LOAD_PATHS)
@pytest.mark.parametrize(
    "source",
    [
        "<<: {a: 1}\n<<: {b: 2}\n",
        "!!merge <<: {a: 1}\n<<: {b: 2}\n",
        "k: &m <<\n*m : {a: 1}\n<<: {b: 2}\n",
    ],
    ids=["plain", "merge-tag", "alias"],
)
def test_a_repeated_merge_directive_is_not_a_duplicate(source, path, tmp_path):
    """A mapping may repeat a merge directive, plain, `!!merge` or through an alias."""
    loaded = LOAD_PATHS[path](source, yamlrocks.OPT_DUPLICATE_KEYS_ERROR, tmp_path)

    assert loaded["a"] == 1
    assert loaded["b"] == 2


@pytest.mark.parametrize("path", LOAD_PATHS)
def test_duplicate_keys_keep_a_core_tag(path, tmp_path):
    """A core tag still decides the key: `!!str 1` and `1` are two keys."""
    option = yamlrocks.OPT_DUPLICATE_KEYS_ERROR

    loaded = LOAD_PATHS[path]("!!str 1: a\n1: b\n", option, tmp_path)

    assert loaded == {"1": "a", 1: "b"}


@pytest.mark.parametrize("path", DATA_PATHS)
@pytest.mark.parametrize(
    "handling",
    [{"tags": {"!t": lambda value: value}}, {"tag_handler": lambda _tag, value: value}],
    ids=["registry", "handler"],
)
def test_duplicate_keys_keep_a_handled_tag(handling, path, tmp_path):
    """A key under a tag a handler resolves is left to that handler, not called a repeat."""
    option = yamlrocks.OPT_DUPLICATE_KEYS_ERROR

    loaded = LOAD_PATHS[path]("!t a: 1\na: 2\n", option, tmp_path, **handling)

    assert loaded == {"a": 2}


def _keep_as_text(value: Any) -> str:
    """A handler that sees `1`, `1.0` and `true` as written, so they stay three keys."""
    return repr(value)


@pytest.mark.parametrize("path", DATA_PATHS)
@pytest.mark.parametrize(
    "source",
    [
        "? !t [1]\n: x\n? !t [1.0]\n: y\n",
        "? !t [1]\n: x\n? !t [true]\n: y\n",
        "? !t [-0.0]\n: x\n? !t [0.0]\n: y\n",
    ],
    ids=["int-and-float", "int-and-bool", "signed-zeros"],
)
def test_duplicate_keys_under_a_handled_tag_compare_by_type(source, path, tmp_path):
    """Under a handled tag, equal numbers of two types are two keys, not a repeat."""
    option = yamlrocks.OPT_DUPLICATE_KEYS_ERROR

    loaded = LOAD_PATHS[path](source, option, tmp_path, tags={"!t": _keep_as_text})

    assert list(loaded.values()) == ["x", "y"]


@pytest.mark.parametrize("path", DATA_PATHS)
def test_a_mapping_under_a_handled_tag_still_folds_its_own_keys(path, tmp_path):
    """A mapping inside a handled key folds its own keys as its `dict` will, so they repeat."""
    option = yamlrocks.OPT_DUPLICATE_KEYS_ERROR
    source = "? !t {1: a, 1.0: b}\n: x\n"

    with pytest.raises(yamlrocks.YAMLRocksDuplicateKeyError, match=r"1\.0"):
        LOAD_PATHS[path](source, option, tmp_path, tags={"!t": _keep_as_text})


@pytest.mark.parametrize("path", DATA_PATHS)
def test_duplicate_keys_under_a_handled_tag_repeat_by_value(path, tmp_path):
    """Under a handled tag, two spellings of one value of one type still repeat."""
    option = yamlrocks.OPT_DUPLICATE_KEYS_ERROR
    source = "? !t [1]\n: x\n? !t [0x1]\n: y\n"

    with pytest.raises(yamlrocks.YAMLRocksDuplicateKeyError, match="at line 3"):
        LOAD_PATHS[path](source, option, tmp_path, tags={"!t": _keep_as_text})


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        ("? !t [1]\n: x\n<<: {? !t [1.0] : y}\n", {"[1]": "x", "[1.0]": "y"}),
        ("? !t [1]\n: x\n<<: {? !t [true] : y}\n", {"[1]": "x", "[True]": "y"}),
        ("? !t [1]\n: x\n<<: {? !t [0x1] : y}\n", {"[1]": "x"}),
        ("? !t [-0.0]\n: x\n<<: {? !t [0.0] : y}\n", {"[-0.0]": "x", "[0.0]": "y"}),
    ],
    ids=["int-and-float", "int-and-bool", "one-value", "signed-zeros"],
)
def test_merge_compares_keys_under_a_handled_tag_as_the_duplicate_check(
    source, expected
):
    """A merge takes a key as new exactly when the duplicate check calls it no repeat."""
    assert yamlrocks.loads(source, tags={"!t": _keep_as_text}) == expected


def test_merge_compares_keys_before_the_handler_runs():
    """A merged key the handler output equals is still a new key, as for the duplicate check."""
    tags = {"!t": str.upper}
    source = "!t a: 2\n<<: {A: 1}\n"

    assert yamlrocks.loads(source, tags=tags) == {"A": 1}
    assert yamlrocks.loads(
        source, tags=tags, option=yamlrocks.OPT_DUPLICATE_KEYS_ERROR
    ) == {"A": 1}


@pytest.mark.parametrize("path", LOAD_PATHS)
@pytest.mark.parametrize(
    "source",
    [
        "b: &b {a: 1, c: 3}\nu:\n  !t a: 2\n  <<: *b\n",
        "b: &b {!t a: 1, c: 3}\nu:\n  a: 2\n  <<: *b\n",
    ],
    ids=["tagged-explicit-key", "tagged-merged-key"],
)
def test_explicit_key_wins_over_a_merged_one_through_a_tag(source, path, tmp_path):
    """An explicit key wins over a merged one when only a tag tells them apart."""
    loaded = LOAD_PATHS[path](source, 0, tmp_path)

    assert loaded["u"] == {"a": 2, "c": 3}


@pytest.mark.parametrize("path", LOAD_PATHS)
@pytest.mark.parametrize(
    "source",
    ["a: 1\n!t\n  - b\n", "a: 1\n&x\n  - b\n", "a: 1\n!t\n  b: c\n"],
    ids=["tagged-sequence", "anchored-sequence", "tagged-mapping"],
)
def test_block_collection_under_properties_in_key_position(source, path, tmp_path):
    """A block collection with properties of its own in key position keeps its message."""
    with pytest.raises(yamlrocks.YAMLRocksParseError) as error:
        LOAD_PATHS[path](source, 0, tmp_path)

    assert str(error.value) == (
        "a block collection cannot be a mapping key at line 3, column 3"
    )


class _TagKeyThatMustNotBeCompared:
    """A `tags` registry key that hashes like `!t` and fails the test if compared."""

    def __hash__(self):
        return hash("!t")

    def __eq__(self, other):
        msg = "the decoder ran a registry key's __eq__"
        raise AssertionError(msg)


@pytest.mark.parametrize("path", ["loads", "loads_all"])
def test_the_decoder_asks_the_registry_without_running_python_code(path, tmp_path):
    """The merge step asks the `tags` registry without calling a key's `__eq__`."""
    # A merged source never reaches the conversion, so only the decoder could
    # have asked about `!t` here. A non-`str` key names no tag.
    tags = {_TagKeyThatMustNotBeCompared(): str}

    loaded = LOAD_PATHS[path]("<<: !t {a: 1}\nb: 2\n", 0, tmp_path, tags=tags)

    assert loaded == {"a": 1, "b": 2}
