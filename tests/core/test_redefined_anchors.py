"""A redefined anchor name: every alias means the nearest definition before it."""

from __future__ import annotations

from typing import Any

import pytest

import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

# Each document defines an anchor name more than once. Plain `loads` resolves
# them the way the YAML spec says, so it is the oracle for every other path.
REDEFINITION_DOCS = {
    "flat": "a: &x 1\nb: *x\nc: &x 2\nd: *x\n",
    "sequence": "- &x 1\n- *x\n- &x 2\n- *x\n",
    "nested": "a: &x 1\nn:\n  b: *x\n  c: &x 2\n  d: *x\ne: *x\n",
    "self_reference": "a: &x 1\nb: &x [*x]\nc: *x\n",
    "inner_alias_outlives_redefinition": "a: &x 1\ny: &y [*x]\nc: &x 2\nd: *y\ne: *x\n",
    "merge_key": "a: &x {k: 1}\nb: {<<: *x}\nc: &x {k: 2}\nd: {<<: *x}\n",
    "merge_list": "a: &x {k: 1}\nc: &x {j: 2}\nd:\n  <<: [*x]\n",
    "key_anchor": "&x a: 1\nb: *x\n&x c: 2\nd: *x\n",
    "key_before_value": "a: &x 1\nm: {&x b: *x}\n",
    "anchor_inside_expanded_alias": "p: &y [&x 1]\nq: &x 2\nr: [*y, *x]\n",
    "three_definitions": "a: &x 1\nb: &x 2\nc: &x 3\nd: *x\n",
    "mapping_values": "a: &x {k: 1}\nb: *x\nc: &x {k: 2}\nd: *x\n",
}

# Documents whose round-trip `walk` matches the plain value leaf for leaf. A
# merge key stays a literal `<<` step in `walk`, so those documents are left out.
WALKABLE = [name for name in REDEFINITION_DOCS if not name.startswith("merge")]


def _plain(value: Any) -> Any:
    """Turn a round-trip read result (a view or a plain value) into plain data."""
    return value.to_dict() if hasattr(value, "to_dict") else value


def _items(plain: Any) -> list[tuple[Any, Any]]:
    """The top-level `(key or index, value)` pairs of a plain document."""
    if isinstance(plain, dict):
        return list(plain.items())
    return list(enumerate(plain))


@pytest.mark.parametrize("name", REDEFINITION_DOCS)
def test_round_trip_to_dict_matches_loads(name: str) -> None:
    """The whole round-trip document converts to exactly what `loads` returns."""
    src = REDEFINITION_DOCS[name]
    assert yamlrocks.loads(src, option=RT).to_dict() == yamlrocks.loads(src)


@pytest.mark.parametrize("name", REDEFINITION_DOCS)
def test_round_trip_item_access_matches_loads(name: str) -> None:
    """Reading each top-level entry on its own resolves its aliases like `loads`."""
    src = REDEFINITION_DOCS[name]
    doc = yamlrocks.loads(src, option=RT)
    for key, expected in _items(yamlrocks.loads(src)):
        assert _plain(doc[key]) == expected, key
        assert _plain(doc.get(key, None)) == expected, key


@pytest.mark.parametrize("name", REDEFINITION_DOCS)
def test_cursor_value_matches_loads(name: str) -> None:
    """A node cursor's `value` resolves an alias to its nearest definition."""
    src = REDEFINITION_DOCS[name]
    doc = yamlrocks.loads(src, option=RT)
    for key, expected in _items(yamlrocks.loads(src)):
        assert doc.node[key].value == expected, key


@pytest.mark.parametrize("name", WALKABLE)
def test_walk_matches_loads(name: str) -> None:
    """Every leaf `walk` yields is the value `loads` holds at that path."""
    src = REDEFINITION_DOCS[name]
    plain = yamlrocks.loads(src)
    for path, value in yamlrocks.loads(src, option=RT).walk():
        expected = plain
        for step in path:
            expected = expected[step]
        assert value == expected, path


@pytest.mark.parametrize("name", REDEFINITION_DOCS)
def test_annotated_load_matches_loads(name: str) -> None:
    """The annotated load, which converts through the AST, matches `loads`."""
    src = REDEFINITION_DOCS[name]
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED) == yamlrocks.loads(src)


@pytest.mark.parametrize("name", REDEFINITION_DOCS)
def test_unmodified_document_reemits_byte_for_byte(name: str) -> None:
    """Resolving redefined anchors leaves the source text untouched."""
    src = REDEFINITION_DOCS[name]
    doc = yamlrocks.loads(src, option=RT)
    doc.to_dict()
    assert doc.to_yaml() == src.encode()


def test_edit_keeps_anchors_and_aliases_as_written() -> None:
    """Editing an unrelated value re-emits every anchor and alias unchanged."""
    doc = yamlrocks.loads("a: &x 1\nb: *x\nc: &x 2\nd: *x\ne: 0\n", option=RT)
    doc["e"] = 5
    assert doc.to_yaml() == b"a: &x 1\nb: *x\nc: &x 2\nd: *x\ne: 5\n"
    assert doc["d"] == 2


def test_alias_shares_identity_with_its_own_definition() -> None:
    """Each alias is the same object as its own definition, not the other one."""
    result = yamlrocks.loads(
        "a: &x [1]\nb: *x\nc: &x [2]\nd: *x\n", option=RT
    ).to_dict()
    assert result["b"] is result["a"]
    assert result["d"] is result["c"]


def test_cursor_target_is_the_nearest_definition() -> None:
    """`YAMLRocksNode.target` points at the definition the alias means."""
    doc = yamlrocks.loads("a: &x 1\nb: *x\nc: &x 2\nd: *x\n", option=RT)
    assert doc.node["b"].target.value == 1
    assert doc.node["d"].target.value == 2
    assert doc.node["d"].target.line == 3


def test_cursor_aliases_lists_only_the_definitions_own_aliases() -> None:
    """`YAMLRocksNode.aliases` leaves out aliases of a later redefinition."""
    doc = yamlrocks.loads("a: &x 1\nb: *x\nc: &x 2\nd: *x\ne: *x\n", option=RT)
    assert [alias.line for alias in doc.node["a"].aliases] == [2]
    assert [alias.line for alias in doc.node["c"].aliases] == [4, 5]


def test_cursor_indexes_through_an_alias_to_its_nearest_definition() -> None:
    """Indexing a cursor that sits on an alias follows it to the right mapping."""
    doc = yamlrocks.loads("a: &x {k: 1}\nb: *x\nc: &x {k: 2}\nd: *x\n", option=RT)
    assert doc.node["b"]["k"].value == 1
    assert doc.node["d"]["k"].value == 2
    assert "k" in doc.node["d"]


def test_detach_copies_the_nearest_definition() -> None:
    """`detach` replaces an alias with a copy of the definition it means."""
    doc = yamlrocks.loads("a: &x {k: 1}\nb: *x\nc: &x {k: 2}\nd: *x\n", option=RT)
    doc.node["d"].detach()
    assert doc.to_yaml() == b"a: &x {k: 1}\nb: *x\nc: &x {k: 2}\nd: {k: 2}\n"


def test_detach_keeps_an_inner_alias_on_its_own_definition() -> None:
    """A detached copy expands an inner alias to the definition before it."""
    doc = yamlrocks.loads("a: &x 1\ny: &y [*x]\nc: &x 2\nd: *y\n", option=RT)
    doc.node["d"].detach()
    assert doc.to_dict()["d"] == [1]


@pytest.mark.parametrize("option", [0, RT])
def test_schema_validates_the_nearest_definition(option: int) -> None:
    """Schema validation checks an alias as the definition it actually means."""
    schema = {"type": "object", "properties": {"d": {"maximum": 1}}}
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match=r"\$\.d"):
        yamlrocks.loads(
            "a: &x 1\nb: *x\nc: &x 2\nd: *x\n", option=option, schema=schema
        )

    ok = {"type": "object", "properties": {"b": {"maximum": 1}}}
    yamlrocks.loads("a: &x 1\nb: *x\nc: &x 2\nd: *x\n", option=option, schema=ok)


def test_schema_merges_the_nearest_definition() -> None:
    """Schema validation merges `<<: *x` from the definition before it."""
    schema = {
        "type": "object",
        "properties": {"d": {"type": "object", "properties": {"k": {"maximum": 1}}}},
    }
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match=r"\$\.d\.k"):
        yamlrocks.loads(REDEFINITION_DOCS["merge_key"], schema=schema)


def test_redefinition_does_not_leak_across_documents() -> None:
    """Each document of a stream resolves only against its own definitions."""
    src = "a: &x 1\nb: *x\nc: &x 2\nd: *x\n---\ne: &x 3\nf: *x\n"
    expected = yamlrocks.loads_all(src)
    docs = yamlrocks.loads_all(src, option=RT)
    assert [doc.to_dict() for doc in docs] == expected
    assert [_plain(doc["d" if i == 0 else "f"]) for i, doc in enumerate(docs)] == [2, 3]
    assert yamlrocks.loads(src, option=RT).to_dict() == expected
    assert yamlrocks.loads_all(src, option=yamlrocks.OPT_ANNOTATED) == expected


def test_include_load_resolves_the_nearest_definition(tmp_path: Any) -> None:
    """A round-trip include load resolves a redefined anchor like `loads`."""
    src = REDEFINITION_DOCS["flat"]
    path = tmp_path / "main.yaml"
    path.write_text(src)
    option = yamlrocks.OPT_INCLUDES | RT
    assert yamlrocks.load(path, option=option)["d"] == 2
    assert yamlrocks.load(path, option=yamlrocks.OPT_INCLUDES) == yamlrocks.loads(src)


def test_aliases_read_on_their_own_share_one_object() -> None:
    """Two aliases of a redefined anchor, read without it, are one object."""
    src = "a: &x [1]\nb: &x [2]\nc: [*x, *x]\n"
    first, second = yamlrocks.loads(src, option=RT)["c"].to_dict()
    assert first == [2]
    assert first is second


def test_annotated_aliases_before_their_key_share_one_object() -> None:
    """Aliases converted before the key they refer to are that key's one object."""
    src = "a: &x first\nm: {&x second: [*x, *x]}\nc: *x\n"
    data = yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED)
    (key,) = data["m"]
    first, second = data["m"][key]
    assert first is second
    assert first is key
    assert data["c"] is key


def test_annotated_tag_handler_runs_once_for_a_redefined_key() -> None:
    """A tagged key reached first through its aliases is handled once."""
    calls: list[Any] = []

    def handler(tag: str, value: Any) -> Any:
        calls.append(value)
        return value

    src = "a: &x first\nm: {&x !t second: [*x, *x]}\nc: *x\n"
    data = yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED, tag_handler=handler)
    assert data == {"a": "first", "m": {"second": ["second", "second"]}, "c": "second"}
    assert calls == ["second"]


def test_cursor_aliases_with_many_aliases_per_definition() -> None:
    """Each definition lists exactly its own aliases, in document order."""
    first = "".join(f"p{i}: *x\n" for i in range(50))
    second = "".join(f"q{i}: *x\n" for i in range(50))
    doc = yamlrocks.loads(f"a: &x 1\n{first}b: &x 2\n{second}", option=RT)
    assert [alias.line for alias in doc.node["a"].aliases] == list(range(2, 52))
    assert [alias.line for alias in doc.node["b"].aliases] == list(range(53, 103))


def test_included_file_does_not_take_over_the_parents_anchor(tmp_path: Any) -> None:
    """An anchor name reused in an included file stays inside that file."""
    (tmp_path / "sub.yaml").write_text("c: &x 2\nd: *x\n")
    path = tmp_path / "main.yaml"
    path.write_text("a: &x 1\nsub: !include sub.yaml\nb: *x\n")
    expected = {"a": 1, "sub": {"c": 2, "d": 2}, "b": 1}

    assert yamlrocks.load(path, option=yamlrocks.OPT_INCLUDES) == expected
    doc = yamlrocks.load(path, option=yamlrocks.OPT_INCLUDES | RT)
    assert doc.to_dict() == expected
    assert doc["b"] == 1
    assert doc["sub"]["d"] == 2
    assert doc.node["b"].target.value == 1
    assert doc.node["sub"]["d"].target.value == 2


def test_annotated_anchored_key_is_still_tag_handled_after_a_complex_key() -> None:
    """A complex key that aliases an anchored key does not replace its object."""
    calls: list[Any] = []

    def handler(tag: str, value: Any) -> Any:
        calls.append(value)
        return str(value).upper()

    src = "&x !t foo:\n  ? [*x]\n  : 1\nother: *x\n"
    data = yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED, tag_handler=handler)
    assert list(data) == ["FOO", "other"]
    assert data["other"] == "FOO"
    assert calls == ["foo"]


def test_definition_copied_into_an_expansion_keeps_its_identity() -> None:
    """A redefined anchor inside another anchor's copy is still one object."""
    src = "a: &x [1]\nb: &x [2]\ny: &y [*x]\nz: [*y, *x]\n"
    inner, direct = yamlrocks.loads(src, option=RT)["z"].to_dict()
    assert inner == [[2]]
    assert inner[0] is direct


def test_annotated_tag_handler_runs_once_for_a_definition_inside_a_copy() -> None:
    """A tagged definition reached through an outer alias and its own is handled once."""
    calls: list[Any] = []

    def handler(tag: str, value: Any) -> Any:
        calls.append(value)
        return f"{value}-{len(calls)}"

    src = "? &y [&x !t foo]\n: [*y, *x]\nlater: &x bar\n"
    data = yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED, tag_handler=handler)
    ((_, (through_y, direct)), _) = data.items()
    assert calls == ["foo"]
    assert through_y == ["foo-1"]
    assert direct == "foo-1"


@pytest.mark.parametrize(
    ("definition", "links", "expected"),
    [("[1]", 101, [1]), ("[*w]", 100, [1]), ("!!str", 101, "")],
    ids=["copy_is_the_cut", "cut_inside_the_copy", "tagged_empty_copy_is_the_cut"],
)
def test_copy_cut_short_by_the_alias_limit_is_not_shared(
    definition: str, links: int, expected: Any
) -> None:
    """A definition truncated deep in an alias chain still reads whole directly."""
    chain = "c0: &c0 [*x]\n" + "".join(
        f"c{i}: &c{i} [*c{i - 1}]\n" for i in range(1, links)
    )
    src = f"w: &w 1\nfirst: &x {definition}\n{chain}z: [*c{links - 1}, *x]\nlater: &x [2]\n"
    assert yamlrocks.loads(src)["z"][1] == expected
    _, direct = yamlrocks.loads(src, option=RT)["z"].to_dict()
    assert direct == expected


def test_an_unrelated_deep_chain_does_not_stop_sharing() -> None:
    """A chain past the alias limit elsewhere leaves other definitions shared."""
    chain = "c0: &c0 [1]\n" + "".join(
        f"c{i}: &c{i} [*c{i - 1}]\n" for i in range(1, 103)
    )
    src = f"a: &x [1]\nb: &x [2]\ny: &y [*x]\nz: [*y, *x, *x]\n{chain}"
    inner, first, second = yamlrocks.loads(src, option=RT)["z"].to_dict()
    assert first == [2]
    assert first is second
    assert inner[0] is first
