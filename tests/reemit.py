"""Helpers that make fidelity tests run the round-trip emitter.

An unmodified ``YAMLRocksDocument`` answers ``to_yaml`` (and ``dumps``) from
its cached source, so a test asserting that it re-emits byte-for-byte never
reaches the emitter. A regression in the composer or the emitter would hide
behind that cache. These helpers render the document from its tree through a
private hook instead, compare what the result reads back as, and read the
burn-down lists of inputs known to re-emit differently.
"""

from __future__ import annotations

import math
import pathlib
from typing import Any

import yamlrocks


def emit_from_tree(doc: yamlrocks.YAMLRocksDocument) -> bytes:
    """The document's bytes rendered from its tree, never from the cache."""
    return yamlrocks._yamlrocks._dumps_from_tree(doc)


def emit_both_ways(doc: yamlrocks.YAMLRocksDocument) -> bytes:
    """What `to_yaml` gives, checked to be what the tree renders as.

    Where an edit only replaced values, `to_yaml` copies the rest from the
    source. A test about how the emitter writes that rest reaches it this way,
    and covers the copy along with it.
    """
    output = doc.to_yaml()
    assert emit_from_tree(doc) == output
    return output


def emit_includes_from_tree(doc: yamlrocks.YAMLRocksDocument) -> dict[str, bytes]:
    """Every included file of the document rendered from its tree."""
    return yamlrocks._yamlrocks._dump_includes_map_from_tree(doc)


def data_of(source: bytes) -> Any:
    """What a YAML stream reads back as, in a form that compares strictly.

    Every document is read, tags are kept, a mapping keeps its key order, and
    each scalar is paired with its type, so ``True`` and ``1`` stay different
    and two NaNs compare equal.
    """
    return _comparable(
        yamlrocks.loads_all(source, option=yamlrocks.OPT_PASSTHROUGH_TAG)
    )


def _comparable(value: Any) -> Any:
    if isinstance(value, yamlrocks.YAMLRocksTag):
        return ("tag", value.tag, _comparable(value.value))

    if isinstance(value, dict):
        return (
            "map",
            [(_comparable(key), _comparable(item)) for key, item in value.items()],
        )

    if isinstance(value, list):
        return ("seq", [_comparable(item) for item in value])

    # A collection used as a mapping key reads back as a tuple, whose items
    # need the same treatment, or `[true]` and `[1]` as keys would compare equal.
    if isinstance(value, tuple):
        return ("tuple", [_comparable(item) for item in value])

    # NaN is never equal to itself, so it gets a stand-in that is.
    if isinstance(value, float) and math.isnan(value):
        return ("float", "nan")

    return (type(value).__name__, value)


def read_baseline(path: pathlib.Path) -> set[str]:
    """The entries of a baseline file: one per line, ``#`` comments ignored."""
    lines = path.read_text(encoding="utf-8").splitlines()
    return {line.strip() for line in lines if line.strip() and not line.startswith("#")}


def assert_same_data(source: bytes, emitted: bytes, *, name: str) -> None:
    """Check that a tree re-emit of ``source`` reads back as the same data.

    Only the data, not the bytes: a known data bug is an expected failure on
    this alone, so a fix that restores the data shows up as an unexpected pass
    even when the bytes still differ.
    """
    assert data_of(emitted) == data_of(source), (
        f"{name}: the tree re-emit reads back as different data"
    )


def assert_reemitted(
    source: bytes,
    emitted: bytes,
    *,
    known_different: bool,
    name: str,
    baseline: pathlib.Path,
) -> None:
    """Check a tree re-emit of ``source`` against it.

    It must always read back as the same data. It must also be byte-for-byte,
    unless ``known_different`` says ``name`` is on the ``baseline`` burn-down
    list, in which case it must still differ: an entry that has started to
    match is stale and has to go.
    """
    if emitted == source:
        assert not known_different, (
            f"{name} now re-emits byte-for-byte from the tree; "
            f"remove it from {baseline.name}"
        )
        return

    # Identical bytes read back the same by definition, so only a re-emit that
    # differs pays for reading both. Most of a large corpus does not.
    assert_same_data(source, emitted, name=name)
    assert known_different, (
        f"{name} no longer re-emits byte-for-byte from the tree "
        f"(listed in {baseline.name} only if that is accepted)"
    )
