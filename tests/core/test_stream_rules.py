"""The stream-level rules of YAML hold on every load path.

Plain ``loads`` reads with the fast decoder; round-trip, annotated, include,
secret, env-var and schema loads read with the round-trip composer. Both share
one set of stream rules (directives, document boundaries, tag handles), so a
document that breaks one is rejected the same way, with the same message at the
same position, whichever path loads it.
"""

from __future__ import annotations

import pathlib
from collections.abc import Callable
from typing import Any

import pytest

import yamlrocks

# Accepts any document, so only the load itself is under test.
SCHEMA: dict[str, Any] = {}


def _from_file(option: int) -> Callable[[bytes, pathlib.Path], Any]:
    """A loader that writes the source to disk and loads it with ``load(path)``."""

    def load(source: bytes, tmp_path: pathlib.Path) -> Any:
        path = tmp_path / "root.yaml"
        path.write_bytes(source)
        return yamlrocks.load(path, option=option)

    return load


COMPOSER_PATHS: dict[str, Callable[[bytes, pathlib.Path], Any]] = {
    "round_trip": lambda source, _: yamlrocks.loads(
        source, option=yamlrocks.OPT_ROUND_TRIP
    ),
    "round_trip_all": lambda source, _: yamlrocks.loads_all(
        source, option=yamlrocks.OPT_ROUND_TRIP
    ),
    "upgrade": lambda source, _: yamlrocks.loads(
        source, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_UPGRADE_1_1
    ),
    "annotated": lambda source, _: yamlrocks.loads(
        source, option=yamlrocks.OPT_ANNOTATED
    ),
    "annotated_all": lambda source, _: yamlrocks.loads_all(
        source, option=yamlrocks.OPT_ANNOTATED
    ),
    "secrets": lambda source, tmp_path: yamlrocks.loads(
        source, option=yamlrocks.OPT_SECRETS, include_dir=tmp_path
    ),
    "env_var": lambda source, _: yamlrocks.loads(source, option=yamlrocks.OPT_ENV_VAR),
    "tag_handler": lambda source, _: yamlrocks.loads(
        source, tag_handler=lambda _tag, value: value
    ),
    "round_trip_schema": lambda source, _: yamlrocks.loads(
        source, option=yamlrocks.OPT_ROUND_TRIP, schema=SCHEMA
    ),
    "includes": _from_file(yamlrocks.OPT_INCLUDES),
    "includes_round_trip": _from_file(
        yamlrocks.OPT_INCLUDES | yamlrocks.OPT_ROUND_TRIP
    ),
}

# Each breaks one rule, with the error plain `loads` reports for it.
BROKEN: dict[str, tuple[bytes, str, int, int]] = {
    "yaml_directive_without_document": (
        b"%YAML 1.2\n",
        "directive must be followed by a document start (---)",
        1,
        1,
    ),
    "yaml_directive_before_document_end": (
        b"%YAML 1.2\n...\n",
        "directive must be followed by a document start (---)",
        1,
        1,
    ),
    "tag_directive_without_document": (
        b"a: 1\n...\n%TAG !e! tag:example.com,2000:\n",
        "directive must be followed by a document start (---)",
        3,
        1,
    ),
    "reserved_directive_without_document": (
        b"%FOO bar\n",
        "directive must be followed by a document start (---)",
        1,
        1,
    ),
    "yaml_directive_with_extra_words": (
        b"%YAML 1.2 foo\n---\na: 1\n",
        "invalid %YAML directive",
        1,
        1,
    ),
    "yaml_directive_with_glued_comment": (
        b"%YAML 1.1#comment\n---\na: 1\n",
        "invalid %YAML directive",
        1,
        1,
    ),
    "yaml_directive_without_version": (
        b"%YAML\n---\na: 1\n",
        "invalid %YAML directive",
        1,
        1,
    ),
    "duplicate_yaml_directive": (
        b"%YAML 1.2\n%YAML 1.1\n---\na: 1\n",
        "duplicate %YAML directive",
        2,
        1,
    ),
    "duplicate_tag_directive": (
        b"%TAG !e! tag:a:\n%TAG !e! tag:b:\n---\na: !e!x 1\n",
        "duplicate %TAG directive for handle '!e!'",
        2,
        1,
    ),
    "undefined_tag_handle": (
        b"a: !e!x 1\n",
        "undefined tag handle: !e!",
        1,
        4,
    ),
    "tag_handle_past_its_document": (
        b"%TAG !e! tag:example.com,2000:\n--- !e!a\nb: 1\n--- !e!c\nd: 2\n",
        "undefined tag handle: !e!",
        4,
        5,
    ),
    "mapping_after_root_sequence": (
        b"- a\nb: c\n",
        "trailing content after document",
        2,
        1,
    ),
    "scalar_after_root_sequence": (
        b"- a\n- b\nc\n",
        "trailing content after document",
        3,
        1,
    ),
    "scalar_after_flow_sequence": (
        b"[a, b]\nc\n",
        "trailing content after document",
        2,
        1,
    ),
    "second_scalar_after_comment": (
        b"a # note\nb\n",
        "trailing content after document",
        2,
        1,
    ),
    "content_after_explicit_document": (
        b"--- [a]\nb: c\n",
        "trailing content after document",
        2,
        1,
    ),
    "value_after_flow_root": (
        b"[a]\n: v\n",
        "trailing content after document",
        2,
        1,
    ),
}

# Close to each broken shape, but valid: every path must keep loading these.
VALID: dict[str, bytes] = {
    "directives_before_their_document": (
        b"%YAML 1.2\n%TAG !e! tag:example.com,2000:\n---\na: !e!x 1\n"
    ),
    "yaml_directive_with_comment": b"%YAML 1.2 # version\n---\na: 1\n",
    "reserved_directive": b"%FOO bar baz\n---\na: 1\n",
    "directive_after_document_end": b"a: 1\n...\n%YAML 1.2\n---\nb: 2\n",
    "tag_directive_per_document": (
        b"%TAG !e! tag:a:\n--- !e!x\nb: 1\n...\n%TAG !e! tag:b:\n--- !e!y\nc: 2\n"
    ),
    "default_and_verbatim_tags": b"a: !local 1\nb: !!str 2\nc: !<tag:x,2000:y> 3\n",
    "documents_split_by_markers": b"- a\n---\nb: c\n...\n--- d\n",
    "comment_after_root": b"a: 1\n# trailing note\n",
}


@pytest.mark.parametrize("path", sorted(COMPOSER_PATHS))
@pytest.mark.parametrize("case", sorted(BROKEN))
def test_a_broken_stream_rule_is_rejected_on_every_path(case, path, tmp_path):
    """A document breaking a stream rule fails on a composer path exactly as on `loads`."""
    source, message, line, column = BROKEN[case]

    with pytest.raises(yamlrocks.YAMLRocksParseError) as fast:
        yamlrocks.loads_all(source)
    with pytest.raises(yamlrocks.YAMLRocksParseError) as composed:
        COMPOSER_PATHS[path](source, tmp_path)

    expected = f"{message} at line {line}, column {column}"
    assert str(fast.value) == expected
    assert str(composed.value) == expected
    assert (composed.value.line, composed.value.column) == (line, column)


@pytest.mark.parametrize("path", sorted(COMPOSER_PATHS))
@pytest.mark.parametrize("case", sorted(VALID))
def test_a_valid_stream_loads_on_every_path(case, path, tmp_path):
    """A valid document near a broken shape keeps loading on every composer path."""
    COMPOSER_PATHS[path](VALID[case], tmp_path)


@pytest.mark.parametrize("option", [yamlrocks.OPT_INCLUDES, yamlrocks.OPT_ANNOTATED])
def test_an_included_file_breaking_a_rule_is_rejected(option, tmp_path):
    """An included file that breaks a stream rule fails with its own file and position."""
    (tmp_path / "child.yaml").write_bytes(b"- a\nb: c\n")
    root = tmp_path / "root.yaml"
    root.write_bytes(b"child: !include child.yaml\n")

    with pytest.raises(yamlrocks.YAMLRocksParseError) as error:
        yamlrocks.load(root, option=option | yamlrocks.OPT_INCLUDES)

    assert "trailing content after document" in str(error.value)
    assert error.value.file is not None
    assert error.value.file.endswith("child.yaml")
    assert (error.value.line, error.value.column) == (2, 1)


def test_an_included_file_with_an_out_of_scope_handle_is_rejected(tmp_path):
    """A `%TAG` handle is not in scope in a later document of an included file."""
    (tmp_path / "child.yaml").write_bytes(
        b"%TAG !e! tag:example.com,2000:\n--- !e!a 1\n--- !e!b 2\n"
    )
    root = tmp_path / "root.yaml"
    root.write_bytes(b"child: !include child.yaml\n")

    with pytest.raises(yamlrocks.YAMLRocksParseError, match="undefined tag handle"):
        yamlrocks.load(root, option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_ROUND_TRIP)


def test_a_round_trip_document_keeps_its_directives():
    """A valid directive run still re-emits byte for byte after the checks."""
    source = b"%YAML 1.2\n%TAG !e! tag:example.com,2000:\n---\na: !e!x 1\n...\n"

    document = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)

    assert document.to_yaml() == source
