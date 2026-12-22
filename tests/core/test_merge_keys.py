"""YAML merge keys (``<<``), matching PyYAML/ruamel default behavior."""

from __future__ import annotations

import pytest

import yamlrocks


def test_simple_merge():
    """A merge key pulls all keys from the referenced anchor mapping."""
    src = b"base: &b\n  a: 1\n  b: 2\nderived:\n  <<: *b\n  c: 3\n"
    result = yamlrocks.loads(src)
    assert result["derived"] == {"a": 1, "b": 2, "c": 3}


def test_explicit_key_overrides_merge():
    """An explicit key takes precedence over a merged value."""
    src = b"base: &b\n  a: 1\n  b: 2\nderived:\n  <<: *b\n  b: 99\n"
    result = yamlrocks.loads(src)
    assert result["derived"]["b"] == 99
    assert result["derived"]["a"] == 1


def test_multiple_merge_sources():
    """A list of merge sources combines keys from every anchor."""
    src = b"a: &a {x: 1}\nb: &b {y: 2}\nc:\n  <<: [*a, *b]\n  z: 3\n"
    result = yamlrocks.loads(src)
    assert result["c"] == {"x": 1, "y": 2, "z": 3}


def test_earlier_merge_wins():
    """In a merge list, the earlier source wins on conflicting keys."""
    # In `<<: [*a, *b]`, *a is applied before *b, so *a wins on conflicts.
    src = b"a: &a {k: 1}\nb: &b {k: 2}\nc:\n  <<: [*a, *b]\n"
    result = yamlrocks.loads(src)
    assert result["c"]["k"] == 1


def test_nested_merge():
    """A merge key inside a nested mapping merges and keeps local keys."""
    src = (
        b"defaults: &d\n  timeout: 30\n  retries: 3\n"
        b"services:\n  web:\n    <<: *d\n    port: 80\n"
    )
    result = yamlrocks.loads(src)
    assert result["services"]["web"] == {"timeout": 30, "retries": 3, "port": 80}


def test_chained_merges_hold_every_link_and_alias_apart():
    """Anchors each merging the one before hold every link, and each alias is its own dict."""
    src = (
        "a: &a {x: 1}\n"
        "b: &b {<<: *a, y: 2}\n"
        "c: &c {<<: *b, z: 3, x: 0}\n"
        "d: {<<: *c}\n"
        "e: [*b, *b]\n"
    )
    result = yamlrocks.loads(src)
    assert result == {
        "a": {"x": 1},
        "b": {"x": 1, "y": 2},
        "c": {"x": 0, "y": 2, "z": 3},
        "d": {"x": 0, "y": 2, "z": 3},
        "e": [{"x": 1, "y": 2}, {"x": 1, "y": 2}],
    }

    # The merged anchor is shared while decoding, but not as Python objects.
    result["e"][0]["y"] = 99
    assert result["b"]["y"] == 2
    assert result["e"][1]["y"] == 2


def test_no_merge_key_unaffected():
    """A mapping without merge keys loads unchanged."""
    assert yamlrocks.loads(b"a: 1\nb: 2\n") == {"a": 1, "b": 2}


# -- Merge value that cannot be merged is preserved, not dropped ---------------


def test_merge_with_a_handled_tag_merges_the_handler_output():
    """A `<<` source under a handled tag merges the mapping its handler returns."""
    out = yamlrocks.loads(
        b"base:\n  existing: value\n  <<: !t foo\n",
        option=yamlrocks.OPT_YAML_1_1,
        tags={"!t": lambda v: {"merged": "yes"}},
    )["base"]
    assert out == {"existing": "value", "merged": "yes"}


def test_merge_with_a_handled_tag_merges_in_loads_all():
    """The handler output merges on the loads_all (multi-doc) path too."""
    out = yamlrocks.loads_all(
        b"base:\n  e: v\n  <<: !t x\n",
        option=yamlrocks.OPT_YAML_1_1,
        tags={"!t": lambda v: {"m": 1}},
    )[0]["base"]
    assert out == {"e": "v", "m": 1}


def test_plain_mapping_merge_still_works():
    """A normal mapping merge is unaffected by the preservation change."""
    out = yamlrocks.loads(
        b"base:\n  e: v\n  <<:\n    a: 1\n", option=yamlrocks.OPT_YAML_1_1
    )
    assert out["base"] == {"e": "v", "a": 1}


def test_empty_merge_value_is_dropped():
    """An empty `<<:` contributes nothing and leaves no `<<` key."""
    out = yamlrocks.loads(b"base:\n  a: 1\n  <<:\n", option=yamlrocks.OPT_YAML_1_1)
    assert out["base"] == {"a": 1}


def test_quoted_merge_key_is_a_literal_string_not_a_merge():
    """A *quoted* ``"<<"`` is an ordinary string key, never a merge directive, so
    its mapping value is kept rather than being merged into the parent."""
    out = yamlrocks.loads(b'obj:\n  "<<":\n    x: 1\n  y: 2\n')["obj"]
    assert out == {"<<": {"x": 1}, "y": 2}


def test_single_quoted_merge_key_is_a_literal_string():
    """The same holds for a single-quoted ``'<<'`` key."""
    out = yamlrocks.loads(b"obj:\n  '<<':\n    x: 1\n  y: 2\n")["obj"]
    assert out == {"<<": {"x": 1}, "y": 2}


def test_plain_merge_still_merges_after_the_quoted_fix():
    """A plain ``<<`` still merges, so the quoted-vs-plain distinction is exact."""
    out = yamlrocks.loads(b"base: &b\n  x: 1\nuse:\n  <<: *b\n  zz: 2\n")["use"]
    assert out == {"x": 1, "zz": 2}


def test_plain_merge_outside_key_position_is_the_literal_string():
    """A plain ``<<`` that is not a mapping key is just the string ``<<``."""
    assert yamlrocks.loads(b"k: <<\n") == {"k": "<<"}
    assert yamlrocks.loads(b"- <<\n") == ["<<"]


def test_merge_key_inside_a_complex_key_does_not_leak_to_tag_handler():
    """A ``<<`` nested in a complex (mapping) key is literal data: it stays the
    string ``<<`` and never surfaces the internal merge tag to a tag handler."""
    seen = []

    def handler(tag, value):
        seen.append((tag, value))
        return value

    out = yamlrocks.loads(b"{<<: 1}: v\n", tag_handler=handler)
    assert out == {(("<<", 1),): "v"}
    assert seen == []


def test_merge_applied_on_all_data_paths_not_just_fast(tmp_path):
    """`<<` merges must be applied on every path that returns DATA (annotated,
    includes, round-trip to_dict), matching the fast `loads()`. Round-trip
    `to_yaml()` still keeps `<<` literal for byte-for-byte fidelity."""
    src = b"d: &d\n  x: 1\no:\n  <<: *d\n  y: 9\n"
    expected = {"x": 1, "y": 9}
    assert yamlrocks.loads(src)["o"] == expected
    assert dict(yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED)["o"]) == expected
    assert (
        yamlrocks.loads(src, option=yamlrocks.OPT_INCLUDES, include_dir=tmp_path)["o"]
        == expected
    )
    doc = yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP)
    assert doc.to_dict()["o"] == expected
    # Fidelity: the emitted source still carries the literal merge key.
    assert doc.to_yaml() == src


def test_merge_via_include_is_applied_after_resolution(tmp_path):
    """`<<: !include base.yaml` merges the included mapping in, the Home Assistant
    packages pattern, instead of leaving a literal `<<` key."""
    (tmp_path / "base.yaml").write_bytes(b"x: 1\ny: 2\n")
    root = b"obj:\n  <<: !include base.yaml\n  y: 9\n"
    out = yamlrocks.loads(
        root, option=yamlrocks.OPT_INCLUDES, include_dir=str(tmp_path)
    )
    assert out == {"obj": {"x": 1, "y": 9}}


def test_quoted_merge_key_stays_literal_on_data_paths(tmp_path):
    """A quoted `"<<"` is a literal key, never a merge, on the AST paths too."""
    src = b'o:\n  "<<": 1\n'
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED)["o"] == {"<<": 1}
    assert yamlrocks.loads(src, option=yamlrocks.OPT_INCLUDES, include_dir=tmp_path)[
        "o"
    ] == {"<<": 1}


def test_merge_sequence_with_non_mergeable_element_keeps_only_leftover(tmp_path):
    """A `<<` sequence mixing a mapping and a non-mergeable element merges the
    mapping and keeps only the leftover under the literal `<<`, not the whole
    list, so the merged keys are not also duplicated. All data paths agree with
    the fast path (mirrors the fast `merge_into` leftover semantics)."""
    src = b"base: &b\n  x: 1\no:\n  <<: [*b, plain]\n"
    expected = {"x": 1, "<<": ["plain"]}
    assert yamlrocks.loads(src)["o"] == expected
    assert dict(yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED)["o"]) == expected
    assert (
        yamlrocks.loads(src, option=yamlrocks.OPT_INCLUDES, include_dir=tmp_path)["o"]
        == expected
    )
    assert (
        yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_dict()["o"] == expected
    )


@pytest.mark.parametrize(
    ("src", "order"),
    [
        # A `<<` expands at its own position; explicit keys keep their spot.
        (b"base: &b {x: 1}\nuse:\n  <<: *b\n  y: 2\n", ["x", "y"]),
        (b"base: &b {x: 1}\nuse:\n  y: 2\n  <<: *b\n", ["y", "x"]),
        # An explicit key overrides a merged one in place (keeps its position).
        (b"base: &b {x: 1, z: 9}\nuse:\n  z: 0\n  <<: *b\n  y: 2\n", ["z", "x", "y"]),
        # A list merge expands each source in order, at the `<<` position.
        (
            b"a: &a {p: 1}\nb: &b {q: 2}\nuse:\n  <<: [*a, *b]\n  r: 3\n",
            ["p", "q", "r"],
        ),
    ],
)
def test_merge_key_order_is_source_order_on_every_path(src, order):
    """Merged keys land at the `<<` position and explicit keys keep their written
    spot, and the fast, annotated, and round-trip paths all agree on that order
    (previously the fast path put explicit keys first, diverging from the others)."""
    fast = list(yamlrocks.loads(src)["use"].keys())
    annotated = list(dict(yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED)["use"]))
    round_trip = list(
        yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_dict()["use"].keys()
    )
    assert fast == annotated == round_trip == order


def test_duplicate_key_in_merge_source_uses_last_value():
    """A `<<` source mapping that repeats a key contributes that key's LAST value
    (the value it has as data), not the first, matching how the same anchor
    materializes on its own and every other path (and PyYAML). An explicit key in
    the target still wins over the merged one."""
    # `&a {x: 1, x: 2}` is `{x: 2}` as data, so merging it gives x = 2, not 1.
    assert yamlrocks.loads(b"a: &a {x: 1, x: 2}\nc:\n  <<: *a\n")["c"] == {"x": 2}
    # Block-style anchor with a repeated key behaves the same.
    assert yamlrocks.loads(b"a: &a\n  x: 1\n  x: 2\nc:\n  <<: *a\n")["c"] == {"x": 2}
    # An explicit target key still overrides the (deduped) merged value.
    assert yamlrocks.loads(b"a: &a {x: 1, x: 2}\nc:\n  x: 9\n  <<: *a\n")["c"] == {
        "x": 9
    }


def test_null_merge_value_is_dropped_on_every_path(tmp_path):
    """A null `<<` value (`<<: ~`, an empty `<<:`, or a null element of a merge
    list) contributes nothing and leaves no `<<` key, on every data path. The
    composer paths used to keep a literal `<<: None`, diverging from the fast
    path; they now agree."""
    for src, expected in [
        (b"base:\n  a: 1\n  <<: ~\n", {"a": 1}),
        (b"base:\n  a: 1\n  <<:\n", {"a": 1}),
        (b"a: &a {x: 1}\nbase:\n  <<: [*a, ~]\n", {"x": 1}),
    ]:
        assert yamlrocks.loads(src)["base"] == expected
        assert (
            dict(yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED)["base"])
            == expected
        )
        assert (
            yamlrocks.loads(src, option=yamlrocks.OPT_INCLUDES, include_dir=tmp_path)[
                "base"
            ]
            == expected
        )
        assert (
            yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_dict()["base"]
            == expected
        )


def test_repeated_unmergeable_merge_keys_collect_into_a_list(tmp_path):
    """A mapping may carry `<<` more than once (`<<: !include a` / `<<: !include
    b`). When the values are deferred (resolved by the host, not mergeable here),
    a Python dict cannot hold two `<<` slots, so both are kept under one `<<` as
    a list in document order, matching the `<<: [a, b]` sequence form. This lets
    a host like ESPHome run its own repeated-merge pass instead of silently
    losing all but one `<<`."""
    tags = {"!x": lambda v: f"<{v}>"}
    src = b"<<: !x a\n<<: !x b\n"
    expected = {"<<": ["<a>", "<b>"]}
    # All three tag-resolving paths collect identically: fast, annotated, and
    # the includes/tagged converter.
    assert yamlrocks.loads(src, tags=tags) == expected
    assert (
        dict(yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED, tags=tags))
        == expected
    )
    assert (
        yamlrocks.loads(
            src, option=yamlrocks.OPT_INCLUDES, include_dir=tmp_path, tags=tags
        )
        == expected
    )
    # The round-trip `to_dict()` path does not run the tag callback, so the
    # deferred values stay as their scalar text, but they still collect into one
    # list in document order.
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_dict() == {
        "<<": ["a", "b"]
    }
    # The sequence form already produced this shape and still does.
    assert yamlrocks.loads(b"<<: [!x a, !x b]\n", tags=tags) == expected
    # ESPHome's exact option combination (the reported case).
    esphome = (
        yamlrocks.OPT_ANNOTATED
        | yamlrocks.OPT_PYYAML_COMPAT
        | yamlrocks.OPT_ANNOTATE_NUMBERS
        | yamlrocks.OPT_DUPLICATE_KEYS_ERROR
    )
    assert dict(yamlrocks.loads(src, option=esphome, tags=tags)) == expected


def test_repeated_merge_flattens_a_preserved_sequence_one_level(tmp_path):
    """A `<<` sequence value meeting a later `<<` flattens into one list rather
    than nesting, so either order yields the same flat sequence, on every path."""
    tags = {"!x": lambda v: f"<{v}>"}
    flat = {"<<": ["<a>", "<b>", "<c>"]}
    for src in (b"<<: [!x a, !x b]\n<<: !x c\n", b"<<: !x a\n<<: [!x b, !x c]\n"):
        assert yamlrocks.loads(src, tags=tags) == flat
        assert (
            dict(yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED, tags=tags))
            == flat
        )
        assert (
            yamlrocks.loads(
                src, option=yamlrocks.OPT_INCLUDES, include_dir=tmp_path, tags=tags
            )
            == flat
        )


def test_explicit_quoted_merge_key_is_not_corrupted_by_a_deferred_merge(tmp_path):
    """A quoted `"<<"` is a literal string key, not a merge marker, so a deferred
    `<<` must never rewrite it into a collected sequence. The explicit data wins
    and the unmergeable merge is dropped (a dict holds one `<<`), whichever order
    they appear in, on every path."""
    tags = {"!x": lambda v: f"<{v}>"}
    expected = {"<<": "explicit"}
    for src in (b'"<<": explicit\n<<: !x a\n', b'<<: !x a\n"<<": explicit\n'):
        assert yamlrocks.loads(src, tags=tags) == expected
        assert (
            dict(yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED, tags=tags))
            == expected
        )
        assert (
            yamlrocks.loads(
                src, option=yamlrocks.OPT_INCLUDES, include_dir=tmp_path, tags=tags
            )
            == expected
        )
        assert (
            yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_dict() == expected
        )


def test_repeated_merge_mixes_mergeable_and_deferred():
    """A mergeable `<<` (a plain mapping) still folds into the dict; only the
    deferred `<<` values are preserved, keeping document order."""
    tags = {"!x": lambda v: f"<{v}>"}
    assert yamlrocks.loads(b"<<: {p: 1}\n<<: !x b\n", tags=tags) == {
        "p": 1,
        "<<": "<b>",
    }
    assert yamlrocks.loads(b"<<: !x a\n<<: {p: 1}\n", tags=tags) == {
        "<<": "<a>",
        "p": 1,
    }


MERGE_TAG_DOCUMENTS = {
    "tagged-merge-key": ("!!merge <<: {a: 1}\nb: 2\n", {"a": 1, "b": 2}),
    "tag-decides-not-the-text": ("b: 2\n!!merge x: {a: 1}\n", {"b": 2, "a": 1}),
    "alias-source": ("base: &base {a: 1}\nuse:\n  !!merge <<: *base\n  b: 2\n", None),
    "quoted-is-a-string": ('"<<": {a: 1}\n', {"<<": {"a": 1}}),
    "alias-to-a-plain-merge-key": (
        "k: &m <<\n? *m\n: {a: 1}\n",
        {"k": "<<", "a": 1},
    ),
    "alias-to-a-tagged-merge-key": (
        "k: &m !!merge x\n? *m\n: {a: 1}\n",
        {"k": "<<", "a": 1},
    ),
    "alias-to-a-quoted-key-takes-the-slot": (
        'q: &q "<<"\n<<: first\n? *q\n: explicit\n<<: second\n',
        {"q": "<<", "<<": "explicit"},
    ),
    "tagged-collection-is-a-key": (
        "!!merge [x]: {a: 1}\nb: 2\n",
        {("x",): {"a": 1}, "b": 2},
    ),
}


@pytest.mark.parametrize("name", MERGE_TAG_DOCUMENTS)
def test_merge_tag_merges_under_yaml_1_2_on_every_load_path(name):
    """An explicit ``!!merge`` key merges under YAML 1.2, as a plain ``<<`` does."""
    src, expected = MERGE_TAG_DOCUMENTS[name]
    if expected is None:
        expected = {"base": {"a": 1}, "use": {"a": 1, "b": 2}}

    assert yamlrocks.loads(src) == expected
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_dict() == expected
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED) == expected


def test_merge_tag_merges_alike_under_both_schemas():
    """``!!merge`` reads the same with a ``%YAML 1.1`` directive and without one."""
    body = "!!merge <<: {a: 1}\nb: 2\n"

    assert yamlrocks.loads(body) == yamlrocks.loads("%YAML 1.1\n---\n" + body)


@pytest.mark.parametrize(
    "option",
    [0, yamlrocks.OPT_ANNOTATED, yamlrocks.OPT_ROUND_TRIP],
    ids=["loads", "annotated", "round_trip"],
)
@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (b"1: explicit\n<<: {1.0: merged}\n", {1: "explicit"}),
        (b"<<: {1.0: merged}\n1: explicit\n", {1: "explicit"}),
        (b"true: explicit\n<<: {1: merged}\n", {True: "explicit"}),
        (b"0: explicit\n<<: !t {false: merged}\n", {0: "explicit"}),
        (b'"1": text\n<<: {1: number}\n', {"1": "text", 1: "number"}),
        (
            b"9223372036854775808: explicit\n<<: !t {9223372036854775808.0: merged}\n",
            {2**63: "explicit"},
        ),
        (
            b"<<: {9223372036854775808.0: merged}\n9223372036854775808: explicit\n",
            {2.0**63: "explicit"},
        ),
        (
            b"-1e30: explicit\n<<: {-1000000000000000019884624838656: merged}\n",
            {-1e30: "explicit"},
        ),
    ],
    ids=[
        "int-then-float",
        "float-then-int",
        "bool-int",
        "tagged-source",
        "str-int",
        "big-int-then-float",
        "float-then-big-int",
        "big-float-then-int",
    ],
)
def test_explicit_key_wins_over_a_python_equal_merged_key(source, expected, option):
    """An explicit key keeps its value against a merged key Python calls equal to it."""
    loaded = yamlrocks.loads(source, option=option)
    if option == yamlrocks.OPT_ROUND_TRIP:
        loaded = loaded.to_dict()

    assert loaded == expected
    assert list(loaded.values()) == list(expected.values())


def test_python_equal_content_under_a_handled_tag_stays_two_keys():
    """Under a handled tag `true` and `1` stay apart, since the handler may tell them apart."""
    source = b"? !t [true]\n: explicit\n<<:\n  ? !t [1]\n  : merged\n"
    tags = {"!t": lambda value: type(value[0]).__name__}

    loaded = yamlrocks.loads(source, tags=tags)

    assert loaded == {"bool": "explicit", "int": "merged"}


# -- A tag handler on a merge source (D2) -------------------------------------


class Deferred:
    """A marker a handler returns for the host to resolve in its own merge pass."""

    def __init__(self, value: object) -> None:
        self.value = value

    def __eq__(self, other: object) -> bool:
        return isinstance(other, Deferred) and other.value == self.value

    def __hash__(self) -> int:
        return hash(repr(self.value))


def _load(value: object) -> object:
    """An `!include`-like handler: a mapping for `map`, a list for `list`, else a marker."""
    if value == "map":
        return {"a": "included", "x": 1}
    if value == "list":
        return [{"a": "first", "y": 1}, "kept", {"a": "second", "z": 2}]
    if value == "boom":
        raise ValueError("cannot include boom")
    if isinstance(value, dict):
        return {key.upper(): item for key, item in value.items()}
    return Deferred(value)


TAGS = {"!load": _load}


def _read(path: str, source: str, tmp_path, option: int = 0, **kwargs):
    """Load `source` through the read `path` names, with `option` on top."""
    if path == "loads":
        return yamlrocks.loads(source, option=option, **kwargs)
    if path == "loads_all":
        return yamlrocks.loads_all(source, option=option, **kwargs)[0]
    if path == "schema":
        return yamlrocks.loads(
            source, option=option, schema={"type": "object"}, **kwargs
        )
    if path == "annotated":
        return yamlrocks.loads(
            source, option=option | yamlrocks.OPT_ANNOTATED, **kwargs
        )
    if path == "annotated_all":
        return yamlrocks.loads_all(
            source, option=option | yamlrocks.OPT_ANNOTATED, **kwargs
        )[0]
    return yamlrocks.loads(
        source,
        option=option | yamlrocks.OPT_INCLUDES,
        include_dir=tmp_path,
        **kwargs,
    )


TAG_PATHS = ["loads", "loads_all", "schema", "annotated", "annotated_all", "includes"]
HANDLERS = {
    "tags": {"tags": TAGS},
    "tag_handler": {"tag_handler": lambda tag, value: _load(value)},
}


@pytest.mark.parametrize("handler", HANDLERS)
@pytest.mark.parametrize("path", TAG_PATHS)
@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (
            "m:\n  <<: !load map\n  a: written\n",
            {"m": {"a": "written", "x": 1}},
        ),
        (
            "base: &b !load map\nm:\n  <<: *b\n  y: 2\n",
            {"base": {"a": "included", "x": 1}, "m": {"a": "included", "x": 1, "y": 2}},
        ),
        (
            "m:\n  <<: [!load map, {a: later, w: 3}]\n",
            {"m": {"a": "included", "x": 1, "w": 3}},
        ),
        (
            "m:\n  <<: [{a: earlier}, [!load map]]\n",
            {"m": {"a": "earlier", "x": 1}},
        ),
        (
            "m:\n  <<: !load list\n",
            {"m": {"a": "first", "y": 1, "z": 2, "<<": ["kept"]}},
        ),
        (
            "m:\n  <<: !load {k: v}\n",
            {"m": {"K": "v"}},
        ),
        (
            "m:\n  <<: {<<: !load map, n: 1}\n  o: 2\n",
            {"m": {"a": "included", "x": 1, "n": 1, "o": 2}},
        ),
        (
            "m:\n  <<: !load deferred\n  a: 1\n",
            {"m": {"<<": Deferred("deferred"), "a": 1}},
        ),
        (
            "m:\n  <<: [!load one, {b: 2}, !load two]\n",
            {"m": {"b": 2, "<<": [Deferred("one"), Deferred("two")]}},
        ),
    ],
    ids=[
        "inline",
        "alias",
        "earlier-handled-source-wins",
        "nested-list",
        "list-of-mappings",
        "handler-on-a-mapping",
        "waiting-mapping-as-source",
        "marker-stays",
        "markers-collect",
    ],
)
def test_a_handled_merge_source_merges_what_its_handler_returns(
    source, expected, path, handler, tmp_path
):
    """A handler's mapping, or list of mappings, merges; anything else stays under `<<`."""
    loaded = _read(path, source, tmp_path, **HANDLERS[handler])

    assert loaded == expected
    assert [list(value) for value in loaded.values()] == [
        list(value) for value in expected.values()
    ]


@pytest.mark.parametrize("path", TAG_PATHS)
def test_a_marker_for_a_tag_resolved_later_stays_under_the_merge_key(path, tmp_path):
    """A host resolving `<<: !include {...}` itself finds its marker under `<<`."""
    tag = "!include" if path != "includes" else "!package"
    source = (
        "substitutions: {x: 7}\n"
        "content:\n"
        "  before: Content before\n"
        f"  <<: {tag} {{file: inc3.yaml, vars: {{y: 8}}}}\n"
        "  after: Content after\n"
    )

    def handler(tag_name: str, value: object) -> object:
        return Deferred(value) if tag_name == tag else value

    loaded = _read(path, source, tmp_path, tag_handler=handler)

    marker = Deferred({"file": "inc3.yaml", "vars": {"y": 8}})
    assert loaded["content"] == {
        "before": "Content before",
        "<<": marker,
        "after": "Content after",
    }
    assert list(loaded["content"]) == ["before", "<<", "after"]


@pytest.mark.parametrize("path", TAG_PATHS)
def test_a_raising_handler_on_a_merge_source_raises(path, tmp_path):
    """A handler raising on a merge source fails the load with its own error."""
    with pytest.raises(ValueError, match="cannot include boom"):
        _read(path, "m:\n  <<: !load boom\n", tmp_path, tags=TAGS)


@pytest.mark.parametrize("path", TAG_PATHS)
def test_passthrough_keeps_an_unresolved_merge_source_under_the_merge_key(
    path, tmp_path
):
    """Under passthrough a tag nothing resolves stays a `YAMLRocksTag` under `<<`; a registered one merges."""
    source = "m:\n  <<: [!other x, !load map, {b: 2}]\n"

    loaded = _read(
        path, source, tmp_path, option=yamlrocks.OPT_PASSTHROUGH_TAG, tags=TAGS
    )

    kept = loaded["m"].pop("<<")
    assert loaded["m"] == {"a": "included", "x": 1, "b": 2}
    assert isinstance(kept, list)
    assert [(tag.tag, tag.value) for tag in kept] == [("!other", "x")]


def test_a_handled_merge_source_runs_its_handler_once_per_alias():
    """Each place an alias merges a handled source runs the handler, as for any alias on loads."""
    calls = []

    def load(value):
        calls.append(value)
        return {"x": len(calls)}

    source = "b: &b !load v\nm: {<<: *b}\nn: {<<: *b}\n"
    loaded = yamlrocks.loads(source, tags={"!load": load})

    assert loaded == {"b": {"x": 1}, "m": {"x": 2}, "n": {"x": 3}}


def test_keys_from_a_handler_compare_as_the_dict_compares_them():
    """A merged key the handler made that Python calls equal to a written key loses to it."""
    source = "m:\n  1: written\n  <<: !load v\n"
    loaded = yamlrocks.loads(
        source, tags={"!load": lambda _: {1.0: "merged", 2: "new"}}
    )

    assert loaded == {"m": {1: "written", 2: "new"}}
    assert list(loaded["m"].values()) == ["written", "new"]


class _SpelledKey:
    """A key that Python calls equal to the text it spells."""

    def __init__(self, text: str) -> None:
        self.text = text

    def __hash__(self) -> int:
        return hash(self.text)

    def __eq__(self, other: object) -> bool:
        if isinstance(other, _SpelledKey):
            return other.text == self.text
        return other == self.text


@pytest.mark.parametrize(
    "option",
    [0, yamlrocks.OPT_ANNOTATED],
    ids=["loads", "annotated"],
)
def test_a_handler_key_equal_to_a_written_text_key_loses_to_it(option):
    """A merged object key that equals a written `str` key is that key, so the written value wins."""
    source = "m:\n  <<: !load v\n  a: written\n"
    loaded = yamlrocks.loads(
        source,
        option=option,
        tags={"!load": lambda _: {_SpelledKey("a"): "merged", "b": "new"}},
    )

    assert loaded == {"m": {"a": "written", "b": "new"}}
    assert [type(key) for key in loaded["m"]] == [_SpelledKey, str]


@pytest.mark.parametrize("path", TAG_PATHS)
@pytest.mark.parametrize("source", ["{<<: !load x, a: 1}", "{<<: [!load x, {a: 1}]}"])
def test_a_handler_returning_none_merges_nothing(source, path, tmp_path):
    """A handler's `None` merges nothing and leaves no `<<` key, like an empty `<<:`."""
    loaded = _read(path, source, tmp_path, tags={"!load": lambda _: None})

    assert loaded == {"a": 1}


# The paths that validate a schema next to running handlers.
_SCHEMA_OPTIONS = {"loads": 0, "annotated": yamlrocks.OPT_ANNOTATED}


@pytest.mark.parametrize("option", _SCHEMA_OPTIONS.values(), ids=_SCHEMA_OPTIONS)
def test_a_schema_sees_a_handled_merge_source_as_written(option):
    """Validation runs before the handlers, so the schema sees what is written under the tag."""
    source = "{<<: !load map, b: 2}"
    as_written = {
        "required": ["<<", "b"],
        "properties": {"<<": {"const": "map"}, "b": {}},
        "additionalProperties": False,
    }

    loaded = yamlrocks.loads(source, option=option, tags=TAGS, schema=as_written)
    assert loaded == {"a": "included", "x": 1, "b": 2}

    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(source, option=option, tags=TAGS, schema={"required": ["a"]})

    # A mapping under the tag is merged as it is written.
    source = "{<<: !load {written: 1}, b: 2}"
    written = {"required": ["written"], "properties": {"<<": False}}
    loaded = yamlrocks.loads(source, option=option, tags=TAGS, schema=written)
    assert "<<" not in loaded


@pytest.mark.parametrize("path", TAG_PATHS)
def test_an_error_hashing_a_key_after_a_leftover_is_raised(path, tmp_path):
    """A handler's key that fails to hash once raises that error, not only when it keeps failing."""

    class FailsOnce:
        failed = False

        def __hash__(self):
            if not self.failed:
                self.failed = True
                raise ValueError("no hash yet")
            return 1

    tags = {"!keep": lambda _: "kept", "!key": lambda _: FailsOnce()}

    with pytest.raises(ValueError, match="no hash yet"):
        _read(path, "{<<: !keep v, !key k: 1}", tmp_path, tags=tags)


@pytest.mark.parametrize("path", TAG_PATHS)
def test_handlers_run_for_merged_values_the_mapping_overrides(path, tmp_path):
    """Merging a handler's result reads every source first, so overridden values reach their handler."""
    seen = []
    tags = {"!see": seen.append, "!none": lambda _: None}
    source = "{x: 2, <<: {x: !see v}, <<: !none v}"

    assert _read(path, source, tmp_path, tags=tags) == {"x": 2}
    assert seen == ["v"]


@pytest.mark.parametrize("path", TAG_PATHS)
def test_leftovers_around_a_quoted_merge_key_a_handler_renames_collect(path, tmp_path):
    """A `"<<"` key its handler turns into another key leaves the leftovers' `<<` alone."""
    source = '{<<: x, !k "<<": 1, <<: z}'

    loaded = _read(path, source, tmp_path, tags={"!k": lambda _: "foo"})

    assert loaded == {"<<": ["x", "z"], "foo": 1}
    assert list(loaded) == ["<<", "foo"]


@pytest.mark.parametrize("path", TAG_PATHS)
def test_a_key_a_handler_turns_into_the_merge_key_text_is_data(path, tmp_path):
    """A key its handler turns into `"<<"` wins over the leftovers, and none joins its value."""
    source = "{<<: x, !k q: 1, <<: z}"

    loaded = _read(path, source, tmp_path, tags={"!k": lambda _: "<<"})

    assert loaded == {"<<": 1}


def _unhashable_key_text() -> str:
    """What Python says about a list as a `dict` key."""
    with pytest.raises(TypeError) as error:
        {}[[]] = None
    return str(error.value)


@pytest.mark.parametrize("path", TAG_PATHS)
@pytest.mark.parametrize("merge", ["<<: x", "<<: !load map"])
def test_an_unhashable_key_next_to_a_merge_raises_as_the_dict_does(
    merge, path, tmp_path
):
    """A handler's unhashable key is a decode error caused by what the `dict` raises, after leftovers too."""
    tags = {**TAGS, "!u": lambda _: []}

    with pytest.raises(yamlrocks.YAMLRocksDecodeError) as error:
        _read(path, f"{{{merge}, !u k: 1}}", tmp_path, tags=tags)

    assert str(error.value.__cause__) == _unhashable_key_text()


class _MeddlingKey:
    """A key equal to nothing that runs `meddle` when it is compared."""

    def __init__(self, meddle) -> None:
        self.meddle = meddle

    def __hash__(self) -> int:
        return hash("a")

    def __eq__(self, other: object) -> bool:
        self.meddle()
        return False


@pytest.mark.parametrize("path", TAG_PATHS)
@pytest.mark.parametrize("entries_after", [0, 2])
def test_a_source_changing_size_while_it_merges_raises(entries_after, path, tmp_path):
    """A key whose comparison grows the source it is in raises Python's own error."""
    merged: dict = {}
    merged[_MeddlingKey(lambda: merged.update({len(merged): 0}))] = 1
    merged.update({f"k{i}": i for i in range(entries_after)})

    with pytest.raises(RuntimeError, match="dictionary changed size during iteration"):
        _read(path, "{a: 1, <<: !load x}", tmp_path, tags={"!load": lambda _: merged})


@pytest.mark.parametrize("path", TAG_PATHS)
def test_a_source_swapping_keys_while_it_merges_ends(path, tmp_path):
    """A key whose comparison swaps another key of the source ends the merge without a panic."""
    merged: dict = {}

    def swap() -> None:
        merged.pop("k0", None)
        merged["new"] = 0

    merged["k0"] = 0
    merged[_MeddlingKey(swap)] = 1

    loaded = _read(
        path, "{a: 1, <<: !load x}", tmp_path, tags={"!load": lambda _: merged}
    )
    assert loaded["a"] == 1


@pytest.mark.parametrize("path", TAG_PATHS)
@pytest.mark.parametrize("change", ["grow", "clear"])
def test_a_source_list_changing_while_it_merges_ends(change, path, tmp_path):
    """A key whose comparison grows or empties the list merging it ends the merge."""
    sources: list = []
    meddle = sources.clear if change == "clear" else lambda: sources.append({"new": 0})
    sources += [{_MeddlingKey(meddle): 1}, {"b": 2}]

    loaded = _read(
        path, "{a: 1, <<: !load x}", tmp_path, tags={"!load": lambda _: sources}
    )

    assert ("b" in loaded) == (change == "grow")
    assert "new" not in loaded


# A collection key becomes a tuple, a mapping the tuple of its pairs, so these
# are one key to the `dict` though one is a mapping and the other a sequence.
SAME_TUPLE = [
    ("{}", "[]"),
    ("{a: 1}", "[[a, 1]]"),
    ("{a: 1, b: {c: 2}}", "[[a, 1], [b, [[c, 2]]]]"),
    ("[{}]", "[[]]"),
    ("{{}: 1}", "[[[], 1.0]]"),
]


@pytest.mark.parametrize("option", [0, yamlrocks.OPT_ROUND_TRIP], ids=["fast", "rt"])
@pytest.mark.parametrize(("mapping", "sequence"), SAME_TUPLE)
def test_a_mapping_key_and_the_sequence_of_its_pairs_merge_as_one_key(
    mapping, sequence, option
):
    """The mapping's own key wins over a merged one that is the same tuple."""
    for own, merged in [(mapping, sequence), (sequence, mapping)]:
        src = f"? {own}\n: own\n<<:\n  ? {merged}\n  : merged\n"
        result = yamlrocks.loads(src, option=option)
        if option:
            result = result.to_dict()

        assert list(result.values()) == ["own"], src


def test_a_mapping_key_and_a_sequence_key_under_a_handled_tag_merge_as_two():
    """A handler sees a mapping apart from a sequence, so what it makes of them can differ."""
    src = "? !kind {}\n: own\n<<:\n  ? !kind []\n  : merged\n"
    result = yamlrocks.loads(src, tags={"!kind": lambda value: type(value).__name__})
    assert list(result.values()) == ["own", "merged"]
