"""Every path that turns YAML into Python data reads it the same way.

Several code paths materialize a parsed document as Python data, and nothing
but tests keeps them in step: the fast ``loads``, annotated loads, the
include/secret/env_var AST loads, the round-trip snapshot ``to_dict()``, the
round-trip views, the ``node`` cursor and ``walk()``. This module is the
differential net over all of them: it loads one input through every path, under
a matrix of options, and asserts the data agrees.

The plain ``loads`` (for one document) and ``loads_all`` (for a stream) are the
reference. Each path below states what it is expected to produce relative to
that reference, and when it is defined at all, so a mismatch always names one
path and one option set.

The inputs are the valid YAML test suite cases (a git submodule; they skip when
it is absent) and a curated list of shapes where the paths historically drift:
merge keys, aliases, complex keys, key folding, big numbers, timestamps, tags,
duplicate keys and multi-document streams.

The disagreements that exist today are recorded, each under its D-number from
the audit plan, as strict expected failures. A change that fixes one makes its
marker fail, so the fix has to remove it; a change that breaks another path or
option fails outright.
"""

from __future__ import annotations

import datetime
import hashlib
import json
import logging
import math
import os
import pathlib
from collections.abc import Callable, Iterable, Iterator
from contextlib import contextmanager
from dataclasses import dataclass, field
from typing import Any

import pytest

import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

# -- Option matrix -----------------------------------------------------------


def _upper_if_text(value: Any) -> Any:
    """The ``!up`` handler: upper-case a string, leave anything else alone."""
    return value.upper() if isinstance(value, str) else value


def _prefix_if_text(tag: str, value: Any) -> Any:
    """The catch-all handler: prefix a string with its tag, leave collections."""
    return f"{tag}={value}" if isinstance(value, str) else value


TAG_REGISTRY = yamlrocks.YAMLRocksTags()
TAG_REGISTRY.register("!up", _upper_if_text)


@dataclass(frozen=True)
class OptionSet:
    """One column of the option matrix: the flags and keyword arguments to load with."""

    option: int = 0
    kwargs: dict[str, Any] = field(default_factory=dict)


OPTION_SETS: dict[str, OptionSet] = {
    "default": OptionSet(),
    "yaml_1_1": OptionSet(yamlrocks.OPT_YAML_1_1),
    "timestamps": OptionSet(yamlrocks.OPT_TIMESTAMPS),
    "pyyaml_compat": OptionSet(yamlrocks.OPT_PYYAML_COMPAT),
    "tags_registry": OptionSet(kwargs={"tags": TAG_REGISTRY}),
    "tag_handler": OptionSet(kwargs={"tag_handler": _prefix_if_text}),
    "duplicate_keys_error": OptionSet(yamlrocks.OPT_DUPLICATE_KEYS_ERROR),
    "duplicate_keys_warn": OptionSet(yamlrocks.OPT_DUPLICATE_KEYS_WARN),
    "passthrough_tag": OptionSet(yamlrocks.OPT_PASSTHROUGH_TAG),
    "reject_complex_keys": OptionSet(yamlrocks.OPT_REJECT_COMPLEX_KEYS),
    "annotate_numbers": OptionSet(yamlrocks.OPT_ANNOTATE_NUMBERS),
    "yaml_1_1_timestamps": OptionSet(yamlrocks.OPT_YAML_1_1 | yamlrocks.OPT_TIMESTAMPS),
}

# -- Canonical form ----------------------------------------------------------


def canonical(value: Any) -> Any:
    """A loaded value as plain, strictly comparable data.

    Annotated subclasses collapse to their builtin, so annotations such as
    ``__line__`` never take part. Every scalar keeps its exact type (``1``,
    ``1.0`` and ``True`` stay distinct), mappings keep their key order, and a
    NaN equals itself, so ``==`` on two canonical forms is the agreement test.
    """
    if value is None or isinstance(value, bool):
        return value

    if isinstance(value, int):
        return ("int", int(value))

    if isinstance(value, float):
        # repr keeps -0.0 apart from 0.0 and makes NaN equal to NaN.
        return ("float", "nan" if math.isnan(value) else repr(float(value)))

    if isinstance(value, str):
        return ("str", str(value))

    if isinstance(value, bytes):
        return ("bytes", bytes(value))

    # datetime is a date subclass, and both carry their timezone in isoformat.
    if isinstance(value, (datetime.date, datetime.time)):
        return (type(value).__name__, value.isoformat())

    # Before the dict branch: a positioned sequence is a dict underneath.
    if isinstance(value, PositionedSequence):
        return ("positioned", tuple((i, canonical(v)) for i, v in value.items()))

    if isinstance(value, dict):
        return ("map", tuple((canonical(k), canonical(v)) for k, v in value.items()))

    if isinstance(value, list):
        return ("seq", tuple(canonical(item) for item in value))

    if isinstance(value, tuple):
        return ("tuple", tuple(canonical(item) for item in value))

    if isinstance(value, yamlrocks.YAMLRocksTag):
        return ("tag", value.tag, canonical(value.value))

    msg = f"no canonical form for {type(value).__name__}"
    raise TypeError(msg)


@dataclass(frozen=True)
class Outcome:
    """What one path produced: canonical data or an exception, plus duplicate-key log lines."""

    value: Any = None
    error: str | None = None
    log: tuple[str, ...] = ()

    def describe(self) -> str:
        """A short human reading of the outcome for a failure message."""
        shown = f"raised {self.error}" if self.error else repr(self.value)
        return f"{shown} log={list(self.log)}" if self.log else shown

    def digest(self) -> str:
        """A short, stable fingerprint of the whole outcome, for the record file."""
        text = repr((self.value, self.error, self.log))
        return hashlib.sha256(text.encode()).hexdigest()[:16]


class _LogCollector(logging.Handler):
    """Collects the messages the ``yamlrocks`` logger emits during one load."""

    def __init__(self) -> None:
        super().__init__(logging.WARNING)
        self.messages: list[str] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.messages.append(record.getMessage())


@contextmanager
def _collect_yamlrocks_log() -> Iterator[list[str]]:
    """Capture the ``yamlrocks`` log (duplicate-key warnings) without echoing it."""
    logger = logging.getLogger("yamlrocks")
    collector = _LogCollector()
    propagate, level = logger.propagate, logger.level
    logger.addHandler(collector)
    logger.propagate = False
    # A stricter level set from outside (like pytest --log-level=ERROR) would
    # drop the warnings before the collector sees them.
    logger.setLevel(logging.WARNING)
    try:
        yield collector.messages
    finally:
        logger.removeHandler(collector)
        logger.propagate = propagate
        logger.setLevel(level)


def run_path(produce: Callable[[], Any], scrub: str = "") -> Outcome:
    """Run one path and record its outcome, an exception and its message included.

    ``scrub`` is the temporary include directory, replaced in messages so a
    recorded outcome does not depend on where pytest put it.
    """
    with _collect_yamlrocks_log() as log:
        try:
            value = produce()
        except Exception as err:  # any exception is an outcome to compare
            message = str(err).replace(scrub, "<include_dir>") if scrub else str(err)
            return Outcome(error=f"{type(err).__name__}: {message}", log=tuple(log))

    return Outcome(value=canonical(value), log=tuple(log))


# -- Rebuilding data from the round-trip surfaces -----------------------------

View = yamlrocks.YAMLRocksDocumentView


def _repr_kind(obj: Any) -> str:
    """The kind a view or node names in its repr, like ``mapping`` in ``...(mapping)``."""
    return repr(obj).rpartition("(")[2].removesuffix(")")


def _view_kind(view: Any) -> str:
    """Whether a view is a mapping or a sequence.

    A view has no public kind, but its repr names one; a view of an alias names
    ``alias``, and its node's target then names the kind it reads as.
    """
    kind = _repr_kind(view)
    if kind == "alias":
        kind = _repr_kind(view.node.target)

    assert kind in ("mapping", "sequence"), f"unexpected view {view!r}"
    return kind


def _root_kind(doc: yamlrocks.YAMLRocksDocument) -> str:
    """The kind of a one-document root: ``mapping``, ``sequence`` or ``scalar``."""
    tree = doc.to_tree()
    return "scalar" if tree is None else tree.kind


def rebuild_by_lookup(node: Any, kind: str | None = None) -> Any:
    """Rebuild data by item access: ``keys()`` then ``[key]``, ``len()`` then ``[index]``."""
    if not isinstance(node, (View, yamlrocks.YAMLRocksDocument)):
        return node

    kind = kind or _view_kind(node)
    if kind == "mapping":
        return {key: rebuild_by_lookup(node[key]) for key in node.keys()}  # noqa: SIM118

    return [rebuild_by_lookup(node[index]) for index in range(len(node))]


def rebuild_by_items(node: Any, kind: str | None = None) -> Any:
    """Rebuild data by bulk reads: ``items()`` for a mapping, iteration for a sequence."""
    if not isinstance(node, (View, yamlrocks.YAMLRocksDocument)):
        return node

    kind = kind or _view_kind(node)
    if kind == "mapping":
        return {key: rebuild_by_items(value) for key, value in node.items()}

    return [rebuild_by_items(item) for item in node]


def rebuild_by_unwrap(doc: yamlrocks.YAMLRocksDocument, kind: str) -> Any:
    """Rebuild data from the root's children, each nested view read with ``unwrap()``."""

    def unwrap(value: Any) -> Any:
        return value.unwrap() if isinstance(value, View) else value

    if kind == "mapping":
        return {key: unwrap(value) for key, value in doc.items()}

    return [unwrap(item) for item in doc]


class PositionedSequence(dict):
    """A sequence rebuilt from ``walk()``, keyed by the index each leaf names.

    ``walk()`` skips empty items, so positions can have gaps; keeping them as
    keys means a wrong index shows up instead of being renumbered away.
    """


class RepeatedWalkPath(Exception):
    """``walk()`` listed the same path twice, which loaded data cannot hold."""


class OverlappingWalkPath(Exception):
    """``walk()`` listed a leaf at a path that another leaf goes through."""


class WalkStepNotAnIndex(Exception):
    """``walk()`` stepped into a sequence with something other than an ``int``."""


def rebuild_from_walk(leaves: list[tuple[tuple[Any, ...], Any]], shape: Any) -> Any:
    """Nest ``walk()`` leaves back into data, guided by the reference for container kinds.

    ``walk()`` lists a path per leaf, and a path step does not say whether it
    indexes a sequence or keys a mapping. The reference (in canonical form)
    answers that, so the rebuild follows its shape; a step the reference does
    not have becomes a mapping key, which then shows up as a mismatch. A path
    listed twice, a leaf on the way to another leaf, and a sequence step that
    is not an ``int`` all raise, since a rebuild would quietly paper over them.
    """
    # The whole leaf list goes into these outcomes, so a change to any leaf
    # still changes what is recorded, not only the offending paths.
    listed = [(path, canonical(leaf)) for path, leaf in leaves]
    paths = [path for path, _leaf in leaves]
    if len(set(paths)) != len(paths):
        repeated = sorted({repr(path) for path in paths if paths.count(path) > 1})
        raise RepeatedWalkPath(f"{', '.join(repeated)} in {listed!r}")

    # Siblings like ('a', 'b') and ('a', 'c') are fine; ('a',) next to
    # ('a', 'b') is not, in either order, since one would overwrite the other.
    known_paths = set(paths)
    overlapping = sorted(
        repr(path)
        for path in paths
        if any(path[:depth] in known_paths for depth in range(len(path)))
    )
    if overlapping:
        raise OverlappingWalkPath(f"{', '.join(overlapping)} in {listed!r}")

    if len(leaves) == 1 and leaves[0][0] == ():
        return _leaf_in_walk_shape(leaves[0][1])

    root = _new_container(shape)
    for path, leaf in leaves:
        container, guide = root, shape
        for depth, step in enumerate(path):
            # A position is a dict key here, and 0.0 or True would land on 0.
            if isinstance(container, PositionedSequence) and type(step) is not int:
                raise WalkStepNotAnIndex(f"{path[: depth + 1]!r} in {listed!r}")
            if depth == len(path) - 1:
                container[step] = _leaf_in_walk_shape(leaf)
                break
            guide = _guide_child(guide, step)
            if step not in container:
                container[step] = _new_container(guide)
            container = container[step]

    return root


def _leaf_in_walk_shape(leaf: Any) -> Any:
    """A leaf in the shape the rebuild has, for an alias that ``walk()`` lists whole.

    ``walk()`` gives an alias one leaf holding the shared collection (documented),
    so that collection takes the walk shape too: positioned sequences and no
    empty collections.
    """
    if isinstance(leaf, list):
        kept = {i: _leaf_in_walk_shape(item) for i, item in enumerate(leaf)}
        return PositionedSequence(
            (i, item) for i, item in kept.items() if not _is_empty_collection(item)
        )

    if isinstance(leaf, dict):
        kept = {key: _leaf_in_walk_shape(value) for key, value in leaf.items()}
        return {k: v for k, v in kept.items() if not _is_empty_collection(v)}

    return leaf


def _is_empty_collection(value: Any) -> bool:
    return isinstance(value, (list, dict)) and not value


def _new_container(guide: Any) -> dict[Any, Any]:
    """An empty container of the kind the reference has at this spot."""
    is_sequence = isinstance(guide, tuple) and guide[0] == "seq"
    return PositionedSequence() if is_sequence else {}


def _guide_child(guide: Any, step: Any) -> Any:
    """The reference's child at one path step, or ``None`` when it has none."""
    if not isinstance(guide, tuple):
        return None

    if guide[0] == "seq" and isinstance(step, int) and 0 <= step < len(guide[1]):
        return guide[1][step]

    if guide[0] == "map":
        return dict(guide[1]).get(canonical(step))

    return None


def without_empty_collections(form: Any) -> Any:
    """A canonical reference as ``walk()`` can express it.

    Empty collections hold no leaf, so they drop out, and a sequence keeps each
    remaining item at its real index, the way the walk rebuild does.
    """
    if not isinstance(form, tuple) or form[0] not in ("map", "seq"):
        return form

    empty = (("map", ()), ("positioned", ()))
    if form[0] == "map":
        pairs = ((key, without_empty_collections(value)) for key, value in form[1])
        return ("map", tuple(pair for pair in pairs if pair[1] not in empty))

    items = ((i, without_empty_collections(item)) for i, item in enumerate(form[1]))
    return ("positioned", tuple(pair for pair in items if pair[1] not in empty))


# -- The paths ---------------------------------------------------------------


@dataclass(frozen=True)
class LoadCall:
    """One input under one option set, with the directory include loads resolve against."""

    source: bytes
    option_set: OptionSet
    include_dir: pathlib.Path

    def loads(self, extra: int = 0, **kwargs: Any) -> Any:
        """``yamlrocks.loads`` with the option set plus extra flags."""
        option = self.option_set.option | extra
        return yamlrocks.loads(
            self.source, option=option, **self.option_set.kwargs, **kwargs
        )

    def loads_all(self, extra: int = 0) -> list[Any]:
        """``yamlrocks.loads_all`` with the option set plus extra flags."""
        option = self.option_set.option | extra
        return yamlrocks.loads_all(self.source, option=option, **self.option_set.kwargs)


@dataclass(frozen=True)
class References:
    """The plain ``loads`` and ``loads_all`` outcomes every path is held against."""

    first: Outcome
    stream: Outcome
    pyyaml_compat: bool = False

    @property
    def document_count(self) -> int | None:
        """How many documents the stream has, or ``None`` when it did not load."""
        return None if self.stream.error else len(self.stream.value[1])

    @property
    def first_of_stream(self) -> Outcome:
        """Document one of the stream (``None`` for an empty one), keeping the log.

        The round-trip paths keep every document even where ``loads`` rejects a
        second one (``OPT_PYYAML_COMPAT``, documented), so they compare against
        this rather than against ``loads``.
        """
        if self.stream.error:
            return self.stream
        documents = self.stream.value[1]
        return Outcome(documents[0] if documents else None, log=self.stream.log)


@dataclass(frozen=True)
class Path:
    """A way of reading data, with what it should produce for a given input.

    ``expected`` returns the outcome the path must match, or ``None`` when the
    path has no reading of this input (a view on a scalar root, say), in which
    case it is not compared at all.
    """

    produce: Callable[[LoadCall, References], Any]
    expected: Callable[[References], Outcome | None]


def _same_as_loads(refs: References) -> Outcome:
    """For paths that read document one the way ``loads`` does."""
    return refs.first


def _same_as_loads_all(refs: References) -> Outcome:
    """For paths that read the whole stream the way ``loads_all`` does."""
    return refs.stream


def _same_as_document_one(refs: References) -> Outcome | None:
    """For paths that read the first document of a round-trip load."""
    if refs.document_count == 0:
        return None
    return refs.first_of_stream


def _same_as_lone_document(refs: References) -> Outcome | None:
    """For paths that read a single round-trip document as a whole."""
    if refs.stream.error:
        return refs.stream
    if refs.document_count != 1:
        return None
    return refs.first_of_stream


def _same_as_lone_collection(refs: References) -> Outcome | None:
    """For paths that walk a single round-trip document's root collection."""
    expected = _same_as_lone_document(refs)
    if expected is None or expected.error:
        return expected
    if not isinstance(expected.value, tuple) or expected.value[0] not in ("map", "seq"):
        return None
    return expected


def _to_dict_shape(refs: References) -> Outcome:
    """``to_dict()`` is one document's data, or a list when there are zero or several."""
    if refs.stream.error or refs.document_count != 1:
        return refs.stream
    return refs.first_of_stream


def _several_documents(refs: References) -> Outcome | None:
    """Defined only for a stream of two or more documents."""
    if refs.stream.error:
        return refs.stream
    if (refs.document_count or 0) < 2:
        return None
    return refs.stream


def _walk_shape(refs: References) -> Outcome | None:
    """``walk()`` reads document one as leaves, so empty collections drop out."""
    expected = _same_as_document_one(refs)
    if expected is None or expected.error:
        return expected
    return Outcome(without_empty_collections(expected.value), log=expected.log)


def _rebuild_root(rebuild: Callable[..., Any]) -> Callable[[LoadCall, References], Any]:
    """A path that loads a round-trip document and rebuilds its data with ``rebuild``."""

    def produce(call: LoadCall, _refs: References) -> Any:
        doc = call.loads(RT)
        return rebuild(doc, _root_kind(doc))

    return produce


def _walk(call: LoadCall, refs: References) -> Any:
    """Rebuild document one from ``walk()``, shaped by the reference."""
    shape = None if refs.stream.error else refs.first_of_stream.value
    return rebuild_from_walk(call.loads(RT).walk(), shape)


def _documents_by_index(call: LoadCall, _refs: References) -> Any:
    """Read every document of a round-trip stream through ``doc[i]``."""
    doc = call.loads(RT)
    return [rebuild_by_lookup(doc[index]) for index in range(len(doc))]


def _loads_all_first(call: LoadCall, _refs: References) -> Any:
    """Document one as ``loads_all`` reads it, ``None`` for an empty stream."""
    documents = call.loads_all()
    return documents[0] if documents else None


def _loads_all_first_expected(refs: References) -> Outcome | None:
    """``loads``, except where it rejects a stream ``loads_all`` reads."""

    # OPT_PYYAML_COMPAT makes ``loads`` reject a second document on purpose
    # (like ``safe_load``), while ``loads_all`` reads them all. Any other
    # error against a stream that loads is a disagreement to report.
    rejects_second_document = (
        refs.pyyaml_compat
        and refs.first.error is not None
        and refs.first.error.startswith(
            "YAMLRocksParseError: expected a single document in the stream"
        )
        and (refs.document_count or 0) > 1
    )
    if rejects_second_document:
        return None
    return refs.first


PATHS: dict[str, Path] = {
    # Document one, the way ``loads`` reads it.
    "loads_all[0]": Path(_loads_all_first, _loads_all_first_expected),
    "annotated": Path(
        lambda call, _: call.loads(yamlrocks.OPT_ANNOTATED), _same_as_loads
    ),
    "includes": Path(
        lambda call, _: call.loads(
            yamlrocks.OPT_INCLUDES, include_dir=call.include_dir
        ),
        _same_as_loads,
    ),
    "secrets": Path(
        lambda call, _: call.loads(yamlrocks.OPT_SECRETS, include_dir=call.include_dir),
        _same_as_loads,
    ),
    "env_var": Path(lambda call, _: call.loads(yamlrocks.OPT_ENV_VAR), _same_as_loads),
    # The whole stream, the way ``loads_all`` reads it.
    "annotated_all": Path(
        lambda call, _: call.loads_all(yamlrocks.OPT_ANNOTATED), _same_as_loads_all
    ),
    "round_trip_all.to_dict": Path(
        lambda call, _: [doc.to_dict() for doc in call.loads_all(RT)],
        _same_as_loads_all,
    ),
    "round_trip[i]": Path(_documents_by_index, _several_documents),
    # The round-trip document itself.
    "round_trip.to_dict": Path(
        lambda call, _: call.loads(RT).to_dict(), _to_dict_shape
    ),
    "round_trip.node.value": Path(
        lambda call, _: call.loads(RT).node.value, _same_as_document_one
    ),
    "view[key]": Path(_rebuild_root(rebuild_by_lookup), _same_as_lone_collection),
    "view.items()": Path(_rebuild_root(rebuild_by_items), _same_as_lone_collection),
    "view.unwrap()": Path(_rebuild_root(rebuild_by_unwrap), _same_as_lone_collection),
    "walk()": Path(_walk, _walk_shape),
}


@dataclass(frozen=True)
class Mismatch:
    """What a path produced against what it was expected to produce."""

    got: Outcome
    expected: Outcome

    def __str__(self) -> str:
        return f"got {self.got.describe()}, expected {self.expected.describe()}"


def compare_paths(call: LoadCall) -> dict[str, Mismatch]:
    """Every path that disagrees with its expectation, by path name."""
    scrub = str(call.include_dir)
    refs = References(
        first=run_path(call.loads, scrub),
        stream=run_path(call.loads_all, scrub),
        pyyaml_compat=bool(call.option_set.option & yamlrocks.OPT_PYYAML_COMPAT),
    )

    mismatches = {}
    for name, path in PATHS.items():
        expected = path.expected(refs)
        if expected is None:
            continue

        got = run_path(lambda path=path: path.produce(call, refs), scrub)
        if got != expected:
            mismatches[name] = Mismatch(got, expected)

    return mismatches


# -- Inputs ------------------------------------------------------------------

CURATED: dict[str, str] = {
    # Merge keys, the ways they nest, override and stay behind.
    "merge_alias": "base: &b {x: 1, y: 2}\nm:\n  <<: *b\n  y: 3\n",
    "merge_list": "a: &a {x: 1}\nb: &b {x: 2, y: 2}\nm:\n  <<: [*a, *b]\n  z: 3\n",
    "merge_nested": "a: &a {x: 1}\nb: &b\n  <<: *a\n  y: 2\nm:\n  <<: *b\n  z: 3\n",
    "merge_inline": "m:\n  <<: {x: 1}\n  y: 2\n",
    "merge_after_own_key": "m:\n  y: 0\n  <<: {x: 1, y: 1}\n",
    "merge_in_sequence": "- &a {x: 1}\n- <<: *a\n  y: 2\n",
    "merge_repeated": "a: &a {x: 1}\nm:\n  <<: *a\n  <<: {y: 2}\n",
    "merge_quoted_is_a_key": "m:\n  '<<': {x: 1}\n",
    "merge_leftover_scalar": "<<: 5\na: 1\n",
    "merge_leftover_scalar_list": "<<: [1, 2]\na: 1\n",
    "merge_leftover_alias": "s: &s [1]\nm:\n  <<: *s\n  a: 1\n",
    "merge_tagged_source": "<<: !up {a: x}\nb: 2\n",
    # Aliases and anchors.
    "alias_scalar": "a: &x 1\nb: *x\n",
    "alias_collection": "a: &x [1, {b: 2}]\nb: *x\nc: *x\n",
    "alias_key": "x: &k a\n*k : 1\n",
    "anchor_redefined": "a: &x 1\nb: *x\nc: &x 2\nd: *x\n",
    # Complex and empty keys.
    "complex_key_sequence": "? [a, b]\n: 1\n",
    "complex_key_mapping": "? {a: 1}\n: 2\n",
    "complex_key_nested": "? [a, {b: [c]}]\n: 1\n",
    "complex_key_alias": "k: &k [a]\n? *k\n: 1\n",
    "empty_key": ": e\n",
    # Keys that fold into one Python key.
    "key_fold_null": "~: a\nnull: b\n",
    "key_fold_numbers": "1: a\n1.0: b\n0x1: c\n",
    "key_fold_bool_and_int": "true: a\n1: b\n",
    "key_fold_1_1_bools": "yes: a\ntrue: b\non: c\n",
    "key_big_float_and_int": "9223372036854775808.0: a\n9223372036854775808: b\n",
    # Numbers.
    "big_ints": (
        "a: 9223372036854775808\nb: -9223372036854775809\n"
        "c: 123456789012345678901234567890\n9223372036854775808: k\n"
    ),
    "floats": "a: .inf\nb: -.inf\nc: .nan\nd: 1e3\ne: -0.0\nf: 1_000.5\n",
    "int_bases": "a: 0o17\nb: 0x1F\nc: 017\nd: 0b101\ne: 1_000\nf: +12\n",
    # Timestamps, as values and as keys.
    "timestamps": (
        "a: 2020-01-01\nb: 2020-01-01T10:00:00Z\n"
        "c: 2020-01-01 10:00:00.5 +02:00\nd: '2020-01-01'\n"
    ),
    "timestamp_key": "2020-01-01: a\n",
    # Tags.
    "tagged_scalars": "a: !!str 1\nb: !!int '2'\nc: !!float 3\nd: !up foo\ne: !other bar\n",
    "tagged_collections": "a: !up [x]\nb: !other {k: v}\n",
    "tagged_keys": "!up k: v\n!other o: w\n",
    "tagged_inside_complex_key": "? [!up foo]\n: 1\n",
    # Duplicate keys.
    "duplicates": "a: 1\nb: 2\na: 3\n",
    "duplicates_nested": "m: {a: 1, a: 2}\n",
    "duplicates_folded": "1: a\n1.0: b\n",
    "duplicate_replaces_collection": "a: {b: 1}\na: 2\n",
    "duplicate_replaces_scalar": "a: 2\na: {b: 1}\n",
    # Streams and roots.
    "multi_document": "a: 1\n---\nb: [2]\n---\n- 3\n",
    "multi_document_empty_middle": "a: 1\n---\n---\nb: 2\n",
    "multi_document_explicit_end": "a: 1\n...\n---\nb: 2\n...\n",
    "explicit_empty_document": "---\n",
    "trailing_empty_document": "a: 1\n---\n",
    "scalar_root": "hello\n",
    "sequence_root": "- 1\n- [2, 3]\n- {a: b}\n",
    "empty_stream": "",
    "comment_only": "# nothing here\n",
    "empty_collections": "a: {}\nb: []\nc: [[], {}]\nd: 1\n",
    "nulls": "a:\nb: ~\nc: null\n",
    "yaml_1_1_directive": "%YAML 1.1\n---\na: yes\nb: 010\n",
    "block_scalars": "a: |\n  x\n  y\nb: >-\n  p\n  q\n",
}

SUITE_DIR = pathlib.Path(__file__).resolve().parents[1] / "data" / "yaml_test_suite"
SUITE_CASES_DIR = SUITE_DIR / "cases"


def _valid_suite_cases() -> dict[str, bytes]:
    """Every valid YAML test suite case by id (empty when the submodule is absent)."""
    if not SUITE_CASES_DIR.is_dir():
        return {}

    cases = {}
    for path in sorted(SUITE_CASES_DIR.rglob("in.yaml")):
        if (path.parent / "error").exists():
            continue
        cases[path.parent.relative_to(SUITE_CASES_DIR).as_posix()] = path.read_bytes()
    return cases


SUITE_CASES = _valid_suite_cases()

# -- Known disagreements -----------------------------------------------------

# What each disagreement is, by its D-number in the audit plan. D14 to D16 were
# found by this net. D11 and D12 are not data differences, so they have no test.
DISAGREEMENTS: dict[str, str] = {
    "D1": "OPT_TIMESTAMPS is ignored on annotated, include, secret and env_var loads",
    "D2": "loads merges before it runs tag handlers, the AST loads merge after",
    "D3": "tag resolution does not run inside collection keys on the AST loads",
    "D4": "loads copies an alias, the other paths share one object",
    "D5": (
        "walk() applies no merges, keeps repeated keys, "
        "and drops complex, alias and empty keys"
    ),
    "D6": "a view's keys() lists a complex key that [key] cannot look up",
    "D7": "schema maxProperties counts the duplicate keys the loaded data folds",
    "D8": "schema checks see source text, not loaded values",
    "D9": "the duplicate check misses a big int key equal to an integral float key",
    "D10": "the duplicate check misses keys a tag handler folds into one",
    "D13": "a secret that secrets.yaml defines through a merge key is not found",
    "D14": (
        "the round-trip document ignores custom tag resolution: "
        "tags=, tag_handler= and OPT_PASSTHROUGH_TAG"
    ),
    "D15": "a round-trip load drops the empty documents of a stream",
    "D16": "the round-trip document ignores OPT_REJECT_COMPLEX_KEYS",
}

ALL_OPTIONS = tuple(OPTION_SETS)
TAG_RESOLUTION_OPTIONS = ("tags_registry", "tag_handler", "passthrough_tag")
TIMESTAMP_OPTIONS = ("timestamps", "yaml_1_1_timestamps")
EAGER_PATHS = ("annotated", "annotated_all", "includes", "secrets", "env_var")
ROUND_TRIP_DOCUMENT_PATHS = (
    "round_trip.to_dict",
    "round_trip_all.to_dict",
    "round_trip.node.value",
    "round_trip[i]",
)
VIEW_PATHS = ("view[key]", "view.items()", "view.unwrap()")
ROUND_TRIP_PATHS = (*ROUND_TRIP_DOCUMENT_PATHS, *VIEW_PATHS, "walk()")


@dataclass(frozen=True)
class Known:
    """A cause: these paths, on these inputs, under these option sets, carry this D-number.

    The rules only attribute. What a disagreeing path actually produces is
    recorded per (option set, input, path) in the record file, and the net
    holds every path to that record.
    """

    disagreement: str
    paths: tuple[str, ...]
    inputs: tuple[str, ...]
    options: tuple[str, ...] = ALL_OPTIONS


# Valid suite cases whose stream holds an empty document among others, and the
# ones that are nothing but empty documents.
_SUITE_EMPTY_DOCUMENT_STREAMS = (
    "suite:6ZKB",
    "suite:9DXL",
    "suite:PUW8",
    "suite:UT92",
    "suite:W4TN",
)
_SUITE_ONLY_EMPTY_DOCUMENTS = (
    "suite:6XDY",
    "suite:DK95/07",
    "suite:MUS6/02",
    "suite:MUS6/03",
    "suite:MUS6/04",
    "suite:MUS6/05",
    "suite:MUS6/06",
)
# Valid suite cases with a custom tag the catch-all handler or the
# passthrough option resolves (the handler leaves tagged collections alone).
_SUITE_CUSTOM_TAGS = (
    "suite:52DL",
    "suite:5TYM",
    "suite:6CK3",
    "suite:6WLZ",
    "suite:7FWL",
    "suite:8MK2",
    "suite:9WXW",
    "suite:C4HZ",
    "suite:CC74",
    "suite:CUP7",
    "suite:M5C3",
    "suite:P76L",
    "suite:S4JQ",
    "suite:UGM3",
    "suite:UKK6/02",
    "suite:Z67P",
    "suite:Z9M4",
)
# Valid suite cases with a complex (collection) key.
_SUITE_COMPLEX_KEYS = (
    "suite:2JQS",
    "suite:4FJ6",
    "suite:6BFJ",
    "suite:6PBE",
    "suite:9MMW",
    "suite:KK5P",
    "suite:LX3P",
    "suite:M2N8/00",
    "suite:M2N8/01",
    "suite:M5DY",
    "suite:Q9WF",
    "suite:RZP5",
    "suite:SBG9",
    "suite:V9D5",
    "suite:X38W",
    "suite:XW4D",
)
_CURATED_COMPLEX_KEYS = (
    "curated:complex_key_alias",
    "curated:complex_key_mapping",
    "curated:complex_key_nested",
    "curated:complex_key_sequence",
    "curated:tagged_inside_complex_key",
)
_CURATED_CUSTOM_TAGS = (
    "curated:merge_tagged_source",
    "curated:tagged_collections",
    "curated:tagged_inside_complex_key",
    "curated:tagged_keys",
    "curated:tagged_scalars",
)
# Keys that walk() lists more than once: repeated in the source, or distinct
# scalars that load as one Python key. A repeated key whose values differ in
# kind shows up as one leaf on the way to another.
_CURATED_REPEATED_KEYS = (
    "curated:duplicate_replaces_collection",
    "curated:duplicate_replaces_scalar",
    "curated:duplicates",
    "curated:duplicates_folded",
    "curated:duplicates_nested",
    "curated:key_big_float_and_int",
    "curated:key_fold_1_1_bools",
    "curated:key_fold_bool_and_int",
    "curated:key_fold_null",
    "curated:key_fold_numbers",
)
_TIMESTAMP_INPUTS = (
    "curated:timestamp_key",
    "curated:timestamps",
    "suite:M5DY",
    "suite:RZT7",
    "suite:UGM3",
)

KNOWN_DISAGREEMENTS: list[Known] = [
    Known("D1", EAGER_PATHS, _TIMESTAMP_INPUTS, TIMESTAMP_OPTIONS),
    Known(
        "D2",
        EAGER_PATHS,
        ("curated:merge_tagged_source",),
        ("tags_registry", "tag_handler"),
    ),
    Known(
        "D3",
        EAGER_PATHS,
        ("curated:tagged_inside_complex_key",),
        TAG_RESOLUTION_OPTIONS,
    ),
    Known(
        "D5",
        ("walk()",),
        (
            "curated:alias_key",
            "curated:empty_key",
            "curated:merge_after_own_key",
            "curated:merge_alias",
            "curated:merge_in_sequence",
            "curated:merge_inline",
            "curated:merge_list",
            "curated:merge_nested",
            "curated:merge_repeated",
            "curated:merge_tagged_source",
            *_CURATED_COMPLEX_KEYS,
            *_CURATED_REPEATED_KEYS,
            *_SUITE_COMPLEX_KEYS,
            # Merges, alias keys and empty keys.
            "suite:26DV",
            "suite:6M2F",
            "suite:CFD4",
            "suite:DFF7",
            "suite:E76Z",
            "suite:FH7J",
            "suite:FRK4",
            "suite:NHX8",
            "suite:NKF9",
            "suite:PW8X",
            "suite:S3PD",
            "suite:SM9W/01",
            "suite:UKK6/00",
            "suite:WZ62",
        ),
    ),
    Known("D6", ("view[key]",), _CURATED_COMPLEX_KEYS + _SUITE_COMPLEX_KEYS),
    # Round-trip reads skip tag resolution as a whole, which on the tagged merge
    # source also means they merge where loads keeps '<<' (that is D14 there,
    # not D2: the order of merge and handler never comes up).
    Known(
        "D14",
        ROUND_TRIP_PATHS,
        _CURATED_CUSTOM_TAGS + _SUITE_CUSTOM_TAGS,
        TAG_RESOLUTION_OPTIONS,
    ),
    Known(
        "D15",
        ("round_trip.to_dict", "round_trip.node.value", "round_trip[i]", "walk()"),
        (
            "curated:explicit_empty_document",
            "curated:multi_document_empty_middle",
            "curated:trailing_empty_document",
            *_SUITE_EMPTY_DOCUMENT_STREAMS,
            *_SUITE_ONLY_EMPTY_DOCUMENTS,
        ),
    ),
    Known(
        "D16",
        ROUND_TRIP_PATHS,
        _CURATED_COMPLEX_KEYS + _SUITE_COMPLEX_KEYS,
        ("reject_complex_keys",),
    ),
]


def causes_of(option_name: str, input_key: str, path: str) -> list[str]:
    """The D-numbers the rules give a disagreeing (option set, input, path)."""
    found = {
        entry.disagreement
        for entry in KNOWN_DISAGREEMENTS
        if option_name in entry.options
        and input_key in entry.inputs
        and path in entry.paths
    }
    return sorted(found, key=lambda number: int(number[1:]))


# -- The record of what disagreeing paths produce ------------------------------

# Every disagreeing (option set, input, path) with the D-numbers its rules give
# and a fingerprint of exactly what it produces. The net fails when a recorded
# path starts agreeing (stale), produces anything else (a new difference), or
# when an unrecorded path disagrees. After a deliberate change, regenerate with
# UPDATE_KNOWN_DISAGREEMENTS=1 and review the diff of the file: it names every
# path whose output moved. A triple carrying two D-numbers stays recorded until
# both are fixed; fixing one changes its output, so the record has to follow.
RECORD_FILE = (
    pathlib.Path(__file__).resolve().parents[1]
    / "data"
    / ("data_paths_agree_known.json")
)
UPDATING_RECORD = os.environ.get("UPDATE_KNOWN_DISAGREEMENTS") == "1"


def _record_key(option_name: str, input_key: str, path: str) -> str:
    return f"{option_name} | {input_key} | {path}"


def _read_record() -> dict[str, dict[str, Any]]:
    """The record file, or nothing yet when it does not exist."""
    if not RECORD_FILE.exists():
        return {}
    return json.loads(RECORD_FILE.read_text(encoding="utf-8"))


RECORD = _read_record()
# The recorded triples by (option set, input), for the expected-failure marks.
RECORDED_CASES: dict[tuple[str, str], dict[str, dict[str, Any]]] = {}
for _key, _entry in RECORD.items():
    _option_name, _input_key, _path = _key.split(" | ")
    RECORDED_CASES.setdefault((_option_name, _input_key), {})[_path] = _entry

# What a run with UPDATE_KNOWN_DISAGREEMENTS=1 found, by the cases it ran.
_FRESH_RECORD: dict[tuple[str, str], dict[str, dict[str, Any]]] = {}


def _preview(outcome: Outcome) -> str:
    """The start of an outcome's reading, enough to see what changed in a diff."""
    shown = outcome.describe()
    return shown if len(shown) <= 160 else shown[:157] + "..."


def _record_entry(
    option_name: str, input_key: str, path: str, mismatch: Mismatch
) -> dict[str, Any]:
    """One record entry: the causes, and fingerprints of both sides of the mismatch.

    Pinning the expected side as well means a change to the reference fails
    too, even when the disagreeing path itself still produces the same.
    """
    return {
        "disagreements": causes_of(option_name, input_key, path),
        "digest": mismatch.got.digest(),
        "outcome": _preview(mismatch.got),
        "expected_digest": mismatch.expected.digest(),
        "expected": _preview(mismatch.expected),
    }


@pytest.fixture(scope="module", autouse=True)
def _write_fresh_record() -> Iterator[None]:
    """With UPDATE_KNOWN_DISAGREEMENTS=1, rewrite the record for the cases that ran."""
    yield
    if not UPDATING_RECORD or not _FRESH_RECORD:
        return

    # Keep the entries of cases this run did not reach (a ``-k`` selection,
    # or the suite cases when the submodule is absent).
    merged = {
        key: entry
        for key, entry in _read_record().items()
        if tuple(key.split(" | ")[:2]) not in _FRESH_RECORD
    }
    for (option_name, input_key), by_path in _FRESH_RECORD.items():
        for path, entry in by_path.items():
            merged[_record_key(option_name, input_key, path)] = entry

    text = json.dumps(dict(sorted(merged.items())), indent=2, ensure_ascii=False)
    RECORD_FILE.write_text(text + "\n", encoding="utf-8")


class KnownDisagreement(AssertionError):
    """Raised when every mismatch in a case is a recorded one, for the strict xfail."""


def _net_params(input_ids: Iterable[str], prefix: str) -> list[Any]:
    """The (option set, input) grid, with recorded disagreements as strict xfails."""
    params = []
    for option_name in OPTION_SETS:
        for input_id in input_ids:
            input_key = f"{prefix}{input_id}"
            marks = []
            recorded = RECORDED_CASES.get((option_name, input_key))
            # While regenerating the record, every case just records and passes.
            if recorded and not UPDATING_RECORD:
                numbers = {
                    n for entry in recorded.values() for n in entry["disagreements"]
                }
                reason = "; ".join(
                    f"{n}: {DISAGREEMENTS[n]}"
                    for n in sorted(numbers, key=lambda number: int(number[1:]))
                )
                marks.append(
                    pytest.mark.xfail(
                        strict=True, raises=KnownDisagreement, reason=reason
                    )
                )
            params.append(
                pytest.param(
                    option_name, input_key, marks=marks, id=f"{option_name}:{input_id}"
                )
            )
    return params


@pytest.fixture(scope="module")
def include_dir(tmp_path_factory: pytest.TempPathFactory) -> pathlib.Path:
    """An empty directory for the include and secret loads to resolve against."""
    return tmp_path_factory.mktemp("data_paths_agree")


def _source_for(input_key: str) -> bytes:
    """The bytes of a curated input or a suite case by its key."""
    if input_key.startswith("suite:"):
        return SUITE_CASES[input_key.removeprefix("suite:")]
    return CURATED[input_key.removeprefix("curated:")].encode()


def _assert_paths_agree(
    option_name: str, input_key: str, include_dir: pathlib.Path
) -> None:
    """Every path agrees, or produces exactly what the record says it does."""
    call = LoadCall(_source_for(input_key), OPTION_SETS[option_name], include_dir)
    mismatches = compare_paths(call)

    if UPDATING_RECORD:
        # A disagreement no rule explains is a new bug, not something to record.
        unexplained = {
            path: str(mismatch)
            for path, mismatch in mismatches.items()
            if not causes_of(option_name, input_key, path)
        }
        assert not unexplained, f"paths disagree with no known cause: {unexplained}"
        _FRESH_RECORD[(option_name, input_key)] = {
            path: _record_entry(option_name, input_key, path, mismatch)
            for path, mismatch in mismatches.items()
        }
        return

    recorded = RECORDED_CASES.get((option_name, input_key), {})
    unexplained = {
        path: str(mismatch)
        for path, mismatch in mismatches.items()
        if path not in recorded
    }
    stale = sorted(path for path in recorded if path not in mismatches)
    changed = {
        path: (
            f"now {mismatch} ; recorded got {recorded[path]['outcome']}, "
            f"expected {recorded[path]['expected']}"
        )
        for path, mismatch in mismatches.items()
        if path in recorded
        and (
            mismatch.got.digest() != recorded[path]["digest"]
            or mismatch.expected.digest() != recorded[path]["expected_digest"]
        )
    }
    assert not unexplained, f"paths disagree: {unexplained}"
    assert not stale, f"recorded disagreements now agree, regenerate: {stale}"
    assert not changed, f"recorded disagreements produce something else: {changed}"

    if mismatches:
        raise KnownDisagreement(str({path: str(m) for path, m in mismatches.items()}))


@pytest.mark.parametrize(
    ("option_name", "input_key"),
    _net_params(CURATED, "curated:"),
)
def test_curated_input_reads_the_same_on_every_path(
    option_name: str, input_key: str, include_dir: pathlib.Path
) -> None:
    """A curated input loads to the same data on every path under each option set."""
    _assert_paths_agree(option_name, input_key, include_dir)


@pytest.mark.skipif(not SUITE_CASES, reason="YAML test suite submodule not checked out")
@pytest.mark.parametrize(
    ("option_name", "input_key"), _net_params(SUITE_CASES, "suite:")
)
def test_suite_case_reads_the_same_on_every_path(
    option_name: str, input_key: str, include_dir: pathlib.Path
) -> None:
    """A valid YAML test suite case loads to the same data on every path under each option set."""
    _assert_paths_agree(option_name, input_key, include_dir)


def test_record_and_rules_name_only_real_inputs_paths_and_options() -> None:
    """Every input, path and option set the rules and the record name exists."""
    named = {key.split(" | ")[1] for key in RECORD}
    named |= {input_key for entry in KNOWN_DISAGREEMENTS for input_key in entry.inputs}

    unknown_prefix = sorted(
        key for key in named if not key.startswith(("curated:", "suite:"))
    )
    assert not unknown_prefix, f"inputs with an unknown prefix: {unknown_prefix}"

    curated = {f"curated:{name}" for name in CURATED}
    assert not {key for key in named if key.startswith("curated:")} - curated

    # Without the submodule there is nothing to check suite ids against.
    if SUITE_CASES:
        suite = {f"suite:{case_id}" for case_id in SUITE_CASES}
        assert not {key for key in named if key.startswith("suite:")} - suite

    for key in RECORD:
        option_name, _input_key, path = key.split(" | ")
        assert option_name in OPTION_SETS, key
        assert path in PATHS, key
    for entry in KNOWN_DISAGREEMENTS:
        assert entry.disagreement in DISAGREEMENTS
        assert set(entry.paths) <= set(PATHS), entry
        assert set(entry.options) <= set(OPTION_SETS), entry


@pytest.mark.skipif(UPDATING_RECORD, reason="the record is being regenerated")
def test_record_names_the_causes_the_rules_give() -> None:
    """Each recorded disagreement carries exactly the D-numbers the rules give it now."""
    drifted = {
        key: (entry["disagreements"], causes_of(*key.split(" | ")))
        for key, entry in RECORD.items()
        if entry["disagreements"] != causes_of(*key.split(" | "))
    }
    assert not drifted, f"recorded causes differ from the rules, regenerate: {drifted}"


# -- Targeted disagreements --------------------------------------------------

# Each recorded disagreement in its smallest form, as a strict expected failure,
# so the step that fixes one has to flip its marker here too.

ANNOTATED = yamlrocks.OPT_ANNOTATED
AST_LOAD_FLAGS = {
    "annotated": yamlrocks.OPT_ANNOTATED,
    "includes": yamlrocks.OPT_INCLUDES,
    "secrets": yamlrocks.OPT_SECRETS,
    "env_var": yamlrocks.OPT_ENV_VAR,
}


def _ast_load(
    path_name: str, source: str, option: int, tmp_path: pathlib.Path, **kwargs: Any
) -> Any:
    """Load through one of the AST paths that take ``loads``'s keyword arguments."""
    option |= AST_LOAD_FLAGS[path_name]
    return yamlrocks.loads(source, option=option, include_dir=tmp_path, **kwargs)


@pytest.mark.xfail(
    strict=True, raises=AssertionError, reason=f"D1: {DISAGREEMENTS['D1']}"
)
@pytest.mark.parametrize("path_name", ["includes", "secrets", "env_var"])
def test_d1_timestamps_on_config_tag_loads(
    path_name: str, tmp_path: pathlib.Path
) -> None:
    """OPT_TIMESTAMPS types a date on the include, secret and env_var loads as on loads."""
    source = "a: 2020-01-01\n"
    expected = yamlrocks.loads(source, option=yamlrocks.OPT_TIMESTAMPS)

    got = _ast_load(path_name, source, yamlrocks.OPT_TIMESTAMPS, tmp_path)
    assert canonical(got) == canonical(expected)


@pytest.mark.xfail(
    strict=True,
    raises=AssertionError,
    reason=f"D1: {DISAGREEMENTS['D1']} (annotated: documented, may stay by design)",
)
def test_d1_timestamps_on_annotated_loads() -> None:
    """OPT_TIMESTAMPS types a date on an annotated load as on loads."""
    source = "a: 2020-01-01\n"
    expected = yamlrocks.loads(source, option=yamlrocks.OPT_TIMESTAMPS)

    got = yamlrocks.loads(source, option=yamlrocks.OPT_TIMESTAMPS | ANNOTATED)
    assert canonical(got) == canonical(expected)


@pytest.mark.xfail(
    strict=True, raises=AssertionError, reason=f"D2: {DISAGREEMENTS['D2']}"
)
@pytest.mark.parametrize("path_name", ["annotated", "includes"])
def test_d2_handled_tag_on_merge_source(path_name: str, tmp_path: pathlib.Path) -> None:
    """A tag handler on a merge source gives the same data on the AST loads as on loads."""
    source = "<<: !t {a: 1}\nb: 2\n"
    tags = {"!t": lambda _value: {"z": 9}}
    expected = yamlrocks.loads(source, tags=tags)

    got = _ast_load(path_name, source, 0, tmp_path, tags=tags)
    assert canonical(got) == canonical(expected)


@pytest.mark.xfail(
    strict=True, raises=AssertionError, reason=f"D3: {DISAGREEMENTS['D3']}"
)
@pytest.mark.parametrize("path_name", ["annotated", "includes"])
@pytest.mark.parametrize(
    "source",
    ["? [!up foo]\n: 1\n", "x: &k [!up foo]\n? *k\n: 1\n"],
    ids=["direct", "through_alias"],
)
def test_d3_handled_tag_inside_collection_key(
    path_name: str, source: str, tmp_path: pathlib.Path
) -> None:
    """A tag handler runs inside a collection key on the AST loads as on loads."""
    tags = {"!up": _upper_if_text}
    expected = yamlrocks.loads(source, tags=tags)

    got = _ast_load(path_name, source, 0, tmp_path, tags=tags)
    assert canonical(got) == canonical(expected)


def _alias_shares_its_anchor(data: Any) -> bool:
    """Whether the alias ``b`` is the very object anchored at ``a``."""
    return data["a"] is data["b"]


@pytest.mark.xfail(
    strict=True,
    raises=AssertionError,
    reason=f"D4: {DISAGREEMENTS['D4']}",
)
@pytest.mark.parametrize("path_name", ["annotated", "includes", "round_trip.to_dict"])
def test_d4_alias_identity(path_name: str, tmp_path: pathlib.Path) -> None:
    """An alias is its anchor's object, or a copy of it, alike on every path."""
    source = "a: &x [1]\nb: *x\n"
    expected = _alias_shares_its_anchor(yamlrocks.loads(source))

    if path_name == "round_trip.to_dict":
        data = yamlrocks.loads(source, option=RT).to_dict()
    else:
        data = _ast_load(path_name, source, 0, tmp_path)
    assert _alias_shares_its_anchor(data) is expected


@pytest.mark.xfail(
    strict=True, raises=AssertionError, reason=f"D5: {DISAGREEMENTS['D5']}"
)
@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            "base: &b {x: 1}\nm:\n  <<: *b\n  y: 2\n",
            [(("base", "x"), 1), (("m", "x"), 1), (("m", "y"), 2)],
            id="merge",
        ),
        pytest.param("a: 1\na: 2\n", [(("a",), 2)], id="repeated_key"),
        pytest.param("? [k]\n: v\n", [((("k",),), "v")], id="complex_key"),
        pytest.param("x: &k a\n*k : 1\n", [(("x",), "a"), (("a",), 1)], id="alias_key"),
        pytest.param(": e\n", [((None,), "e")], id="empty_key"),
    ],
)
def test_d5_walk_lists_the_loaded_data(source: str, expected: list[Any]) -> None:
    """walk() lists one leaf per key the loaded data has, merges applied."""
    assert yamlrocks.loads(source, option=RT).walk() == expected


@pytest.mark.xfail(strict=True, raises=KeyError, reason=f"D6: {DISAGREEMENTS['D6']}")
def test_d6_document_looks_up_every_key_it_lists() -> None:
    """Every key a round-trip document lists can be looked up with [key]."""
    doc = yamlrocks.loads("? [k]\n: t\n", option=RT)

    assert [doc[key] for key in doc.keys()] == ["t"]  # noqa: SIM118


@pytest.mark.xfail(
    strict=True,
    raises=yamlrocks.YAMLRocksSchemaError,
    reason=f"D7: {DISAGREEMENTS['D7']}",
)
@pytest.mark.parametrize(
    "source", ["a: 1\na: 2\n", "1: x\n1.0: y\n"], ids=["repeated", "folded"]
)
def test_d7_schema_counts_loaded_keys(source: str) -> None:
    """maxProperties counts the keys of the loaded data, not the keys in the source."""
    assert len(yamlrocks.loads(source)) == 1

    yamlrocks.loads(source, schema={"type": "object", "maxProperties": 1})


@pytest.mark.xfail(
    strict=True,
    raises=pytest.fail.Exception,
    reason=f"D8: {DISAGREEMENTS['D8']} (may be kept by design)",
)
@pytest.mark.parametrize(
    ("source", "option", "schema"),
    [
        pytest.param(
            "yes: x\n",
            yamlrocks.OPT_YAML_1_1,
            {"type": "object", "required": ["yes"]},
            id="1_1_bool_key_name",
        ),
        pytest.param(
            "a: 2020-01-01\n",
            yamlrocks.OPT_TIMESTAMPS,
            {"type": "object", "properties": {"a": {"type": "string"}}},
            id="date_as_string",
        ),
    ],
)
def test_d8_schema_sees_loaded_values(
    source: str, option: int, schema: dict[str, Any]
) -> None:
    """A schema rejects data whose loaded key or value does not match, whatever its text."""
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(source, option=option, schema=schema)


BIG_FLOAT_AND_INT_KEYS = "9223372036854775808.0: a\n9223372036854775808: b\n"


@pytest.mark.parametrize(
    "path_name", ["loads", "annotated", "includes", "round_trip.to_dict"]
)
def test_big_float_and_int_keys_fold_into_one(
    path_name: str, tmp_path: pathlib.Path
) -> None:
    """An integral float beyond i64 and the big int it equals are one key on every path."""
    if path_name == "loads":
        data = yamlrocks.loads(BIG_FLOAT_AND_INT_KEYS)
    elif path_name == "round_trip.to_dict":
        data = yamlrocks.loads(BIG_FLOAT_AND_INT_KEYS, option=RT).to_dict()
    else:
        data = _ast_load(path_name, BIG_FLOAT_AND_INT_KEYS, 0, tmp_path)

    assert list(data.values()) == ["b"]


@pytest.mark.xfail(
    strict=True,
    raises=pytest.fail.Exception,
    reason=f"D9: {DISAGREEMENTS['D9']}",
)
@pytest.mark.parametrize(
    "extra", [0, ANNOTATED, RT], ids=["loads", "annotated", "round_trip"]
)
def test_d9_duplicate_check_flags_big_float_and_int_keys(extra: int) -> None:
    """OPT_DUPLICATE_KEYS_ERROR flags the pair the loaded data folds into one key."""
    option = yamlrocks.OPT_DUPLICATE_KEYS_ERROR | extra

    with pytest.raises(yamlrocks.YAMLRocksDuplicateKeyError):
        yamlrocks.loads(BIG_FLOAT_AND_INT_KEYS, option=option)


@pytest.mark.xfail(
    strict=True,
    raises=AssertionError,
    reason=f"D14: {DISAGREEMENTS['D14']} (may be kept by design)",
)
@pytest.mark.parametrize(
    ("option", "kwargs"),
    [
        pytest.param(0, {"tags": {"!up": _upper_if_text}}, id="tags"),
        pytest.param(0, {"tag_handler": _prefix_if_text}, id="tag_handler"),
        pytest.param(yamlrocks.OPT_PASSTHROUGH_TAG, {}, id="passthrough_tag"),
    ],
)
def test_d14_round_trip_resolves_custom_tags(
    option: int, kwargs: dict[str, Any]
) -> None:
    """A round-trip snapshot resolves a custom tag the way loads does."""
    source = "a: !up foo\n"

    got = yamlrocks.loads(source, option=option | RT, **kwargs).to_dict()
    assert canonical(got) == canonical(yamlrocks.loads(source, option=option, **kwargs))


@pytest.mark.xfail(
    strict=True, raises=AssertionError, reason=f"D15: {DISAGREEMENTS['D15']}"
)
@pytest.mark.parametrize(
    "source",
    ["a: 1\n---\n---\nb: 2\n", "a: 1\n---\n", "---\n"],
    ids=["empty_middle", "empty_last", "only_empty"],
)
def test_d15_round_trip_keeps_empty_documents(source: str) -> None:
    """A round-trip load keeps an empty document, as None, like loads_all."""
    expected = yamlrocks.loads_all(source)

    # to_dict() gives one document as itself and any other count as a list.
    snapshot = yamlrocks.loads(source, option=RT).to_dict()
    documents = [snapshot] if len(expected) == 1 else snapshot
    assert documents == expected


@pytest.mark.xfail(
    strict=True,
    raises=pytest.fail.Exception,
    reason=f"D10: {DISAGREEMENTS['D10']}",
)
def test_d10_duplicate_check_flags_keys_a_handler_folds() -> None:
    """OPT_DUPLICATE_KEYS_ERROR flags two keys the tag handler turns into one."""
    source = "A: 1\n!up a: 2\n"
    tags = {"!up": _upper_if_text}
    assert yamlrocks.loads(source, tags=tags) == {"A": 2}

    with pytest.raises(yamlrocks.YAMLRocksDuplicateKeyError):
        yamlrocks.loads(source, tags=tags, option=yamlrocks.OPT_DUPLICATE_KEYS_ERROR)


@pytest.mark.xfail(
    strict=True,
    raises=yamlrocks.YAMLRocksSecretNotFoundError,
    reason=f"D13: {DISAGREEMENTS['D13']}",
)
def test_d13_secret_defined_through_merge_key(tmp_path: pathlib.Path) -> None:
    """A secret that secrets.yaml brings in through '<<' resolves like any other."""
    (tmp_path / "secrets.yaml").write_text("base: &b {pw: x}\n<<: *b\n")

    got = yamlrocks.loads(
        "a: !secret pw\n", option=yamlrocks.OPT_SECRETS, include_dir=tmp_path
    )
    assert got == {"a": "x"}


@pytest.mark.xfail(
    strict=True, raises=pytest.fail.Exception, reason=f"D16: {DISAGREEMENTS['D16']}"
)
def test_d16_round_trip_rejects_complex_keys() -> None:
    """OPT_REJECT_COMPLEX_KEYS rejects a complex key on round-trip loads too."""
    option = yamlrocks.OPT_REJECT_COMPLEX_KEYS | RT

    with pytest.raises(yamlrocks.YAMLRocksComplexKeyError):
        yamlrocks.loads("? [a]\n: 1\n", option=option)
