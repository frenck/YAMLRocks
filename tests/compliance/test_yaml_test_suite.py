"""Compliance and round-trip tests against the official YAML test suite.

The suite (https://github.com/yaml/yaml-test-suite) is a git submodule at
``tests/data/yaml_test_suite/cases/``, tracking its ``data`` branch. Every case
is exercised, including the variants a case stores in numbered subdirectories
(``DE56/00``, ``KH5V/01``, ...); the case id is the path relative to the suite
root. The category auto-skips when the submodule is not checked out, so a plain
``pytest`` stays green without it.

yamlrocks passes the suite in full, so each case is asserted directly against its
filesystem markers, with no recorded baseline of known failures:

* A case marked invalid (it carries an ``error`` file) must be rejected on load.
* Every other (valid) case must load without error, re-emit byte-for-byte in
  round-trip mode, and, when the suite ships a canonical ``in.json``, resolve to
  that value.

A multi-document input is checked both ways: ``loads`` resolves the first
document (matched against the first canonical value), and ``loads_all`` resolves
the whole stream (matched value-for-value against every canonical value), so a
regression in document 2 or later cannot hide.

The other load paths (round-trip, annotated, includes, secrets, env-var, the
``loads_all`` variants, PyYAML compat) do not all share the fast decoder, so a
matrix runs each of them against every case too: an invalid case must be
rejected, a valid one must load to its canonical JSON. The only pairs that
differ are the ones a path accepts by design, listed below as strict expected
failures.

A regression simply fails the
relevant assertion, which is the point; a spec-valid construct yamlrocks ever
chooses not to support would be marked with an explicit ``pytest.mark.xfail``
here, not hidden in a baseline file.
"""

from __future__ import annotations

import itertools
import json
import math
import pathlib
from collections.abc import Callable
from typing import Any

import pytest

import edits
import reemit
import yamlrocks

SUITE_DIR = pathlib.Path(__file__).resolve().parents[1] / "data" / "yaml_test_suite"
CASES_DIR = SUITE_DIR / "cases"
# A case is any directory holding an ``in.yaml``. Most sit at the top level, but
# a case with several variants stores each under a numbered subdirectory, so the
# search recurses and the case id is the path relative to the suite root.
CASES = (
    sorted((p.parent for p in CASES_DIR.rglob("in.yaml")), key=lambda p: p.as_posix())
    if CASES_DIR.is_dir()
    else []
)
CASE_IDS = [c.relative_to(CASES_DIR).as_posix() for c in CASES]

if not CASES:
    # The suite lives in a git submodule (see `.gitmodules`). Without it the
    # corpus is absent, so skip cleanly rather than failing, mirroring the
    # real-world config category.
    pytest.skip(
        "YAML test suite submodule not checked out; run "
        "`git submodule update --init tests/data/yaml_test_suite/cases`",
        allow_module_level=True,
    )

# The suite marks an invalid input with an ``error`` file; everything else is a
# valid document. A canonical ``in.json`` gives the value a valid case must
# resolve to (absent for comment-only or otherwise value-less documents).
_ERROR_IDS = {
    cid for c, cid in zip(CASES, CASE_IDS, strict=True) if (c / "error").exists()
}
ERROR_IDS = sorted(_ERROR_IDS)
VALID_IDS = [cid for cid in CASE_IDS if cid not in _ERROR_IDS]
JSON_IDS = [
    cid
    for c, cid in zip(CASES, CASE_IDS, strict=True)
    if cid not in _ERROR_IDS and (c / "in.json").exists()
]
_JSON_ID_SET = set(JSON_IDS)


def case_bytes(case_id: str) -> bytes:
    """The raw ``in.yaml`` bytes for a case."""
    return (CASES_DIR / case_id / "in.yaml").read_bytes()


def yaml_equal(a, b) -> bool:
    """Deep equality treating NaN==NaN and keeping bool/int distinct."""
    if isinstance(a, float) and isinstance(b, float):
        return a == b or (math.isnan(a) and math.isnan(b))
    if isinstance(a, bool) or isinstance(b, bool):
        return a is b
    if isinstance(a, dict) and isinstance(b, dict):
        return a.keys() == b.keys() and all(yaml_equal(a[k], b[k]) for k in a)
    if isinstance(a, list) and isinstance(b, list):
        return len(a) == len(b) and all(
            yaml_equal(x, y) for x, y in zip(a, b, strict=True)
        )
    return a == b


def canonical_json(case_id: str):
    """The first canonical JSON value for a case.

    An empty ``in.json`` means the stream yields no document, which loads as
    ``None`` (comment-only or empty inputs).
    """
    text = (CASES_DIR / case_id / "in.json").read_text(encoding="utf-8").lstrip()
    if not text:
        return None
    value, _ = json.JSONDecoder().raw_decode(text)
    return value


def canonical_json_all(case_id: str) -> list:
    """Every canonical JSON value for a case, one per document in the stream.

    A multi-document case ships several JSON values in ``in.json``, concatenated
    and whitespace-separated (one per ``---`` document). Decode them in sequence;
    an empty file yields an empty list (no documents).
    """
    text = (CASES_DIR / case_id / "in.json").read_text(encoding="utf-8")
    decoder = json.JSONDecoder()
    values: list = []
    index = 0
    while True:
        while index < len(text) and text[index] in " \t\r\n":
            index += 1
        if index >= len(text):
            return values
        value, index = decoder.raw_decode(text, index)
        values.append(value)


def _load_from_file(option: int) -> Callable[[bytes, pathlib.Path], Any]:
    """A loader that writes the case to disk and loads it with ``load(path)``."""

    def load(source: bytes, tmp_path: pathlib.Path) -> Any:
        path = tmp_path / "in.yaml"
        path.write_bytes(source)
        return yamlrocks.load(path, option=option)

    return load


# The load paths beyond plain ``loads``. They do not all share one grammar
# implementation: the round-trip composer and the tag-resolving AST path take a
# different route through the reader than the fast decoder, so each one is run
# against the whole suite. Plain ``loads`` keeps its own tests above.
LOAD_PATHS: dict[str, Callable[[bytes, pathlib.Path], Any]] = {
    "loads_all": lambda source, _: yamlrocks.loads_all(source),
    "round_trip": lambda source, _: yamlrocks.loads(
        source, option=yamlrocks.OPT_ROUND_TRIP
    ),
    "round_trip_all": lambda source, _: yamlrocks.loads_all(
        source, option=yamlrocks.OPT_ROUND_TRIP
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
    "includes": _load_from_file(yamlrocks.OPT_INCLUDES),
    "includes_round_trip": _load_from_file(
        yamlrocks.OPT_INCLUDES | yamlrocks.OPT_ROUND_TRIP
    ),
    "includes_annotated": _load_from_file(
        yamlrocks.OPT_INCLUDES | yamlrocks.OPT_ANNOTATED
    ),
    # PyYAML compat rejects a second document and reads with the 1.1 schema, so
    # it only takes part in the invalid-case matrix.
    "pyyaml_compat": lambda source, _: yamlrocks.loads(
        source, option=yamlrocks.OPT_PYYAML_COMPAT
    ),
}
# The paths that return one value per document rather than the first one.
STREAM_PATHS = {"loads_all", "round_trip_all", "annotated_all"}
# The paths whose data the valid-case matrix compares to the canonical JSON.
# Plain ``loads_all`` already has its own canonical JSON test above.
VALID_PATHS = sorted(set(LOAD_PATHS) - {"loads_all", "pyyaml_compat"})

# Invalid cases a path accepts by documented design, so they stay:
# ``OPT_PYYAML_COMPAT`` accepts unindented flow content on purpose, the way
# PyYAML does (see the options reference). The tests run these pairs as strict
# expected failures, so a pair that starts being rejected fails until its entry
# is removed.
DOCUMENTED_LENIENT_CASES: list[tuple[str, tuple[str, ...], str]] = [
    ("9C9N", ("pyyaml_compat",), "unindented flow sequence, accepted like PyYAML"),
    ("VJP3/00", ("pyyaml_compat",), "unindented flow mapping, accepted like PyYAML"),
]

_EXPECTED_ACCEPTED = {
    (case_id, path): reason
    for case_id, paths, reason in DOCUMENTED_LENIENT_CASES
    for path in paths
}


def _error_matrix() -> list:
    """Every (path, invalid case) pair, with the known accepted ones marked."""
    params = []
    for path in LOAD_PATHS:
        for case_id in ERROR_IDS:
            marks = []
            if reason := _EXPECTED_ACCEPTED.get((case_id, path)):
                # A missing rejection fails inside ``pytest.raises`` with
                # ``Failed``; any other exception is a new bug, not this one.
                marks.append(
                    pytest.mark.xfail(
                        strict=True, raises=pytest.fail.Exception, reason=reason
                    )
                )
            params.append(
                pytest.param(path, case_id, marks=marks, id=f"{path}:{case_id}")
            )
    return params


def _valid_matrix() -> list:
    """Every (path, valid case) pair the valid-case matrix exercises."""
    return [
        pytest.param(path, case_id, id=f"{path}:{case_id}")
        for path in VALID_PATHS
        for case_id in VALID_IDS
    ]


def _plain(value: Any) -> Any:
    """A loaded value as plain data: a round-trip document becomes its snapshot."""
    if isinstance(value, yamlrocks.YAMLRocksDocument):
        return value.to_dict()
    return value


@pytest.mark.parametrize("case_id", VALID_IDS)
def test_valid_case_loads(case_id):
    """Every valid suite case loads without raising."""
    yamlrocks.loads(case_bytes(case_id))


@pytest.mark.parametrize("case_id", JSON_IDS)
def test_valid_case_matches_canonical_json(case_id):
    """A valid case with a canonical JSON resolves to that value.

    ``loads`` resolves the first document, compared against the first canonical
    value; the all-documents semantics are checked separately below.
    """
    assert yaml_equal(yamlrocks.loads(case_bytes(case_id)), canonical_json(case_id)), (
        f"{case_id} no longer matches its canonical JSON"
    )


@pytest.mark.parametrize("case_id", JSON_IDS)
def test_valid_case_matches_canonical_json_all_documents(case_id):
    """Every document of a case resolves to its canonical JSON value.

    ``loads`` only checks document 1, so a multi-document case (the suite ships
    18 with multi-value ``in.json``) could regress in document 2+ undetected.
    ``loads_all`` compares the whole stream, value-for-value.
    """
    got = yamlrocks.loads_all(case_bytes(case_id))
    want = canonical_json_all(case_id)
    assert len(got) == len(want), (
        f"{case_id}: loaded {len(got)} documents, canonical JSON has {len(want)}"
    )
    assert all(yaml_equal(g, w) for g, w in zip(got, want, strict=True)), (
        f"{case_id} no longer matches its canonical JSON across all documents"
    )


@pytest.mark.parametrize("case_id", VALID_IDS)
def test_valid_case_round_trips_byte_identical(case_id):
    """A valid case re-emits byte-for-byte in round-trip mode."""
    inp = case_bytes(case_id)
    emitted = yamlrocks.loads(inp, option=yamlrocks.OPT_ROUND_TRIP).to_yaml()
    assert emitted == inp, f"{case_id} no longer round-trips byte-for-byte"


# The byte-for-byte test above passes through the cached source of the
# unmodified document. The tree re-emit below runs the emitter on every valid
# case. The cases it renders differently but to the same data are on a
# burn-down baseline (one id per line); the ones whose data it changes are real
# bugs, listed here as strict expected failures with what goes wrong.
REEMIT_BASELINE = pathlib.Path(__file__).with_name(
    "yaml_test_suite_reemit_baseline.txt"
)
_REEMIT_DIFFERENT = reemit.read_baseline(REEMIT_BASELINE)
REEMIT_CHANGES_DATA: dict[str, str] = {}


def _reemit_params() -> list:
    """Every valid case, with the ones whose data the re-emit changes marked."""
    params = []
    for case_id in VALID_IDS:
        marks = []
        if reason := REEMIT_CHANGES_DATA.get(case_id):
            marks.append(
                pytest.mark.xfail(strict=True, raises=AssertionError, reason=reason)
            )
        params.append(pytest.param(case_id, marks=marks, id=case_id))
    return params


@pytest.mark.parametrize("case_id", _reemit_params())
def test_valid_case_reemits_from_tree(case_id):
    """A valid case rendered from its tree reads back the same, byte-for-byte unless baselined."""
    inp = case_bytes(case_id)
    doc = yamlrocks.loads(inp, option=yamlrocks.OPT_ROUND_TRIP)
    emitted = reemit.emit_from_tree(doc)

    # A known data bug is judged on its data alone, so a fix shows up.
    if case_id in REEMIT_CHANGES_DATA:
        reemit.assert_same_data(inp, emitted, name=case_id)
        return

    reemit.assert_reemitted(
        inp,
        emitted,
        known_different=case_id in _REEMIT_DIFFERENT,
        name=case_id,
        baseline=REEMIT_BASELINE,
    )


#: One of every shape a replaced value is written in: nothing at all, plain
#: text, quoted text, and a collection.
REPLACEMENTS = [None, 5, "x: y", [1, {"k": [None]}]]


@pytest.mark.parametrize("case_id", VALID_IDS)
def test_valid_case_survives_a_replaced_value(case_id):
    """Replacing any one value reads back as it does when the whole tree is rendered.

    The edit is written into a copy of the source, so each odd layout in the
    suite is a place where a new value could end up reading as something else.
    """
    inp = case_bytes(case_id)

    def load() -> list[yamlrocks.YAMLRocksDocument]:
        """The stream as one document, and each of its documents on its own."""
        option = yamlrocks.OPT_ROUND_TRIP
        return [
            yamlrocks.loads(inp, option=option),
            *yamlrocks.loads_all(inp, option=option),
        ]

    places = [(at, path) for at, doc in enumerate(load()) for path, _ in doc.walk()]
    for (at, path), value in itertools.product(places, REPLACEMENTS):
        doc = load()[at]
        try:
            edits.node_at(doc, path).value = value
        except ValueError:
            # An alias, or the anchor that one still refers to.
            continue

        output, from_tree = doc.to_yaml(), reemit.emit_from_tree(doc)
        assert reemit.data_of(output) == reemit.data_of(from_tree), (
            f"{case_id}: {path} set to {value!r} wrote {output!r}"
        )


@pytest.mark.parametrize("case_id", VALID_IDS)
def test_valid_case_survives_a_deleted_entry(case_id):
    """Deleting any one entry reads back as it does when the whole tree is rendered.

    The lines of the entry are left out of a copy of the source, so each odd
    layout in the suite is a place where what is left could read as something
    else.
    """
    inp = case_bytes(case_id)

    def load() -> list[yamlrocks.YAMLRocksDocument]:
        """The stream as one document, and each of its documents on its own."""
        option = yamlrocks.OPT_ROUND_TRIP
        return [
            yamlrocks.loads(inp, option=option),
            *yamlrocks.loads_all(inp, option=option),
        ]

    places = [
        (at, path) for at, doc in enumerate(load()) for path, _ in doc.walk() if path
    ]
    for at, path in places:
        doc = load()[at]
        try:
            del edits.container_at(doc, path[:-1])[path[-1]]
        except (ValueError, KeyError, TypeError):
            # An anchor an alias still refers to, a key read through a merge
            # key, or a key that does not survive the trip into Python.
            continue

        output, from_tree = doc.to_yaml(), reemit.emit_from_tree(doc)
        assert reemit.data_of(output) == reemit.data_of(from_tree), (
            f"{case_id}: deleting {path} wrote {output!r}"
        )


#: Where an item goes, given the length of the list, and what it is: plain
#: text, quoted text, and a collection.
INSERTS = [
    (lambda length: length, 5),
    (lambda length: 0, "x: y"),
    (lambda length: length // 2, {"k": [None, [1]]}),
]


@pytest.mark.parametrize("case_id", VALID_IDS)
def test_valid_case_survives_an_added_item(case_id):
    """An item added to any list reads back where it went, as the tree renders it.

    The item is written into a copy of the source, so each odd layout in the
    suite is a place where it could end up in another list, or change the
    items around it.
    """
    inp = case_bytes(case_id)

    def load() -> list[yamlrocks.YAMLRocksDocument]:
        """The stream as one document, and each of its documents on its own."""
        option = yamlrocks.OPT_ROUND_TRIP
        return [
            yamlrocks.loads(inp, option=option),
            *yamlrocks.loads_all(inp, option=option),
        ]

    # Every list holds a value `walk()` gives, or is an empty one it gives.
    lists = dict.fromkeys(
        (at, path[:end])
        for at, doc in enumerate(load())
        for path, _ in doc.walk()
        for end in range(len(path) + 1)
        if isinstance(edits.node_at(doc, path[:end]).value, list)
    )
    for (at, path), (position, value) in itertools.product(lists, INSERTS):
        doc = load()[at]
        before = yamlrocks.loads_all(doc.to_yaml())[0]
        expected = before
        for step in path:
            expected = expected[step]
        index = position(len(expected))
        expected.insert(index, value)
        try:
            edits.container_at(doc, path).insert(index, value)
        except ValueError:
            # A list reached through an alias.
            continue

        output, from_tree = doc.to_yaml(), reemit.emit_from_tree(doc)
        message = f"{case_id}: {value!r} inserted at {path} {index} wrote {output!r}"
        assert reemit.data_of(output) == reemit.data_of(from_tree), message
        assert yamlrocks.loads_all(output)[0] == before, message
        if b"\r" not in inp:
            assert b"\r" not in output, message


#: Which key a new key goes next to, given the keys of the mapping, and the
#: new key and its value: plain text, text that needs quotes, a collection.
KEYED_INSERTS = [
    (lambda keys: {"before": keys[0]}, "new key", 5),
    (lambda keys: {"after": keys[len(keys) // 2]}, "x: y", "- z"),
    (lambda keys: {"after": keys[-1]}, "new key", {"k": [None, [1]]}),
]


#: Cases whose mapping, written from its tree with a key added, does not read
#: back. Not the insert: `view[key] = value` writes the same. The parser refuses
#: an empty flow entry followed by a comma, `{? : , b: 1}` or `{: , b: 1}`,
#: which is valid YAML; the emitter puts the new key behind it.
INSERTED_KEY_UNREADABLE = {
    "DFF7": "a flow `?` entry with an empty key and value, followed by a comma",
    "NKF9": "a flow `:` entry with an empty key and value, followed by a comma",
}


def _inserted_key_params() -> list:
    """Every valid case, with the ones a known parser bug breaks marked."""
    params = []
    for case_id in VALID_IDS:
        marks = []
        if reason := INSERTED_KEY_UNREADABLE.get(case_id):
            marks.append(
                pytest.mark.xfail(
                    strict=True, raises=yamlrocks.YAMLRocksParseError, reason=reason
                )
            )
        params.append(pytest.param(case_id, marks=marks, id=case_id))
    return params


@pytest.mark.parametrize("newline", [b"\n", b"\r\n", b"\r"], ids=["lf", "crlf", "cr"])
@pytest.mark.parametrize("case_id", _inserted_key_params())
def test_valid_case_survives_an_inserted_key(case_id, newline):
    """A key inserted into any mapping reads back as itself, as the tree renders it.

    The key is written into a copy of the source, so each odd layout in the
    suite is a place where it could end up in another mapping, or change the
    entries around it. In `\\r\\n` or `\\r` it is written in those as well.
    """
    inp = case_bytes(case_id)
    if newline != b"\n":
        if b"\r" in inp:
            pytest.skip("the case has carriage returns of its own")
        inp = inp.replace(b"\n", newline)
        try:
            edits.load(inp)
        except yamlrocks.YAMLRocksDecodeError:
            pytest.skip("the case does not read with these line endings")

    def load() -> list[yamlrocks.YAMLRocksDocument]:
        """The stream as one document, and each of its documents on its own."""
        option = yamlrocks.OPT_ROUND_TRIP
        return [
            yamlrocks.loads(inp, option=option),
            *yamlrocks.loads_all(inp, option=option),
        ]

    # Every mapping holds a value `walk()` gives, or is an empty one it gives.
    mappings = dict.fromkeys(
        (at, path[:end])
        for at, doc in enumerate(load())
        for path, _ in doc.walk()
        for end in range(len(path) + 1)
        if isinstance(edits.node_at(doc, path[:end]).value, dict)
    )
    for (at, path), (neighbour, key, value) in itertools.product(
        mappings, KEYED_INSERTS
    ):
        doc = load()[at]
        mapping = edits.container_at(doc, path)
        keys = list(mapping)
        if not keys or key in keys:
            continue
        try:
            mapping.insert(key, value, **neighbour(keys))
        except (ValueError, KeyError, TypeError):
            # A mapping reached through an alias, a key it has only through a
            # merge key, or a key that does not survive the trip into Python.
            continue

        output, from_tree = doc.to_yaml(), reemit.emit_from_tree(doc)
        message = (
            f"{case_id}: {key!r} inserted at {path} {neighbour(keys)} wrote {output!r}"
        )
        assert reemit.data_of(output) == reemit.data_of(from_tree), message
        written = yamlrocks.loads_all(output)[0]
        expected = edits.container_at(doc, ()).to_dict()
        assert written == expected, message
        for step in path:
            written, expected = written[step], expected[step]
        assert list(written) == list(expected), message
        if len(edits.line_breaks_in(inp)) == 1:
            assert edits.line_breaks_in(output) <= edits.line_breaks_in(inp), message


#: What each scalar of a case gets: a tag set, a tag taken away, and each
#: style. An edit a node cannot take is refused, and leaves the case as it was.
RESTYLES: list[tuple[str, Any]] = [
    ("tag", "!t"),
    ("tag", None),
    ("tag", "!!str"),
    *(
        ("style", style)
        for style in ("plain", "single", "double", "literal", "folded", "auto")
    ),
]


@pytest.mark.parametrize("newline", [b"\n", b"\r\n", b"\r"], ids=["lf", "crlf", "cr"])
@pytest.mark.parametrize("case_id", VALID_IDS)
def test_valid_case_survives_a_new_tag_or_style(case_id, newline):
    """A tag or style set on any scalar reads back as itself, as the tree renders it.

    The edit is written into a copy of the source, so each odd layout in the
    suite is a place where a tag or a new text could end up next to something
    that reads it otherwise. In `\r\n` or `\r` it is written in those as well.
    """
    inp = case_bytes(case_id)
    if newline != b"\n":
        if b"\r" in inp:
            pytest.skip("the case has carriage returns of its own")
        inp = inp.replace(b"\n", newline)
        try:
            edits.load(inp)
        except yamlrocks.YAMLRocksDecodeError:
            pytest.skip("the case does not read with these line endings")

    def load() -> list[yamlrocks.YAMLRocksDocument]:
        """The stream as one document, and each of its documents on its own."""
        option = yamlrocks.OPT_ROUND_TRIP
        return [
            yamlrocks.loads(inp, option=option),
            *yamlrocks.loads_all(inp, option=option),
        ]

    places = [
        (at, path)
        for at, doc in enumerate(load())
        for path, _ in doc.walk()
        if edits.node_at(doc, path).style not in ("block", "flow", "alias")
    ]
    for (at, path), (what, value) in itertools.product(places, RESTYLES):
        doc = load()[at]
        before = doc.to_yaml()
        node = edits.node_at(doc, path)
        try:
            setattr(node, what, value)
        except (ValueError, TypeError):
            assert doc.to_yaml() == before, f"{case_id}: refused {what} changed {path}"
            continue

        output, from_tree = doc.to_yaml(), reemit.emit_from_tree(doc)
        message = f"{case_id}: {what} {value!r} at {path} wrote {output!r}"
        assert reemit.data_of(output) == reemit.data_of(from_tree), message
        # A stream reads as its documents with content, and the empty ones
        # read as nothing.
        if repr(doc) == "YAMLRocksDocument(documents=1)":
            assert yamlrocks.loads(output) == doc.to_dict(), message
        else:
            written = [data for data in yamlrocks.loads_all(output) if data is not None]
            assert written == doc.to_dict(), message
        if value != "auto":
            assert getattr(edits.node_at(doc, path), what) == value, message
        if len(edits.line_breaks_in(inp)) == 1:
            assert edits.line_breaks_in(output) <= edits.line_breaks_in(inp), message


@pytest.mark.parametrize("newline", [b"\r\n", b"\r"], ids=["crlf", "cr"])
@pytest.mark.parametrize("case_id", VALID_IDS)
def test_valid_case_keeps_its_line_endings_through_each_edit(case_id, newline):
    """Every kind of edit to a case in `\\r\\n` or `\\r` writes no other line ending.

    An edit that rebuilds a document writes it in the line endings of the
    source as well, next to the text it keeps.
    """
    inp = case_bytes(case_id)
    if b"\r" in inp:
        pytest.skip("the case has carriage returns of its own")
    source = inp.replace(b"\n", newline)
    try:
        edits.load(source)
    except yamlrocks.YAMLRocksDecodeError:
        pytest.skip("the case does not read with these line endings")

    places = edits.find_places(source)
    for edit in edits.EDITS.values():
        edit(source, places)


def test_reemit_lists_name_valid_cases():
    """The re-emit baseline and expected failures name valid cases, sorted."""
    entries = REEMIT_BASELINE.read_text(encoding="utf-8").splitlines()
    listed = [line for line in entries if line and not line.startswith("#")]
    assert listed == sorted(set(listed)), "keep the baseline sorted and unique"
    assert _REEMIT_DIFFERENT.issubset(VALID_IDS)
    assert set(REEMIT_CHANGES_DATA).issubset(VALID_IDS)
    assert not _REEMIT_DIFFERENT & set(REEMIT_CHANGES_DATA), (
        "a case that changes data is an expected failure, not a baseline entry"
    )


@pytest.mark.parametrize("case_id", ERROR_IDS)
def test_error_case_is_rejected(case_id):
    """Every case the suite marks invalid is rejected with a proper decode error.

    The rejection must be a ``YAMLRocksDecodeError`` (the scanner/parser/resolver
    refusing the input), not an incidental ``ValueError``/``TypeError`` from
    conversion or option handling, so a regression that turns a malformed
    document into the wrong kind of failure is caught rather than passing.
    """
    with pytest.raises(yamlrocks.YAMLRocksDecodeError):
        yamlrocks.loads(case_bytes(case_id))


# The error each invalid case is rejected with, one tab-separated line per case
# (id, line, column, message). Rejecting is not enough: which error wins and
# where it points is pinned too, so it cannot change unnoticed.
ERRORS_FILE = pathlib.Path(__file__).with_name("yaml_test_suite_errors.txt")


def _expected_errors() -> dict[str, tuple[int, int, str]]:
    """The listed errors by case id: line, column and message."""
    errors = {}
    for entry in ERRORS_FILE.read_text(encoding="utf-8").splitlines():
        if not entry or entry.startswith("#"):
            continue
        case_id, line, column, message = entry.split("\t")
        errors[case_id] = (int(line), int(column), message)
    return errors


EXPECTED_ERRORS = _expected_errors()


@pytest.mark.parametrize(
    "option",
    [0, yamlrocks.OPT_ROUND_TRIP, yamlrocks.OPT_ANNOTATED],
    ids=["loads", "round_trip", "annotated"],
)
@pytest.mark.parametrize("case_id", ERROR_IDS)
def test_error_case_reports_its_error(case_id, option):
    """An invalid case is rejected with its listed message, at its listed position."""
    line, column, message = EXPECTED_ERRORS[case_id]

    with pytest.raises(yamlrocks.YAMLRocksDecodeError) as error:
        yamlrocks.loads(case_bytes(case_id), option=option)

    assert str(error.value) == f"{message} at line {line}, column {column}"
    assert (error.value.line, error.value.column) == (line, column)


def test_error_list_names_every_invalid_case():
    """The error list names exactly the invalid cases, sorted."""
    entries = ERRORS_FILE.read_text(encoding="utf-8").splitlines()
    listed = [entry.split("\t")[0] for entry in entries if entry and entry[0] != "#"]
    assert listed == sorted(set(listed)), "keep the error list sorted and unique"
    assert listed == ERROR_IDS


@pytest.mark.parametrize(("path", "case_id"), _error_matrix())
def test_error_case_is_rejected_on_every_load_path(path, case_id, tmp_path):
    """Every invalid case is rejected with a decode error on every load path."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError):
        LOAD_PATHS[path](case_bytes(case_id), tmp_path)


@pytest.mark.parametrize(("path", "case_id"), _valid_matrix())
def test_valid_case_loads_on_every_load_path(path, case_id, tmp_path):
    """Every valid case loads on every load path, to its canonical JSON if any.

    A stream path is compared document by document. A round-trip ``loads`` of a
    multi-document stream reads as a list of its non-empty documents, a shape
    the canonical JSON cannot express, so its data is left to ``round_trip_all``.
    """
    value = LOAD_PATHS[path](case_bytes(case_id), tmp_path)
    if case_id not in _JSON_ID_SET:
        return

    if path in STREAM_PATHS:
        got = [_plain(document) for document in value]
        want = canonical_json_all(case_id)
        assert len(got) == len(want), (
            f"{case_id}: loaded {len(got)} documents, canonical JSON has {len(want)}"
        )
        assert all(yaml_equal(g, w) for g, w in zip(got, want, strict=True)), (
            f"{case_id} does not match its canonical JSON on {path}"
        )
        return

    if isinstance(value, yamlrocks.YAMLRocksDocument):
        if len(canonical_json_all(case_id)) != 1:
            return
        # A stream of only empty documents reads as ``[]`` through
        # ``to_dict()``, by design (tests/roundtrip/test_empty_documents.py).
        if canonical_json(case_id) is None and value.to_dict() == []:
            return

    assert yaml_equal(_plain(value), canonical_json(case_id)), (
        f"{case_id} does not match its canonical JSON on {path}"
    )


def test_expected_failure_lists_name_real_pairs():
    """Every listed pair names a real invalid case and a real load path."""
    for case_id, path in _EXPECTED_ACCEPTED:
        assert case_id in _ERROR_IDS, f"{case_id} is not an invalid suite case"
        assert path in LOAD_PATHS, f"{path} is not a load path"

    case_ids = [case_id for case_id, _, _ in DOCUMENTED_LENIENT_CASES]
    assert case_ids == sorted(set(case_ids)), "keep the list sorted and unique"


def test_suite_is_fully_checked_out():
    """Guard against a partial submodule: the suite has hundreds of cases.

    These are floors, not exact counts, so the suite can grow without churn while
    still catching a truncated or missing checkout.
    """
    assert len(CASE_IDS) >= 400
    assert len(VALID_IDS) >= 300
    assert len(ERROR_IDS) >= 90
