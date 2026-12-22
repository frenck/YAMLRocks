"""`%TAG` directives: a tag resolves by what it expands to, on every load path.

A `%TAG` directive can redefine what a handle expands to, so the same spelling
names different tags in different documents. The fast decoder behind plain
`loads` resolves a tag by its expansion; these tests hold every reader built
on the round-trip composer to the same answer, while the tag as written stays
as written in the tree and in the output.
"""

from __future__ import annotations

from typing import Any

import pytest

import reemit
import yamlrocks

# One document per handle form, each also covered by the differential below.
BANG_BANG_CUSTOM = "%TAG !! tag:example.com,2000:\n---\na: !!int 5\nb: !!str 7\n"
BANG_CORE = "%TAG ! tag:yaml.org,2002:\n---\na: !int 5\nb: !bool true\nc: !null ~\n"
NAMED_CORE = "%TAG !e! tag:yaml.org,2002:\n---\na: !e!int 5\nb: !e!float 1\n"
NAMED_CUSTOM = "%TAG !e! tag:example.com,2000:\n---\na: !e!int 5\n"
VERBATIM = "a: !<tag:yaml.org,2002:int> 5\nb: !<tag:example.com,2000:int> 6\n"

DOCUMENTS = [
    BANG_BANG_CUSTOM,
    BANG_CORE,
    NAMED_CORE,
    NAMED_CUSTOM,
    VERBATIM,
    "%TAG !! tag:example.com,2000:\n---\na: !!map {x: 1}\nb: !!seq [1]\n",
    "%TAG ! !local-\n---\na: !int 5\n",
    "%TAG !e! tag:yaml.org,2002:\n---\n!e!int 1: one\nk: &x !e!int 5\nl: *x\n",
    "%TAG !e! tag:yaml.org,2002:\n---\na: !e!str\nb: !e!null\n",
    "%TAG !e! tag:yaml.org,2002:\n---\n- !e!int 5\n- !e!bool false\n",
    "%TAG !e! tag:yaml.org,2002:\n--- !e!int 5\n",
    "%TAG !! tag:example.com,2000:\n--- !!int 5\n",
]

STREAMS = [
    # A handle is in scope for the one document its directive introduces.
    "%TAG !! tag:example.com,2000:\n--- !!int 5\n...\n--- !!int 6\n",
    "--- !!int 5\n...\n%TAG !! tag:example.com,2000:\n--- !!int 6\n",
    "%TAG !e! tag:yaml.org,2002:\n--- !e!int 5\n...\n"
    "%TAG !e! tag:example.com,2000:\n--- !e!int 6\n",
]


def typed(value: Any) -> Any:
    """Spell out `value` with its types, so `5`, `'5'` and `True` never compare equal."""
    if isinstance(value, yamlrocks.YAMLRocksTag):
        return ("tag", value.tag, typed(value.value))
    if isinstance(value, dict):
        return ("map", [(typed(key), typed(item)) for key, item in value.items()])
    if isinstance(value, list | tuple):
        return ("seq", [typed(item) for item in value])
    for kind in (bool, int, float, str):
        if isinstance(value, kind):
            return (kind.__name__, kind(value))
    return value


def handler(tag: str, value: Any) -> Any:
    """A tag handler that records the tag it was handed."""
    return ("handled", tag, value)


def composer_reads(src: str, tmp_path, **kwargs: Any) -> dict[str, Any]:
    """Every composer-based reading of `src`, by load path."""
    include_dir = str(tmp_path)
    return {
        "round_trip": yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_dict(),
        "annotated": yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED, **kwargs),
        "includes": yamlrocks.loads(
            src, option=yamlrocks.OPT_INCLUDES, include_dir=include_dir, **kwargs
        ),
        "secrets": yamlrocks.loads(
            src, option=yamlrocks.OPT_SECRETS, include_dir=include_dir, **kwargs
        ),
        "env_var": yamlrocks.loads(src, option=yamlrocks.OPT_ENV_VAR, **kwargs),
    }


@pytest.mark.parametrize("src", DOCUMENTS)
def test_every_composer_path_reads_like_loads(src, tmp_path):
    """Every composer-based load path reads a `%TAG` document as plain `loads` does."""
    expected = typed(yamlrocks.loads(src))

    for path, value in composer_reads(src, tmp_path).items():
        assert typed(value) == expected, path


@pytest.mark.parametrize("src", DOCUMENTS)
def test_tag_handler_sees_the_tag_loads_hands_it(src, tmp_path):
    """A tag handler on a composer path sees the same expanded tag as on `loads`."""
    expected = typed(yamlrocks.loads(src, tag_handler=handler))
    reads = composer_reads(src, tmp_path, tag_handler=handler)
    del reads["round_trip"]  # round trip takes no tag handler

    for path, value in reads.items():
        assert typed(value) == expected, path


@pytest.mark.parametrize("src", DOCUMENTS)
def test_passthrough_carries_the_tag_loads_carries(src, tmp_path):
    """OPT_PASSTHROUGH_TAG yields the same `YAMLRocksTag`s on a composer path as on `loads`."""
    passthrough = yamlrocks.OPT_PASSTHROUGH_TAG
    expected = typed(yamlrocks.loads(src, option=passthrough))

    for option in (yamlrocks.OPT_ANNOTATED, yamlrocks.OPT_SECRETS):
        include_dir = tmp_path if option & yamlrocks.OPT_SECRETS else None
        value = yamlrocks.loads(
            src, option=option | passthrough, include_dir=include_dir
        )
        assert typed(value) == expected, option


def test_tags_registry_is_keyed_by_the_expanded_tag():
    """A `tags` registry entry for the expanded tag applies on every load path."""
    tags = {"tag:example.com,2000:int": lambda value: ("registered", value)}
    expected = {"a": ("registered", "5"), "b": "7"}

    assert yamlrocks.loads(BANG_BANG_CUSTOM, tags=tags) == expected
    assert (
        yamlrocks.loads(BANG_BANG_CUSTOM, option=yamlrocks.OPT_ANNOTATED, tags=tags)
        == expected
    )


@pytest.mark.parametrize("src", STREAMS)
def test_each_document_resolves_by_its_own_directives(src):
    """In a stream, each document's tags resolve by that document's `%TAG` directives only."""
    expected = typed(yamlrocks.loads_all(src))
    round_trip = yamlrocks.loads_all(src, option=yamlrocks.OPT_ROUND_TRIP)

    assert typed([doc.to_dict() for doc in round_trip]) == expected
    assert typed(yamlrocks.loads_all(src, option=yamlrocks.OPT_ANNOTATED)) == expected
    assert (
        typed(yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_dict())
        == expected
    )


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        (BANG_BANG_CUSTOM, {"a": "5", "b": "7"}),
        (BANG_CORE, {"a": 5, "b": True, "c": None}),
        (NAMED_CORE, {"a": 5, "b": 1.0}),
        (NAMED_CUSTOM, {"a": "5"}),
    ],
)
def test_document_item_access_resolves_by_the_expansion(src, expected):
    """Item access and node values on a round-trip document resolve by the expanded tag."""
    doc = yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP)

    assert typed({key: doc[key] for key in expected}) == typed(expected)
    assert typed({key: doc.node[key].value for key in expected}) == typed(expected)
    assert typed(dict(doc.walk())) == typed(
        {(key,): value for key, value in expected.items()}
    )


def test_a_key_resolves_by_the_expansion():
    """A mapping key under a handle to the core namespace is the value it expands to."""
    doc = yamlrocks.loads(
        "%TAG !e! tag:yaml.org,2002:\n---\n!e!int 1: one\n",
        option=yamlrocks.OPT_ROUND_TRIP,
    )

    assert doc.to_dict() == {1: "one"}
    assert doc.get(1) == "one"
    assert doc.get("1") is None


def test_node_tag_keeps_the_written_spelling():
    """`node.tag` and the tree snapshot report the tag as written, not its expansion."""
    doc = yamlrocks.loads(NAMED_CORE, option=yamlrocks.OPT_ROUND_TRIP)

    assert doc.node["a"].tag == "!e!int"
    assert [value.tag for _, value in doc.to_tree().value] == ["!e!int", "!e!float"]


@pytest.mark.parametrize("src", DOCUMENTS + STREAMS)
def test_unmodified_document_reemits_byte_for_byte(src):
    """A `%TAG` document re-emits byte for byte when nothing was changed."""
    assert (
        yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_yaml() == src.encode()
    )


@pytest.mark.parametrize(
    "src", [BANG_BANG_CUSTOM, BANG_CORE, NAMED_CORE, NAMED_CUSTOM, VERBATIM]
)
def test_an_edit_leaves_tags_and_directives_alone(src):
    """Editing a `%TAG` document rewrites neither its directives nor its tags."""
    doc = yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP)
    doc["z"] = 1

    assert doc.to_yaml() == src.encode() + b"z: 1\n"


def test_a_replaced_value_keeps_its_tag_and_what_it_expands_to():
    """A value assigned over a tagged one keeps the tag, and reads by its expansion."""
    doc = yamlrocks.loads(NAMED_CORE, option=yamlrocks.OPT_ROUND_TRIP)
    doc["a"] = 7

    out = reemit.emit_both_ways(doc)
    assert out == NAMED_CORE.replace("!e!int 5", "!e!int 7").encode()
    assert typed(doc["a"]) == typed(7)
    assert typed(doc.to_dict()) == typed(yamlrocks.loads(out))


def test_schema_validation_checks_the_expanded_type():
    """Schema validation types a scalar by its expanded tag, as `loads` does."""
    schema = {"type": "object", "properties": {"a": {"type": "integer"}}}

    for option in (0, yamlrocks.OPT_ROUND_TRIP, yamlrocks.OPT_ANNOTATED):
        yamlrocks.loads(NAMED_CORE, option=option, schema=schema)
        with pytest.raises(yamlrocks.YAMLRocksSchemaError):
            yamlrocks.loads(BANG_BANG_CUSTOM, option=option, schema=schema)


def test_merge_key_under_a_named_handle_merges_under_1_1():
    """Under YAML 1.1, a key whose tag expands to the merge tag merges, as on `loads`."""
    src = "%YAML 1.1\n%TAG !e! tag:yaml.org,2002:\n---\nb: &b {x: 1}\na:\n  !e!merge <<: *b\n"
    expected = {"b": {"x": 1}, "a": {"x": 1}}

    assert yamlrocks.loads(src) == expected
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_dict() == expected
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED) == expected


def test_merge_tag_under_a_redefined_secondary_handle_is_a_plain_key():
    """Under YAML 1.1, `!!merge` whose handle a directive redefines is a plain key, as on `loads`."""
    src = "%YAML 1.1\n%TAG !! tag:example.com,2000:\n---\nb: &b {x: 1}\na:\n  !!merge <<: *b\n"
    expected = {"b": {"x": 1}, "a": {"<<": {"x": 1}}}

    assert yamlrocks.loads(src) == expected
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_dict() == expected
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED) == expected


def test_upgrade_reads_a_tag_by_its_expansion():
    """`upgrade` rewrites a 1.1 value whose tag expands to a core tag, keeping the tag."""
    src = "%YAML 1.1\n%TAG !e! tag:yaml.org,2002:\n---\na: !e!bool yes\n"

    assert yamlrocks.upgrade(src) == (
        b"%YAML 1.2\n%TAG !e! tag:yaml.org,2002:\n---\na: !e!bool true\n"
    )


@pytest.fixture
def include_dir(tmp_path):
    """A directory holding an included file with `%TAG` directives of its own."""
    (tmp_path / "child.yaml").write_text(
        "%TAG !e! tag:yaml.org,2002:\n---\nn: !e!int 5\nm: !!int 6\n"
    )
    (tmp_path / "secrets.yaml").write_text("password: hunter2\n")
    return tmp_path


def test_included_file_resolves_by_its_own_directives(include_dir):
    """An included file's tags resolve by its own `%TAG` directives, not its parent's."""
    src = "%TAG !! tag:example.com,2000:\n---\na: !include child.yaml\nb: !!int 1\n"
    child = yamlrocks.loads((include_dir / "child.yaml").read_text())
    expected = typed({"a": child, "b": "1"})

    for option in (0, yamlrocks.OPT_ROUND_TRIP, yamlrocks.OPT_ANNOTATED):
        result = yamlrocks.loads(
            src, option=option | yamlrocks.OPT_INCLUDES, include_dir=str(include_dir)
        )
        if option == yamlrocks.OPT_ROUND_TRIP:
            result = result.to_dict()
        assert typed(result) == expected, option


def test_include_tag_resolves_by_its_expansion(include_dir):
    """A tag that expands to `!include` includes; an `!include` that expands elsewhere does not."""
    named = "%TAG !e! !\n---\na: !e!include child.yaml\n"
    redefined = "%TAG ! tag:example.com,2000:\n---\na: !include child.yaml\n"
    option = yamlrocks.OPT_INCLUDES | yamlrocks.OPT_ROUND_TRIP

    doc = yamlrocks.loads(named, option=option, include_dir=str(include_dir))
    assert doc.to_dict() == {"a": {"n": 5, "m": 6}}
    assert doc.node["a"].is_include

    doc = yamlrocks.loads(redefined, option=option, include_dir=str(include_dir))
    assert doc.to_dict() == {"a": "child.yaml"}
    assert not doc.node["a"].is_include


def test_include_write_back_keeps_the_written_tag(include_dir):
    """Editing a document that includes through a named handle keeps that spelling."""
    src = "%TAG !e! !\n---\na: !e!include child.yaml\n"
    option = yamlrocks.OPT_INCLUDES | yamlrocks.OPT_ROUND_TRIP
    doc = yamlrocks.loads(src, option=option, include_dir=str(include_dir))
    doc["z"] = 1

    assert doc.to_yaml() == src.encode() + b"z: 1\n"


def test_secret_and_env_var_tags_resolve_by_their_expansion(include_dir, monkeypatch):
    """`!secret` and `!env_var` are recognised by the tag they expand to."""
    monkeypatch.setenv("YAMLROCKS_TAG_DIRECTIVE_TEST", "from-env")
    src = (
        "%TAG !e! !\n---\n"
        "a: !e!secret password\n"
        "b: !e!env_var YAMLROCKS_TAG_DIRECTIVE_TEST\n"
    )
    option = yamlrocks.OPT_SECRETS | yamlrocks.OPT_ENV_VAR | yamlrocks.OPT_ANNOTATED

    data = yamlrocks.loads(src, option=option, include_dir=str(include_dir))

    assert data == {"a": "hunter2", "b": "from-env"}
    assert data["a"].is_secret
    assert data["b"].is_env_var


def test_a_secret_tag_that_expands_elsewhere_is_not_a_secret(include_dir):
    """With `!` redefined, `!secret` names another tag and is left to the tag policy."""
    src = "%TAG ! tag:example.com,2000:\n---\na: !secret password\n"
    data = yamlrocks.loads(
        src,
        option=yamlrocks.OPT_SECRETS | yamlrocks.OPT_ANNOTATED,
        include_dir=str(include_dir),
        tag_handler=handler,
    )

    assert data == {"a": ("handled", "tag:example.com,2000:secret", "password")}


@pytest.mark.parametrize(
    "src",
    [
        pytest.param(
            "%TAG !e! !\n--- !e!env_var YAMLROCKS_TAG_DIRECTIVE_TEST\n", id="handle"
        ),
        pytest.param(
            "%YAML 1.2\n--- !env_var YAMLROCKS_TAG_DIRECTIVE_TEST\n",
            id="yaml-directive",
        ),
    ],
)
def test_a_resolved_root_is_written_back_with_its_directives(src, monkeypatch):
    """A root replaced by ``!env_var`` keeps the document's directives and ``---``."""
    monkeypatch.setenv("YAMLROCKS_TAG_DIRECTIVE_TEST", "from-env")
    option = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_ENV_VAR
    doc = yamlrocks.loads(src, option=option)
    # Rendered from the tree, so the emitter writes it instead of the
    # cached source being replayed.
    out = reemit.emit_from_tree(doc)

    assert out.startswith(src.split("---")[0].encode() + b"---")
    assert yamlrocks.loads(out, option=yamlrocks.OPT_ENV_VAR) == "from-env"


def test_a_directory_include_root_is_written_back_with_its_directives(include_dir):
    """A root replaced by a directory include keeps the document's ``%TAG`` line."""
    (include_dir / "parts").mkdir()
    # Bytes, not text: Windows would write `\r\n`, which the file keeps.
    (include_dir / "parts" / "a.yaml").write_bytes(b"k: 1\n")
    path = include_dir / "root.yaml"
    path.write_bytes(b"%TAG !e! !\n--- !e!include_dir_named parts\n")
    option = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES
    doc = yamlrocks.load(path, option=option)

    assert (
        reemit.emit_from_tree(doc) == b"%TAG !e! !\n---\n!e!include_dir_named parts\n"
    )


@pytest.mark.parametrize(
    ("src", "is_duplicate"),
    [
        # A redefined `!!` makes both tags custom ones, which read their
        # scalar as the string "5" and drop out of the key.
        pytest.param(
            "%TAG !! tag:example.com,2000:\n---\n!!int 5: a\n!!str 5: b\n",
            True,
            id="handle-redefined",
        ),
        pytest.param("!foo 5: a\n!bar 5: b\n", True, id="two-custom-tags"),
        pytest.param("!foo 5: a\n'5': b\n", True, id="custom-tag-and-untagged"),
        pytest.param("!!str 5: a\n5: b\n", False, id="core-tag"),
        pytest.param("!foo 5: a\n!foo 5: b\n", True, id="same-custom-tag"),
        pytest.param(
            "!foo:s a: one\n!foo s:a: two\n", False, id="colon-in-tag-and-value"
        ),
        pytest.param(
            "? [!foo 'a,t:4:!bar:s:1:b']\n: one\n? [!foo a, !bar b]\n: two\n",
            False,
            id="signature-text-inside-a-collection-key",
        ),
        pytest.param(
            "? [a, b]\n: one\n? ['a,s:1:b']\n: two\n",
            False,
            id="untagged-collection-keys",
        ),
        pytest.param(
            "? [a, b]\n: one\n? [a, b]\n: two\n", True, id="same-collection-key"
        ),
    ],
)
def test_duplicate_key_check_looks_through_a_custom_tag(src, is_duplicate):
    """Keys that differ only by a custom tag nothing handles are one key on every load path."""
    strict = yamlrocks.OPT_DUPLICATE_KEYS_ERROR
    for option in (0, yamlrocks.OPT_ROUND_TRIP, yamlrocks.OPT_ANNOTATED):
        if is_duplicate:
            with pytest.raises(yamlrocks.YAMLRocksDecodeError):
                yamlrocks.loads(src, option=option | strict)
        else:
            yamlrocks.loads(src, option=option | strict)


@pytest.mark.parametrize(
    ("root", "child", "root_after", "child_after"),
    [
        pytest.param(
            "%TAG !e! !\n---\n!e!include part.yaml\n",
            "x: 1\n",
            b"%TAG !e! !\n---\n!e!include part.yaml\n",
            b"x: 2\n",
            id="root-has-a-tag-directive",
        ),
        pytest.param(
            "!include part.yaml\n",
            "%YAML 1.2\n---\nx: 1\n",
            b"!include part.yaml\n",
            b"%YAML 1.2\n---\nx: 2\n",
            id="included-file-has-a-header",
        ),
        pytest.param(
            "%TAG !e! !\n---\n!e!include part.yaml\n",
            "%YAML 1.2\n---\nx: 1\n",
            b"%TAG !e! !\n---\n!e!include part.yaml\n",
            b"%YAML 1.2\n---\nx: 2\n",
            id="both-have-a-header",
        ),
    ],
)
def test_a_root_include_keeps_each_files_own_header(
    include_dir, root, child, root_after, child_after
):
    """Editing through a root ``!include`` writes each file back with its own directives."""
    part = include_dir / "part.yaml"
    # Bytes, as `write_text` turns each newline into CRLF on Windows.
    part.write_bytes(child.encode())
    path = include_dir / "root.yaml"
    path.write_bytes(root.encode())
    option = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES
    doc = yamlrocks.load(path, option=option)
    doc["x"] = 2

    assert reemit.emit_both_ways(doc) == root_after
    assert yamlrocks.dump_includes_map(doc) == {str(part): child_after}

    part.write_bytes(child_after)
    path.write_bytes(root_after)
    assert yamlrocks.load(path, option=yamlrocks.OPT_INCLUDES) == {"x": 2}
