"""Complexity guards: time must grow in step with the input.

Every other test feeds small documents, so an accidentally quadratic loop in
the scanner, parser, composer or emitter passes them all and only shows up when
a user loads a big file. These guards grow one input shape eightfold and fail
when the time grows much faster than that.

The guards measure wall-clock time, which means nothing on an emulated,
instrumented or heavily shared machine. They only run when
``YAMLROCKS_SCALING_GUARDS=1`` is set, which CI does on one native Linux leg
(see ``build-wheels.yaml``). Run them locally with::

    YAMLROCKS_SCALING_GUARDS=1 just test tests/robustness/test_scaling.py -s

The shapes that are quadratic today are kept here as strict expected failures,
so the day one is fixed, its test flips to passing and the marker has to go.

Every test runs under the suite-wide memory cap from ``conftest.py``; the
largest input stays below a few megabytes.
"""

from __future__ import annotations

import functools
import gc
import math
import os
import time
from collections.abc import Callable
from typing import Any

import pytest

import reemit
import yamlrocks

pytestmark = pytest.mark.skipif(
    os.environ.get("YAMLROCKS_SCALING_GUARDS") != "1",
    reason="timing guard, set YAMLROCKS_SCALING_GUARDS=1 to run it",
)

#: How much larger the large input is than the small one.
GROWTH = 8

#: The highest time ratio that still counts as linear. Linear work grows about
#: 8x and quadratic work about 64x; 8 ** 1.5 (about 22.6) sits halfway between
#: them on a log scale. Linear shapes measure 8 to 18 (above 8 because the large
#: input falls out of the CPU caches); the known quadratics measure 33 and up.
MAX_RATIO = GROWTH**1.5

#: Timed runs per size; the fastest one counts, since noise only ever adds time.
#: The small input gets more: its runs are cheap, and a scheduler hiccup of a
#: millisecond is a large share of them.
SMALL_RUNS = 7
LARGE_RUNS = 3

#: Full measurements before a guard gives up. A noisy neighbor can spoil one
#: measurement, it rarely spoils three in a row; a quadratic fails all of them.
ATTEMPTS = 3


def _fastest_run(operation: Callable[[Any], object], data: Any, runs: int) -> float:
    """Return the fastest of ``runs`` timed runs of ``operation(data)``, in seconds."""
    timings = []
    for _ in range(runs):
        start = time.perf_counter()
        operation(data)
        timings.append(time.perf_counter() - start)

    return min(timings)


def measure_growth(
    build: Callable[[int], Any],
    operation: Callable[[Any], object],
    size: int,
) -> float:
    """Return how many times slower ``operation`` gets on an input ``GROWTH`` times larger.

    ``build(size)`` makes the input and ``operation`` is the work being timed.
    The small input runs once first to warm up the code paths and the
    allocator, then each size takes its fastest of several runs. The cyclic
    garbage collector is off while timing: its passes scale with the whole
    Python heap, not with the work under test, and make the ratio jitter.

    For a linear shape, pick ``size`` so the small run takes a few milliseconds;
    below that, timer resolution and cache effects dominate the ratio.
    """
    small = build(size)
    large = build(size * GROWTH)
    operation(small)

    gc_was_enabled = gc.isenabled()
    gc.disable()
    try:
        small_time = _fastest_run(operation, small, SMALL_RUNS)
        large_time = _fastest_run(operation, large, LARGE_RUNS)
    finally:
        if gc_was_enabled:
            gc.enable()

    return large_time / small_time


def assert_scales_linearly(
    build: Callable[[int], Any],
    operation: Callable[[Any], object],
    size: int,
) -> None:
    """Fail when ``operation`` grows clearly faster than its input, on every attempt."""
    ratios = []
    for _ in range(ATTEMPTS):
        ratio = measure_growth(build, operation, size)
        ratios.append(ratio)
        if ratio < MAX_RATIO:
            break

    # Visible with `-s`, and in the captured output when a guard fails.
    print(f"time ratios for {GROWTH}x input: {', '.join(f'{r:.1f}' for r in ratios)}")
    assert min(ratios) < MAX_RATIO, (
        f"{GROWTH}x the input took {min(ratios):.1f}x the time at best "
        f"(limit {MAX_RATIO:.1f}, attempts {[round(r, 1) for r in ratios]}); "
        "this looks superlinear"
    )


# -- Input shapes --------------------------------------------------------------
#
# Each takes a count and returns a document whose length grows linearly with
# it. Deep block nesting is missing on purpose: its indentation already makes
# the document grow with the square of the depth.


def records(count: int) -> bytes:
    """A block mapping of small nested records, the shape of most config files."""
    return b"".join(
        b"record_%d:\n  name: host %d\n  port: %d\n  enabled: true\n  tags: [a, b]\n"
        % (index, index, 8000 + index)
        for index in range(count)
    )


def block_sequence(count: int) -> bytes:
    """A long block sequence of plain scalars, one per line."""
    return b"".join(b"- item number %d\n" % index for index in range(count))


def nan_sequence(count: int) -> bytes:
    """A long block sequence of NaNs, which all differ from each other."""
    return b"- .nan\n" * count


def number_sequence(count: int) -> bytes:
    """A long block sequence of distinct integers and floats."""
    return b"".join(b"- %d\n- %d.5\n" % (index, index) for index in range(count // 2))


def large_integer_triples(count: int) -> bytes:
    """Sequences of integers so large that many of them round to one float."""
    base = 2**62
    return b"".join(
        b"- [%d, %d, %d]\n" % (base + index % 1000, base + index // 1000, base)
        for index in range(count)
    )


def nested_sequence(count: int) -> bytes:
    """A long block sequence of small collections that all differ."""
    return b"".join(
        b"- {id: %d, tags: [a, %d]}\n" % (index, index) for index in range(count)
    )


def two_mappings_in_opposite_order(count: int) -> bytes:
    """A sequence of two long mappings with the same pairs, in opposite order."""
    first = b"".join(b"  k%d: %d\n" % (index, index) for index in range(count))
    second = b"".join(
        b"  k%d: %d\n" % (index, index) for index in reversed(range(count))
    )
    return b"-\n" + first + b"-\n" + second


def two_keys_repeating_one_pair(count: int) -> bytes:
    """Two items whose key is a mapping that repeats one pair over and over."""
    key = b"? {" + b", ".join([b"a: 1"] * count) + b"}\n  : x\n"
    return b"- " + key + b"- " + key


def two_keys_repeating_one_key(count: int) -> bytes:
    """Two items whose key is a mapping of one key with many values, in opposite order."""
    values = [b"a: %d" % index for index in range(count)]
    first = b"? {" + b", ".join(values) + b"}\n  : x\n"
    second = b"? {" + b", ".join(reversed(values)) + b"}\n  : x\n"
    return b"- " + first + b"- " + second


def _nested_mappings(depth: int, through_keys: bool) -> bytes:
    """Two equal items: mappings of 16 pairs, nested ``depth`` deep."""
    siblings = ", ".join(f"k{index}: {index}" for index in range(15))
    nested = "[1, 2, 3]"
    for _ in range(depth):
        nested = (
            f"{{{siblings}, ? {nested} : 0}}"
            if through_keys
            else f"{{{siblings}, deeper: {nested}}}"
        )
    return f"- {nested}\n- {nested}\n".encode()


def two_items_nested_through_values(depth: int) -> bytes:
    """Two equal items of large mappings nested through their values."""
    return _nested_mappings(depth, through_keys=False)


def two_items_nested_through_keys(depth: int) -> bytes:
    """Two equal items of large mappings nested through their keys."""
    return _nested_mappings(depth, through_keys=True)


def two_keys_of_small_mappings_repeating_keys(count: int) -> bytes:
    """Two equal keys: small mappings that repeat one key, nested through it.

    Each level writes its key eight times, the second item in the opposite
    order, so the document grows eightfold with each level. ``count`` is the
    number of innermost keys.
    """
    first = second = "[1, 2, 3]"
    for _ in range(round(math.log(count, 8))):
        first = "{" + ", ".join(f"? {first} : {value}" for value in range(8)) + "}"
        second = (
            "{"
            + ", ".join(f"? {second} : {value}" for value in reversed(range(8)))
            + "}"
        )
    return f"- ? {first}\n  : x\n- ? {second}\n  : x\n".encode()


def enum_of_lists_and_a_long_list(count: int) -> tuple[bytes, dict[str, Any]]:
    """A list that holds a long one, and an enum of as many short lists it is not."""
    document = (
        b"- -1\n- [" + b", ".join(b"%d" % index for index in range(count)) + b"]\n"
    )
    return document, {"enum": [[index, None] for index in range(count)]}


def multi_line_plain_scalar(count: int) -> bytes:
    """One plain scalar folded over many lines."""
    return b"text: first\n" + b"".join(
        b"  word %d word\n" % index for index in range(count)
    )


def block_scalars(count: int) -> bytes:
    """Many literal and folded block scalars of a few lines each."""
    return b"".join(
        b"literal_%d: |\n  line one %d\n  line two\n  line three\n"
        b"folded_%d: >\n  some folded\n  text %d\n" % (index, index, index, index)
        for index in range(count)
    )


def comments(count: int) -> bytes:
    """A mapping with a comment line above and a trailing comment on every key."""
    return b"".join(
        b"# about key %d\nkey_%d: value  # trailing %d\n" % (index, index, index)
        for index in range(count)
    )


def comment_lines_at_odd_columns(count: int) -> bytes:
    """Comment lines in every column, above, between and below nested entries."""
    lines = [b"k:\n  t: |\n    x\n" + b"\n" * count]
    for index in range(count):
        lines.append(b" " * (index % 7) + b"# note\n")
        if index % 4 == 0:
            lines.append(b"  k%d:\n    a: 1\n" % index)
    return b"".join(lines)


def comment_lines_at_odd_columns_document(count: int) -> object:
    """A round-trip document full of comment lines in columns of their own."""
    return round_trip_load(comment_lines_at_odd_columns(count))


def empty_explicit_keys_below_comments(count: int) -> bytes:
    """Comment lines, then as many entries whose explicit key is left empty."""
    return b"# note\n" * count + b"- ?\n  : value\n" * count


def flow_entries_between_blanks(count: int) -> bytes:
    """A long run of blanks in a flow mapping, then many explicit keys left empty."""
    return b"{" + b" " * (count * 20) + b"? : a , " * count + b"}\n"


def whitespace_only_lines(count: int) -> bytes:
    """Lines of only spaces: a run of them, then as many with an item in between."""
    return b"first: 1\n" + b"  \n" * count + b"list:\n" + b"- item\n \n" * count


def documents_between_blank_lines(count: int) -> bytes:
    """Many small documents, with blank lines above and below each `---`."""
    return b"---\n\na: 1\n\n" * count


def anchors_and_aliases(count: int) -> bytes:
    """Many anchors, each referenced by an alias right after it."""
    return b"".join(
        b"source_%d: &anchor_%d {x: %d, y: text}\ncopy_%d: *anchor_%d\n"
        % (index, index, index, index, index)
        for index in range(count)
    )


def merge_keys(count: int) -> bytes:
    """Many mappings that each merge the same base mapping."""
    base = b"base: &base\n  a: 1\n  b: two\n  c: [3]\n"
    return base + b"".join(
        b"entry_%d:\n  <<: *base\n  own: %d\n" % (index, index)
        for index in range(count)
    )


def documents(count: int) -> bytes:
    """A stream of many small documents."""
    return b"".join(
        b"---\nname: document %d\nitems: [1, 2]\n" % index for index in range(count)
    )


def deep_flow_nesting(depth: int, copies: int = 25) -> bytes:
    """A block sequence of ``copies`` flow sequences, each nested ``depth`` levels deep.

    The parser refuses more than 1000 levels, so the large input (eight times
    ``depth``, plus the outer sequence) needs ``depth`` of 124 or less.
    """
    return b"".join(b"- " + b"[" * depth + b"]" * depth + b"\n" for _ in range(copies))


def nested_anchors(depth: int, copies: int = 25) -> bytes:
    """A block sequence of ``copies`` flow sequences, each nested ``depth`` levels deep with an anchor on every level.

    No alias names any of them, so the work must stay in step with the text:
    an anchor that measures or copies all it holds makes it grow with the
    square of ``depth``. The large input needs ``depth`` of 124 or less (see
    `deep_flow_nesting`).
    """
    return b"".join(
        b"- "
        + b"".join(b"&c%dd%d [" % (copy, level) for level in range(depth))
        + b"0"
        + b"]" * depth
        + b"\n"
        for copy in range(copies)
    )


def nested_complex_keys(depth: int, copies: int = 25) -> bytes:
    """A mapping of ``copies`` keys, each a mapping key nested ``depth`` levels deep.

    Every level is a mapping whose key is the next level, so the duplicate-key
    check has a key to compare at each one. The parser refuses more than 1000
    levels, so the large input needs ``depth`` of 124 or less.
    """
    return b"".join(
        b"? " * depth + b"k%d\n: %d\n" % (index, index) for index in range(copies)
    )


def alias_keys(count: int) -> bytes:
    """Many mappings keyed by aliases to two anchored keys that grow with the document.

    One anchored key is a block sequence of ``count`` items and the other a
    scalar of about ``8 * count`` characters, so signing the anchored key again
    for every alias would grow with the square of ``count``. Both are explicit
    keys: the scalar is longer than an implicit key may be.
    """
    items = b"".join(b"    - item %d\n" % index for index in range(count))
    long_scalar = b"x" * (8 * count)
    anchors = (
        b"- ? &items\n" + items + b"  : 0\n- ? &text " + long_scalar + b"\n  : 0\n"
    )
    return anchors + b"- *items : 1\n  *text : 2\n" * count


def long_flow_sequence(count: int) -> bytes:
    """One flow sequence on a single line, like minified JSON."""
    return b"[" + b", ".join(b"%d" % index for index in range(count)) + b"]\n"


def long_flow_mapping(count: int) -> bytes:
    """One flow mapping on a single line, like minified JSON."""
    return (
        b"{"
        + b", ".join(b"k%d: %d" % (index, index) for index in range(count))
        + b"}\n"
    )


def long_flow_empty_values(count: int) -> bytes:
    """One flow mapping on a single line whose entries leave the key or value empty."""
    return (
        b"{"
        + b", ".join(
            b"k%d, e%d: , : v%d" % (index, index, index) for index in range(count)
        )
        + b"}\n"
    )


def big_hex_integer(digits: int) -> bytes:
    """A single hexadecimal integer with many digits."""
    return b"0x" + b"f" * digits + b"\n"


def big_hex_keys(digits: int) -> bytes:
    """Two mapping keys that are one long hexadecimal integer, in two spellings."""
    hex_digits = b"f" * digits
    return b"? 0x" + hex_digits + b"\n: a\n? 0X" + hex_digits.upper() + b"\n: b\n"


def nested_anchors_kept_by_a_merge(depth: int, copies: int = 25) -> object:
    """A round-trip document whose `<<` keeps a list of nested anchored lists.

    Each copy nests ``depth`` anchored flow sequences, and one list aliases
    every one of them. A merge list keeps that list, so reading `"<<"` meets
    each definition through an alias and inside the ones around it. The large
    input needs ``depth`` of 124 or less (see `deep_flow_nesting`).
    """
    lines = []
    aliases = []
    for copy in range(copies):
        names = [f"c{copy}d{level}" for level in range(depth)]
        nest = "".join(f"&{name} [" for name in names) + "0" + "]" * depth
        lines.append(f"n{copy}: {nest}")
        aliases.extend(f"*{name}" for name in names)
    lines.append(f"use: &use [{', '.join(aliases)}]")
    lines.append("m: {<<: [*use, {}]}")
    source = "\n".join(lines) + "\n"
    return yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)


def round_trip_mapping(count: int) -> object:
    """A round-trip document of one long mapping."""
    return round_trip_load(
        b"".join(b"k%d: %d\n" % (index, index) for index in range(count))
    )


def whitespace_only_document(count: int) -> object:
    """A round-trip document full of blank lines that hold a space."""
    return round_trip_load(whitespace_only_lines(count))


def documents_between_blank_lines_document(count: int) -> object:
    """A round-trip document of many documents with blank lines around each."""
    return round_trip_load(documents_between_blank_lines(count))


def anchored_mapping(count: int) -> object:
    """A round-trip document whose values are anchored, or aliases of those."""
    return round_trip_load(
        b"".join(
            b"k%d: &a%d %d\n" % (index, index, index)
            if index % 2 == 0
            else b"k%d: *a%d\n" % (index, index - 1)
            for index in range(count)
        )
    )


def merged_mapping(count: int) -> object:
    """The view of a mapping that has all of its keys through a merge."""
    base = b"".join(b"  k%d: %d\n" % (index, index) for index in range(count))
    return round_trip_load(b"base: &base\n" + base + b"m:\n  <<: *base\n")["m"]


def mapping_with_small_merge(count: int) -> object:
    """The view of a long mapping that has two more keys through a merge."""
    own = b"".join(b"  k%d: %d\n" % (index, index) for index in range(count))
    return round_trip_load(b"base: &base {x: 1, y: 2}\nm:\n  <<: *base\n" + own)["m"]


def handles_of_shrunk_mapping(count: int) -> object:
    """Cursors on all entries of a long mapping, taken before its first few were deleted."""
    document = round_trip_mapping(count + 5)
    cursor = document.node
    handles = [cursor[f"k{index}"] for index in range(5, count + 5)]
    for index in range(5):
        del document[f"k{index}"]
    return handles


def mapping_source(count: int) -> bytes:
    """The source of one long mapping."""
    return b"".join(b"k%d: %d\n" % (index, index) for index in range(count))


def merged_mapping_source(count: int) -> bytes:
    """The source of a mapping that has all of its keys through a merge."""
    base = b"".join(b"  k%d: %d\n" % (index, index) for index in range(count))
    return b"base: &base\n" + base + b"m:\n  <<: *base\n"


def python_records(count: int) -> dict[str, Any]:
    """A Python dict of small nested records, the input for ``dumps``."""
    return {
        f"record_{index}": {
            "name": f"host {index}",
            "port": 8000 + index,
            "tags": ["a", "b"],
        }
        for index in range(count)
    }


# -- Load paths ----------------------------------------------------------------


def fast_load(data: bytes) -> object:
    """The fast path: events straight to Python objects."""
    return yamlrocks.loads(data)


def fast_load_rejecting_duplicate_keys(data: bytes) -> object:
    """The fast path, with every mapping key checked for a repeat."""
    return yamlrocks.loads(data, option=yamlrocks.OPT_DUPLICATE_KEYS_ERROR)


def fast_load_warning_on_duplicate_keys(data: bytes) -> object:
    """The fast path, warning about every repeated mapping key."""
    return yamlrocks.loads(data, option=yamlrocks.OPT_DUPLICATE_KEYS_WARN)


def round_trip_load(data: bytes) -> object:
    """The round-trip path: the full AST behind a document."""
    return yamlrocks.loads(data, option=yamlrocks.OPT_ROUND_TRIP)


def annotated_load(data: bytes) -> object:
    """The annotated path: Python objects that carry their source positions."""
    return yamlrocks.loads(data, option=yamlrocks.OPT_ANNOTATED)


def round_trip_to_dict(data: bytes) -> object:
    """The round-trip path, converting the whole document to Python."""
    return yamlrocks.loads(data, option=yamlrocks.OPT_ROUND_TRIP).to_dict()


def round_trip_load_rejecting_duplicate_keys(data: bytes) -> object:
    """The round-trip path, with every mapping key checked for a repeat."""
    return yamlrocks.loads(
        data, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_DUPLICATE_KEYS_ERROR
    )


def edit_and_render(data: bytes) -> object:
    """Load for round-trip, edit, and render the edited tree back to YAML."""
    document = yamlrocks.loads(data, option=yamlrocks.OPT_ROUND_TRIP)
    document["added_by_the_guard"] = "edited"
    return document.to_yaml()


def read_merge_string(document: Any) -> object:
    """Read the `"<<"` entry of the mapping `m` of a round-trip document."""
    return document["m"]["<<"]


def look_up_every_key(container: Any) -> object:
    """Read each key of a round-trip mapping on its own, as item access does."""
    return [container[key] for key in container]


def look_up_missing_keys(container: Any) -> object:
    """Ask a round-trip mapping for as many keys as it has, none of them there."""
    return [f"missing{index}" in container for index in range(len(container))]


def load_and_look_up_every_key(data: bytes) -> object:
    """Look every key up in a document nothing was looked up in before."""
    return look_up_every_key(round_trip_load(data))


def load_and_look_up_merged_keys(data: bytes) -> object:
    """Look every merged key up in a document nothing was looked up in before."""
    return look_up_every_key(round_trip_load(data)["m"])


def look_up_one_merged_key(container: Any) -> object:
    """Read a key a merge brings in, as often as the mapping has keys."""
    return [container["x"] for _ in range(len(container))]


def read_through_cursors(container: Any) -> object:
    """Read the line and the value of each entry through a cursor of its own."""
    cursor = container.node
    nodes = [cursor[key] for key in container]
    return [(node.line, node.value) for node in nodes]


def read_lines(handles: Any) -> object:
    """Read the line of every cursor."""
    return [handle.line for handle in handles]


def unique_items_rejection(data: bytes) -> object:
    """Validate a document whose items are not unique, which has to be refused."""
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match="not unique"):
        unique_items_validation(data)
    return None


def schema_rejection(case: tuple[bytes, dict[str, Any]]) -> object:
    """Validate a document against the schema it comes with, which refuses it."""
    document, schema = case
    with pytest.raises(yamlrocks.YAMLRocksSchemaError):
        yamlrocks.loads(document, schema=schema)
    return None


def unique_items_validation(data: bytes) -> object:
    """Load while validating a schema that demands unique array items."""
    return yamlrocks.loads(data, schema={"type": "array", "uniqueItems": True})


def aliases_and_their_anchors(count: int) -> bytes:
    """A list of ``count`` anchored items, each with an alias to it below."""
    items = "- &x {a: 1}\n- *x\n" * count
    return f"src:\n{items}".encode()


def items_behind_an_alias(count: int) -> bytes:
    """``src`` is an alias of a list of ``count`` items above it."""
    items = "- {a: 1}\n" * count
    return f"base: &b\n{items}src: *b\n".encode()


def extend_with_parsed_items(data: bytes) -> None:
    """Copy all items of a list into another document at once."""
    origin = yamlrocks.loads(data, option=yamlrocks.OPT_ROUND_TRIP)
    doc = yamlrocks.loads(b"l: [0]\n", option=yamlrocks.OPT_ROUND_TRIP)
    doc["l"].extend(origin["src"])


def append_parsed_items(data: bytes) -> None:
    """Copy the items of a list to the end of one in another document, one by one."""
    origin = yamlrocks.loads(data, option=yamlrocks.OPT_ROUND_TRIP)
    items = origin.node["src"]
    doc = yamlrocks.loads(b"l: [0]\n", option=yamlrocks.OPT_ROUND_TRIP)
    for position in range(data.count(b"- ")):
        doc["l"].append(items[position])


# -- Guards for shapes that are linear today -----------------------------------

# Sizes are the small input; the large one is eight times that. They put the
# small run at roughly 5 to 15 milliseconds on a laptop.
LINEAR_CASES = [
    pytest.param(records, fast_load, 2500, id="loads-records"),
    pytest.param(block_sequence, fast_load, 10000, id="loads-block-sequence"),
    pytest.param(
        multi_line_plain_scalar, fast_load, 20000, id="loads-multi-line-plain"
    ),
    pytest.param(block_scalars, fast_load, 2500, id="loads-block-scalars"),
    pytest.param(comments, fast_load, 10000, id="loads-comments"),
    pytest.param(anchors_and_aliases, fast_load, 1500, id="loads-anchors"),
    pytest.param(merge_keys, fast_load, 2500, id="loads-merge-keys"),
    pytest.param(
        functools.partial(deep_flow_nesting, copies=200),
        fast_load,
        100,
        id="loads-deep-flow",
    ),
    pytest.param(
        functools.partial(nested_anchors, copies=200),
        fast_load,
        100,
        id="loads-nested-anchors",
    ),
    pytest.param(
        functools.partial(nested_complex_keys, copies=100),
        fast_load_rejecting_duplicate_keys,
        120,
        id="loads-duplicate-keys-error-nested-keys",
    ),
    pytest.param(
        functools.partial(nested_complex_keys, copies=100),
        fast_load_warning_on_duplicate_keys,
        120,
        id="loads-duplicate-keys-warn-nested-keys",
    ),
    pytest.param(documents, yamlrocks.loads_all, 2000, id="loads_all-documents"),
    pytest.param(python_records, yamlrocks.dumps, 2000, id="dumps-records"),
    pytest.param(records, round_trip_load, 1000, id="round-trip-records"),
    pytest.param(
        block_sequence, round_trip_load, 10000, id="round-trip-block-sequence"
    ),
    pytest.param(
        multi_line_plain_scalar,
        round_trip_load,
        20000,
        id="round-trip-multi-line-plain",
    ),
    pytest.param(comments, round_trip_load, 2500, id="round-trip-comments"),
    pytest.param(
        comment_lines_at_odd_columns,
        round_trip_load,
        5000,
        id="round-trip-comment-lines-at-odd-columns",
    ),
    pytest.param(
        comment_lines_at_odd_columns_document,
        reemit.emit_from_tree,
        20000,
        id="round-trip-rebuild-comment-lines-at-odd-columns",
    ),
    pytest.param(
        empty_explicit_keys_below_comments,
        round_trip_load,
        2500,
        id="round-trip-empty-explicit-keys-below-comments",
    ),
    pytest.param(
        flow_entries_between_blanks,
        round_trip_load,
        2500,
        id="round-trip-flow-entries-between-blanks",
    ),
    pytest.param(
        whitespace_only_lines,
        round_trip_load,
        5000,
        id="round-trip-whitespace-only-lines",
    ),
    pytest.param(
        whitespace_only_document,
        reemit.emit_from_tree,
        10000,
        id="round-trip-rebuild-whitespace-only-lines",
    ),
    pytest.param(
        documents_between_blank_lines,
        round_trip_load,
        2500,
        id="round-trip-documents-between-blank-lines",
    ),
    pytest.param(
        documents_between_blank_lines_document,
        reemit.emit_from_tree,
        5000,
        id="round-trip-rebuild-documents-between-blank-lines",
    ),
    pytest.param(anchors_and_aliases, round_trip_load, 1000, id="round-trip-anchors"),
    pytest.param(deep_flow_nesting, round_trip_load, 120, id="round-trip-deep-flow"),
    pytest.param(
        long_flow_sequence, round_trip_load, 10000, id="round-trip-long-flow-sequence"
    ),
    pytest.param(
        long_flow_mapping, round_trip_load, 10000, id="round-trip-long-flow-mapping"
    ),
    pytest.param(
        long_flow_empty_values,
        round_trip_load,
        5000,
        id="round-trip-long-flow-empty-values",
    ),
    pytest.param(
        alias_keys,
        round_trip_load_rejecting_duplicate_keys,
        1000,
        id="round-trip-duplicate-keys-error-alias-keys",
    ),
    pytest.param(
        nested_anchors_kept_by_a_merge,
        read_merge_string,
        100,
        id="round-trip-kept-merge-list-nested-anchors",
    ),
    pytest.param(
        round_trip_mapping, look_up_every_key, 5000, id="round-trip-look-up-every-key"
    ),
    pytest.param(
        round_trip_mapping,
        look_up_missing_keys,
        5000,
        id="round-trip-look-up-missing-keys",
    ),
    # The cases above reuse one document, so only its first run builds an
    # index. These two load a new one each run and time that first pass.
    pytest.param(
        mapping_source,
        load_and_look_up_every_key,
        2500,
        id="round-trip-first-look-up-every-key",
    ),
    pytest.param(
        merged_mapping_source,
        load_and_look_up_merged_keys,
        1000,
        id="round-trip-first-look-up-merged-keys",
    ),
    pytest.param(
        round_trip_mapping, read_through_cursors, 2500, id="round-trip-cursors"
    ),
    pytest.param(
        anchored_mapping, look_up_every_key, 2500, id="round-trip-look-up-aliases"
    ),
    pytest.param(
        anchored_mapping, read_through_cursors, 1500, id="round-trip-cursors-anchors"
    ),
    pytest.param(
        merged_mapping, look_up_every_key, 2500, id="round-trip-look-up-merged-keys"
    ),
    pytest.param(
        merged_mapping, read_through_cursors, 1000, id="round-trip-cursors-merged-keys"
    ),
    pytest.param(
        mapping_with_small_merge,
        look_up_missing_keys,
        2500,
        id="round-trip-look-up-missing-keys-small-merge",
    ),
    pytest.param(
        mapping_with_small_merge,
        look_up_one_merged_key,
        2500,
        id="round-trip-look-up-merged-key-small-merge",
    ),
    pytest.param(
        handles_of_shrunk_mapping,
        read_lines,
        5000,
        id="round-trip-cursors-after-deletes",
    ),
    pytest.param(
        block_sequence, unique_items_validation, 5000, id="schema-unique-items"
    ),
    pytest.param(
        nan_sequence, unique_items_validation, 5000, id="schema-unique-items-nan"
    ),
    pytest.param(
        number_sequence, unique_items_validation, 5000, id="schema-unique-items-numbers"
    ),
    pytest.param(
        nested_sequence, unique_items_validation, 2500, id="schema-unique-items-nested"
    ),
    pytest.param(
        two_keys_repeating_one_pair,
        unique_items_rejection,
        2500,
        id="schema-unique-items-repeated-pair",
    ),
    pytest.param(
        two_keys_repeating_one_key,
        unique_items_rejection,
        2500,
        id="schema-unique-items-repeated-key",
    ),
    pytest.param(
        two_items_nested_through_values,
        unique_items_rejection,
        60,
        id="schema-unique-items-nested-values",
    ),
    pytest.param(
        two_items_nested_through_keys,
        unique_items_rejection,
        60,
        id="schema-unique-items-nested-keys",
    ),
    pytest.param(
        two_keys_of_small_mappings_repeating_keys,
        unique_items_rejection,
        8**4,
        id="schema-unique-items-repeated-key-small-mappings",
    ),
    pytest.param(
        enum_of_lists_and_a_long_list,
        schema_rejection,
        2500,
        id="schema-enum-many-options",
    ),
    pytest.param(
        large_integer_triples,
        unique_items_validation,
        2500,
        id="schema-unique-items-large-integers",
    ),
    pytest.param(
        two_mappings_in_opposite_order,
        unique_items_rejection,
        2500,
        id="schema-unique-items-large-mappings",
    ),
    pytest.param(records, annotated_load, 500, id="annotated-records"),
    pytest.param(merge_keys, annotated_load, 1000, id="annotated-merge-keys"),
    pytest.param(
        functools.partial(nested_anchors, copies=40),
        annotated_load,
        120,
        id="annotated-nested-anchors",
    ),
    pytest.param(block_scalars, annotated_load, 1000, id="annotated-block-scalars"),
    pytest.param(
        long_flow_sequence, annotated_load, 20000, id="annotated-long-flow-sequence"
    ),
    pytest.param(
        long_flow_mapping, annotated_load, 5000, id="annotated-long-flow-mapping"
    ),
    pytest.param(records, edit_and_render, 1000, id="edited-to_yaml-records"),
    pytest.param(comments, edit_and_render, 2500, id="edited-to_yaml-comments"),
    pytest.param(big_hex_integer, fast_load, 250000, id="loads-big-hex-integer"),
    pytest.param(
        big_hex_integer, round_trip_to_dict, 250000, id="round-trip-big-hex-integer"
    ),
    pytest.param(
        big_hex_integer, annotated_load, 250000, id="annotated-big-hex-integer"
    ),
    pytest.param(
        big_hex_keys,
        round_trip_to_dict,
        125000,
        id="round-trip-big-hex-keys",
    ),
    pytest.param(
        big_hex_keys,
        fast_load_warning_on_duplicate_keys,
        125000,
        id="loads-duplicate-keys-warn-big-hex-keys",
    ),
    pytest.param(
        aliases_and_their_anchors,
        extend_with_parsed_items,
        500,
        id="extend-with-aliases-of-another-document",
    ),
    pytest.param(
        aliases_and_their_anchors,
        append_parsed_items,
        500,
        id="append-aliases-of-another-document",
    ),
    pytest.param(
        items_behind_an_alias,
        extend_with_parsed_items,
        500,
        id="extend-with-items-behind-an-alias",
    ),
]


@pytest.mark.parametrize(("build", "operation", "size"), LINEAR_CASES)
def test_time_grows_linearly(build, operation, size):
    """Eight times the input costs about eight times the time, not sixty-four."""
    assert_scales_linearly(build, operation, size)


# -- Known quadratics ----------------------------------------------------------
#
# Measured superlinear today. Each one is a strict expected failure: it must
# fail on the ratio assertion (any other exception is a real failure), and once
# the cause is fixed it passes, which fails the run until the marker is removed.


def _known_quadratic(reason: str) -> pytest.MarkDecorator:
    """Mark a case as quadratic today, failing on the ratio assertion only."""
    return pytest.mark.xfail(strict=True, raises=AssertionError, reason=reason)


# Quadratic work grows 64x here, so sizes are kept small: the large run should
# stay around a tenth of a second. None is known right now.
QUADRATIC_CASES: list[Any] = []


@pytest.mark.parametrize(("build", "operation", "size"), QUADRATIC_CASES)
def test_known_quadratic(build, operation, size):
    """A known quadratic shape still grows superlinearly, until it is fixed."""
    assert_scales_linearly(build, operation, size)
