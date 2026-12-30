"""Security regression tests.

Covers the historical PyYAML/ruamel.yaml vulnerability classes and the
denial-of-service vectors common to YAML parsers, ensuring YAMLRocks is not
affected:

* arbitrary code execution via ``!!python/object`` tags
  (CVE-2017-18342, CVE-2020-1747, CVE-2020-14343);
* "billion laughs" alias-expansion memory bombs;
* stack exhaustion from deeply nested input;
* infinite recursion from circular includes;
* path/argument handling for the include and secret tags.

Every test runs under the suite-wide memory cap from ``conftest.py``.
"""

from __future__ import annotations

import contextlib
import ctypes
import os
import subprocess
import sys
import time

import pytest

import deep
import opened_file
import yamlrocks
import yamlrocks.compat

# -- Arbitrary code execution (the PyYAML RCE CVEs) --------------------------

RCE_PAYLOADS = [
    b"!!python/object/apply:os.system ['echo pwned']",
    b"!!python/object/apply:subprocess.check_output [['id']]",
    b"!!python/object/new:type [str, [], {}]",
    b"!!python/name:os.system",
    b"x: !!python/object/apply:os.system ['touch /tmp/yamlrocks_pwned']",
]


@pytest.mark.parametrize("payload", RCE_PAYLOADS)
def test_python_object_tags_do_not_execute(payload, tmp_path, monkeypatch):
    """`!!python/object` tags must never construct or call Python objects."""
    called = []
    monkeypatch.setattr("os.system", lambda *a, **k: called.append(a))
    # YAMLRocks has no mechanism to build arbitrary objects; it returns inert data
    # (or raises), and crucially never invokes os.system.
    try:
        yamlrocks.loads(payload)
    except yamlrocks.YAMLRocksDecodeError:
        pass
    assert called == []


def test_python_object_value_is_inert_data():
    """A python/object payload is returned as plain data, not an object."""
    result = yamlrocks.loads(b"!!python/object/apply:os.system ['echo hi']")
    assert result == ["echo hi"]


# -- Billion laughs (alias expansion) ----------------------------------------


def _alias_bomb(width: int, depth: int) -> bytes:
    lines = ["a0: &a0 [" + ", ".join(["x"] * width) + "]"]
    for i in range(1, depth):
        refs = ", ".join([f"*a{i - 1}"] * width)
        lines.append(f"a{i}: &a{i} [{refs}]")
    return ("\n".join(lines) + "\n").encode()


def test_billion_laughs_is_rejected():
    """An exponential alias bomb is rejected instead of exhausting memory."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match=r"too many nodes|alias"):
        yamlrocks.loads(_alias_bomb(width=10, depth=10))


# Alias bombs on the paths that read through the composer and hand the result
# over as data. They must be refused like `loads` refuses them: the same class
# and message, at the same alias. Each entry is the input and the 1-based line
# and column `loads` reports.
_LAUGHS = _alias_bomb(width=9, depth=10).decode()
_DOUBLING = "l0: &l0 {x: 1}\n" + "".join(
    f"l{i}: &l{i} {{a: *l{i - 1}, b: *l{i - 1}}}\n" for i in range(1, 41)
)
_DATA_PATH_BOMBS = {
    "billion laughs": (_LAUGHS, 8, 10),
    "doubling mappings": (_DOUBLING, 21, 24),
    # A wide anchor, so the budget trips after some ten thousand aliases: the
    # composer builds each alias as a node before it is charged, and a narrow
    # anchor would need a million of them, which runs into the memory cap.
    "wide and shallow": (
        "b: &b [" + ", ".join(["1"] * 1000) + "]\nrefs:\n" + "- *b\n" * 20_000,
        9_993,
        3,
    ),
    # The same on one line, where finding each alias's column must not mean
    # counting the line from its start.
    "on one line": (
        "b: &b ["
        + ", ".join(["1"] * 1000)
        + "]\nrefs: ["
        + ", ".join(["*b"] * 20_000)
        + "]\n",
        2,
        39_968,
    ),
    "in a mapping key": (_LAUGHS + "? *a9\n: v\n", 8, 10),
    "in a second document": ("ok: 1\n---\n" + _LAUGHS, 10, 10),
}
_DATA_PATH_OPTIONS = {
    "annotated": yamlrocks.OPT_ANNOTATED,
    "annotated, complex keys rejected": yamlrocks.OPT_ANNOTATED
    | yamlrocks.OPT_REJECT_COMPLEX_KEYS,
    "annotated, duplicate keys rejected": yamlrocks.OPT_ANNOTATED
    | yamlrocks.OPT_DUPLICATE_KEYS_ERROR,
    "secrets, complex keys rejected": yamlrocks.OPT_SECRETS
    | yamlrocks.OPT_REJECT_COMPLEX_KEYS,
}


@pytest.mark.parametrize("bomb", _DATA_PATH_BOMBS)
@pytest.mark.parametrize("option", _DATA_PATH_OPTIONS)
def test_alias_bomb_is_refused_on_the_annotated_path_like_loads(bomb, option, tmp_path):
    """An alias bomb on an annotated or strict tag load raises the error loads raises, at the same alias."""
    source, line, column = _DATA_PATH_BOMBS[bomb]
    flags = _DATA_PATH_OPTIONS[option]
    # Only the secrets load looks in a directory; the others refuse one.
    include_dir = tmp_path if flags & yamlrocks.OPT_SECRETS else None
    with pytest.raises(yamlrocks.YAMLRocksParseError) as err:
        yamlrocks.loads(source, option=flags, include_dir=include_dir)
    assert str(err.value) == (
        "document expands to too many nodes (possible alias bomb) "
        f"at line {line}, column {column}"
    )
    assert (err.value.line, err.value.column, err.value.file) == (line, column, None)


@pytest.mark.parametrize("bomb", ["billion laughs", "doubling mappings"])
def test_alias_bomb_is_refused_by_annotated_loads_all(bomb):
    """loads_all in annotated mode refuses an alias bomb at the alias loads names."""
    source, line, column = _DATA_PATH_BOMBS[bomb]
    with pytest.raises(yamlrocks.YAMLRocksParseError) as err:
        yamlrocks.loads_all(source, option=yamlrocks.OPT_ANNOTATED)
    assert (err.value.line, err.value.column) == (line, column)


def test_compat_reports_the_second_document_before_a_bomb_in_it():
    """Under PyYAML compat the second document is the error, not the bomb inside it."""
    source = _DATA_PATH_BOMBS["in a second document"][0]
    option = yamlrocks.OPT_ANNOTATED | yamlrocks.OPT_PYYAML_COMPAT
    with pytest.raises(yamlrocks.YAMLRocksParseError, match="single document") as err:
        yamlrocks.loads(source, option=option)
    assert (err.value.line, err.value.column) == (2, 1)


def test_annotated_aliases_below_the_budget_still_share_one_object():
    """Heavy but legitimate aliasing loads in annotated mode, each alias the anchor's object."""
    source = _alias_bomb(width=10, depth=6).decode()
    data = yamlrocks.loads(source, option=yamlrocks.OPT_ANNOTATED)
    assert data == yamlrocks.loads(source)
    assert data["a5"][0] is data["a4"]


def test_modest_aliases_still_work():
    """Reasonable, non-pathological alias use is unaffected by the guard."""
    src = b"base: &b {x: 1, y: 2}\nuse1: *b\nuse2: *b\nuse3: *b\n"
    result = yamlrocks.loads(src)
    assert result["use1"] == {"x": 1, "y": 2}
    assert result["use3"] == {"x": 1, "y": 2}


# -- Merge key (`<<`) bombs ---------------------------------------------------


def _merge_list_bomb(levels: int, first: str = "[x, {}]") -> str:
    """A `<<` whose merge list repeats the level before it twice, `levels` times.

    What of each level does not merge (the `x`) stays under `<<` once per
    repeat, so the value kept there doubles with every line.
    """
    lines = [f"a0: &a0 {first}"]
    lines += [f"a{i}: &a{i} [*a{i - 1}, *a{i - 1}]" for i in range(1, levels + 1)]
    lines.append(f"m: {{<<: *a{levels}}}")
    return "\n".join(lines) + "\n"


def _merged_per_line(merges: int, source: str) -> str:
    """`merges` mappings that each merge the anchored `source`, one per line."""
    lines = [f"s: &s {source}"]
    lines += [f"m{i}: {{<<: *s}}" for i in range(merges)]
    return "\n".join(lines) + "\n"


# Merge bombs. A converted alias is one shared object, so a `<<` value that
# repeats something through aliases is cheap to build, but merging it copies
# what it repeats: a merge list doubling its leftovers aborted the
# interpreter at 26 lines, and the same list doubling a mapping that merges
# cleanly ran for hours.
_MERGE_BOMBS = {
    "doubling leftovers": _merge_list_bomb(24),
    "doubling a mapping": _merge_list_bomb(60, first="[{k: v}]"),
}

# A wide anchor merged once per line, which grows with the square of the
# input. Each merge on its own is in budget, so this one copies up to the
# budget before it is refused.
_WIDE_LIST_MERGED_PER_LINE = _merged_per_line(
    20_000, "[" + ", ".join(["x"] * 20_000) + "]"
)

# The reads that merged without a budget, each an expression over `source`:
# `to_dict()`, the converter of a load that resolves tags, and annotated loads.
_MERGE_BOMB_READS = {
    "round-trip to_dict": "yamlrocks.loads(source, option=RT).to_dict()",
    "annotated": "yamlrocks.loads(source, option=yamlrocks.OPT_ANNOTATED)",
    "round-trip loads_all": "[d.to_dict() for d in yamlrocks.loads_all(source, option=RT)]",
    "includes": "yamlrocks.loads(source, option=yamlrocks.OPT_INCLUDES, include_dir='.')",
    "secrets": "yamlrocks.loads(source, option=yamlrocks.OPT_SECRETS, include_dir='.')",
    "env_var": "yamlrocks.loads(source, option=yamlrocks.OPT_ENV_VAR)",
}

# Runs in a subprocess under a memory cap and a timeout, so a regression
# fails the test instead of taking pytest down with it or hanging it.
_MERGE_BOMB_SCRIPT = """
import sys, yamlrocks
# Free-threaded CPython reserves far more address space (see conftest.py).
gil_enabled = getattr(sys, "_is_gil_enabled", lambda: True)()
limit = (1 if gil_enabled else 3) << 30
try:
    import resource
    resource.setrlimit(resource.RLIMIT_AS, (limit, limit))
except (ImportError, ValueError, OSError):
    pass
RT = yamlrocks.OPT_ROUND_TRIP
source = sys.stdin.read()
try:
    {read}
except yamlrocks.YAMLRocksParseError as error:
    print(error)
else:
    print("read without an error")
"""


def _read_merge_bomb(read: str, source: str) -> str:
    """Run `read` over `source` in a capped subprocess; what it printed."""
    proc = subprocess.run(
        [sys.executable, "-c", _MERGE_BOMB_SCRIPT.format(read=read)],
        input=source.encode(),
        capture_output=True,
        timeout=30,
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    return proc.stdout.decode().strip()


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize("bomb", _MERGE_BOMBS)
@pytest.mark.parametrize("read", _MERGE_BOMB_READS)
def test_merge_bomb_is_refused(read, bomb):
    """A merge copying what aliases repeat past the budget raises the alias bomb error."""
    printed = _read_merge_bomb(_MERGE_BOMB_READS[read], _MERGE_BOMBS[bomb])
    assert printed.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize("read", ["round-trip to_dict", "includes", "annotated"])
def test_wide_anchor_merged_per_line_is_refused(read):
    """Merging a wide anchor on every line past the budget raises the alias bomb error."""
    printed = _read_merge_bomb(_MERGE_BOMB_READS[read], _WIDE_LIST_MERGED_PER_LINE)
    assert printed.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_merge_bomb_past_the_count_s_range_is_refused_through_a_view():
    """A view of leftovers doubling 70 times, more than a count holds, raises the alias bomb error."""
    printed = _read_merge_bomb(
        'yamlrocks.loads(source, option=RT)["m"]["<<"]', _merge_list_bomb(70)
    )
    assert printed.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize("read", ["round-trip to_dict", "includes", "annotated"])
def test_one_wide_list_aliased_across_a_merge_list_is_counted_once(read):
    """A merge list naming one wide list 100,000 times is refused without going through it each time."""
    wide = "[" + ", ".join(["x"] * 100_000) + "]"
    source = f"s: &s {wide}\nm: {{<<: [{', '.join(['*s'] * 100_000)}]}}\n"

    printed = _read_merge_bomb(_MERGE_BOMB_READS[read], source)
    assert printed.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_merge_bomb_is_refused_on_the_data_path():
    """Annotated mode refuses the doubling merge list at the alias, as `loads()` does."""
    printed = _read_merge_bomb(
        "yamlrocks.loads(source, option=yamlrocks.OPT_ANNOTATED)",
        _MERGE_BOMBS["doubling leftovers"],
    )
    assert printed == (
        "document expands to too many nodes (possible alias bomb) at line 22, column 12"
    )


def _merge_chain(links: int) -> str:
    """`links` anchored mappings, each merging the one before it and adding a key."""
    lines = ["a0: &a0 {k0: 0}"]
    lines += [f"a{i}: &a{i} {{<<: *a{i - 1}, k{i}: {i}}}" for i in range(1, links)]
    return "\n".join(lines) + "\n"


# Every read that merges, each an expression over `source`.
_MERGE_CHAIN_READS = {
    "loads": "yamlrocks.loads(source)",
    "loads_all": "yamlrocks.loads_all(source)",
    "schema": "yamlrocks.loads(source, schema={'type': 'object'})",
    "annotated": "yamlrocks.loads(source, option=yamlrocks.OPT_ANNOTATED)",
    "round-trip to_dict": _MERGE_BOMB_READS["round-trip to_dict"],
    "includes": _MERGE_BOMB_READS["includes"],
}


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize("read", _MERGE_CHAIN_READS)
def test_merge_chain_reads_in_time(read):
    """A chain of anchors each merging the one before reads well within the timeout."""
    # 1,999 links is the longest chain the fast path's node budget takes. Each alias is
    # used once, so no single one comes near the budget, but `loads()` merged
    # the whole chain below a link again for every link: cubic, over a minute.
    printed = _read_merge_bomb(_MERGE_CHAIN_READS[read], _merge_chain(1999))
    assert printed == "read without an error"


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize("read", _MERGE_CHAIN_READS)
def test_merge_chain_past_the_budget_is_refused(read):
    """A chain of merging anchors past the budget raises the alias bomb error."""
    printed = _read_merge_bomb(_MERGE_CHAIN_READS[read], _merge_chain(5000))
    assert printed.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


def _waiting_merge_chain(links: int) -> str:
    """A merge chain whose first anchor is under a tag a handler resolves."""
    return _merge_chain(links).replace("&a0 {k0: 0}", "&a0 !t {k0: 0}", 1)


# Loads with a handler for the chain's first anchor. Every link waits for it,
# and `loads()` converts each alias on its own, so each link merges the chain
# below it again.
_WAITING_CHAIN_READS = {
    "loads": "yamlrocks.loads(source, tags={'!t': dict})",
    "loads_all": "yamlrocks.loads_all(source, tag_handler=lambda tag, value: value)",
}


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize("read", _WAITING_CHAIN_READS)
def test_merge_chain_waiting_for_a_handler_is_refused_past_the_budget(read):
    """A chain of merges waiting for a handler stops at the merge budget instead of taking cubic time."""
    printed = _read_merge_bomb(_WAITING_CHAIN_READS[read], _waiting_merge_chain(1999))
    assert printed == "document expands to too many nodes (possible alias bomb)"


def test_merge_chain_waiting_for_a_handler_reads_as_annotated_within_the_budget():
    """A short chain of merges waiting for a handler reads the same on loads as annotated."""
    source = _waiting_merge_chain(100)
    tags = {"!t": dict}

    assert yamlrocks.loads(source, tags=tags) == yamlrocks.loads(
        source, option=yamlrocks.OPT_ANNOTATED, tags=tags
    )


# Loads of `source` with a handler returning `made` for `!t`.
_HANDLED_LIST_READS = {
    "loads": "yamlrocks.loads(source, tags=tags)",
    "loads_all": "yamlrocks.loads_all(source, tags=tags)[0]",
    "schema": "yamlrocks.loads(source, tags=tags, schema={})",
    "annotated": "yamlrocks.loads(source, tags=tags, option=yamlrocks.OPT_ANNOTATED)",
    "includes": (
        "yamlrocks.loads(source, tags=tags, option=yamlrocks.OPT_INCLUDES,"
        " include_dir='.')"
    ),
}

# Lists a tag handler can return that hold themselves, directly, more than
# once, or through another list.
_SELF_HOLDING_LISTS = {
    "itself": "made = []; made.append(made)",
    "itself-twice": "made = []; made += [made, made]",
    "through-another": "made = []; made += [{'a': 1}, [[made], 'x']]",
}

_HANDLED_LIST_SCRIPT = """
import sys, threading, yamlrocks
# Free-threaded CPython reserves far more address space (see conftest.py).
gil_enabled = getattr(sys, "_is_gil_enabled", lambda: True)()
limit = (1 if gil_enabled else 3) << 30
try:
    import resource
    resource.setrlimit(resource.RLIMIT_AS, (limit, limit))
except (ImportError, ValueError, OSError):
    pass
{make}
source = sys.stdin.read()
tags = {{"!t": lambda value: made}}
# What was read is freed on the main thread. CPython 3.13 itself overflows a
# small stack when it frees a list nested this deep.
loaded = []
def read():
    try:
        loaded.append({read})
    except yamlrocks.YAMLRocksParseError as error:
        print(error)
    else:
        print("read", list(loaded[0]))
threading.stack_size({stack})
thread = threading.Thread(target=read)
thread.start()
thread.join()
"""


def _read_handled_list(read: str, make: str, source: str, stack: int) -> str:
    """Run `read` on a thread with a `stack` of that size, in a capped subprocess; what it printed."""
    script = _HANDLED_LIST_SCRIPT.format(read=read, make=make, stack=stack)
    proc = subprocess.run(
        [sys.executable, "-c", script],
        input=source.encode(),
        capture_output=True,
        timeout=30,
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    return proc.stdout.decode().strip()


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize("make", _SELF_HOLDING_LISTS)
@pytest.mark.parametrize("read", _HANDLED_LIST_READS)
@pytest.mark.parametrize("source", ["{<<: !t 1}", "{<<: !t [1]}", "{<<: [!t 1, x]}"])
def test_a_merge_source_list_holding_itself_is_refused(source, read, make):
    """A handler's list that holds itself merges endlessly, so it raises the alias bomb error."""
    printed = _read_handled_list(
        _HANDLED_LIST_READS[read], _SELF_HOLDING_LISTS[make], source, 256 * 1024
    )
    assert printed.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize("read", _HANDLED_LIST_READS)
@pytest.mark.parametrize(
    ("written", "returned"),
    [("x", "wide"), ("{a: 1}", "wide"), ("[{a: 1}]", "[wide]")],
    ids=["scalar", "mapping", "list"],
)
def test_a_wide_mapping_a_handler_returns_is_charged_at_every_merge(
    written, returned, read
):
    """A handler's wide mapping merged on many lines is refused, whatever is written under the tag."""
    make = f"wide = {{f'k{{i}}': i for i in range(50_000)}}; made = {returned}"
    source = "".join(f"m{i}: {{<<: !t {written}}}\n" for i in range(250))

    printed = _read_handled_list(_HANDLED_LIST_READS[read], make, source, 256 * 1024)
    assert printed.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize("read", _HANDLED_LIST_READS)
def test_one_wide_list_a_handler_returns_for_many_sources_is_counted_once(read):
    """A handler's wide list at every item of a merge list is refused without going through it per item."""
    source = "{<<: [" + ", ".join(["!t 1"] * 20_000) + "]}"

    printed = _read_handled_list(
        _HANDLED_LIST_READS[read], "made = ['x'] * 1_000_000", source, 256 * 1024
    )
    assert printed.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize("read", _HANDLED_LIST_READS)
@pytest.mark.parametrize(
    ("innermost", "expected"),
    [("{'a': 1}", "read ['a', 'b']"), ("'kept'", "read ['<<', 'b']")],
    ids=["merges", "stays"],
)
def test_a_deeply_nested_merge_source_list_reads_on_a_small_stack(
    innermost, expected, read
):
    """A handler's list nested 100,000 deep merges, or stays under `<<`, on a small thread stack."""
    make = f"made = {innermost}\nfor _ in range(100_000): made = [made]"

    printed = _read_handled_list(
        _HANDLED_LIST_READS[read], make, "{<<: !t 1, b: 2}", 256 * 1024
    )
    assert printed == expected


def test_merges_loads_takes_are_not_refused_on_the_round_trip(tmp_path):
    """Merges copying more than a million entries, which `loads()` takes, read the same round-trip."""
    wide = "{" + ", ".join(f"k{i}: {i}" for i in range(4000)) + "}"
    source = _merged_per_line(260, wide)
    expected = yamlrocks.loads(source)

    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    assert doc.to_dict() == expected
    assert (
        yamlrocks.loads(source, option=yamlrocks.OPT_INCLUDES, include_dir=tmp_path)
        == expected
    )


def test_nested_merges_without_aliases_are_not_charged():
    """A hundred nested `<<` of a wide mapping, with no alias anywhere, read round-trip as `loads()` does."""
    # Each level merges the 100,001 keys of the one inside it, ten million in
    # all, but nothing is repeated through an alias: `loads()` takes it, so
    # the round-trip must too. Building the expected value directly keeps the
    # test fast; `loads()` gives the same.
    keys = 100_001
    inner = "{" + ", ".join(f"{i}: " for i in range(keys)) + "}"
    source = "m: " + "{<<: " * 100 + inner + "}" * 100 + "\n"

    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    assert doc.to_dict() == {"m": dict.fromkeys(range(keys))}


def test_merge_leftovers_loads_takes_read_through_a_view():
    """A view reads `<<` leftovers that `loads()` takes (19 levels), as `to_dict()` does."""
    doc = yamlrocks.loads(_merge_list_bomb(19), option=yamlrocks.OPT_ROUND_TRIP)
    expected = doc.to_dict()["m"]

    assert doc["m"]["<<"] == expected["<<"]


# -- Reads of part of a round-trip document ----------------------------------

# The doubling merge list, its mapping anchored and aliased once more, so a
# read can reach it through an alias as well as where it is written.
_ALIASED_MERGE_BOMB = _merge_list_bomb(24).replace("\nm: {", "\nm: &m {") + "w: *m\n"

# Reads that copied an alias's definition with a budget of a million nodes,
# and past it wrote nulls into the copy and carried on.
_PARTIAL_READS = {
    "view to_dict": 'yamlrocks.loads(source, option=RT)["m"].to_dict()',
    "view unwrap": 'yamlrocks.loads(source, option=RT)["m"].unwrap()',
    "cursor value": 'yamlrocks.loads(source, option=RT).node["m"].value',
    "cursor value through an alias": 'yamlrocks.loads(source, option=RT).node["w"].value',
    "document walk": "yamlrocks.loads(source, option=RT).walk()",
    "detach": 'yamlrocks.loads(source, option=RT).node["w"].detach()',
    "round-trip schema": 'yamlrocks.loads(source, option=RT, schema={"type": "object"})',
}


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize("read", _PARTIAL_READS)
def test_read_of_an_alias_bomb_is_refused(read):
    """A read reaching an alias bomb raises the alias bomb error instead of filling in nulls."""
    printed = _read_merge_bomb(_PARTIAL_READS[read], _ALIASED_MERGE_BOMB)
    assert printed.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_walk_of_merges_deep_in_a_document_is_refused():
    """The paths `walk()` repeats for merged entries count towards the budget too."""
    depth = 900
    anchor = "s: &s {" + ", ".join(f"k{i}: 1" for i in range(1000)) + "}\n"
    merges = ", ".join(["{<<: *s}"] * 500)
    source = f"{anchor}d: {'[' * depth}{merges}{']' * depth}\n"

    printed = _read_merge_bomb("yamlrocks.loads(source, option=RT).walk()", source)
    assert printed.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_collection_key_alias_bomb_is_refused():
    """A collection key that aliases repeat past the budget raises the alias bomb error."""
    source = "\n".join(_merge_list_bomb(24).splitlines()[:-1]) + "\nk: {? *a24 : v}\n"

    printed = _read_merge_bomb("yamlrocks.loads(source, option=RT).to_dict()", source)
    assert printed.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


# Every way of reading a round-trip document as data, and of encoding what it
# reads. The document shares one object per anchor, so the data is small in
# memory, but it expands to everything its aliases repeat, and every encoder
# writes that out. So each read is held to the budget `loads` is held to.
_DATA_READS_OF_A_DOCUMENT = {
    "to_dict": "yamlrocks.loads(source, option=RT).to_dict()",
    "dumps of to_dict": "yamlrocks.dumps(yamlrocks.loads(source, option=RT).to_dict())",
    "to_json": "yamlrocks.to_json(yamlrocks.loads(source, option=RT))",
    "walk": "yamlrocks.loads(source, option=RT).walk()",
    "includes": (
        "yamlrocks.dumps(yamlrocks.loads(source, option=yamlrocks.OPT_INCLUDES, "
        "include_dir='.'))"
    ),
}
_DATA_READS_OF_A_VIEW = {
    "view to_dict": 'yamlrocks.loads(source, option=RT)["a9"].to_dict()',
    "view unwrap": 'yamlrocks.loads(source, option=RT)["a9"].unwrap()',
    "dumps of a view": 'yamlrocks.dumps(yamlrocks.loads(source, option=RT)["a9"])',
    "dumps of an unwrapped view": (
        'yamlrocks.dumps(yamlrocks.loads(source, option=RT)["a9"].unwrap())'
    ),
    "to_json of a view": 'yamlrocks.to_json(yamlrocks.loads(source, option=RT)["a9"])',
    "view walk": 'yamlrocks.loads(source, option=RT)["a9"].walk()',
    "cursor value": 'yamlrocks.loads(source, option=RT).node["a9"].value',
}


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize("read", _DATA_READS_OF_A_DOCUMENT)
def test_alias_bomb_read_from_a_round_trip_document_is_refused_like_loads(read):
    """Reading a round-trip alias bomb as data raises what loads raises, at the same alias."""
    with pytest.raises(yamlrocks.YAMLRocksParseError) as err:
        yamlrocks.loads(_LAUGHS)

    printed = _read_merge_bomb(_DATA_READS_OF_A_DOCUMENT[read], _LAUGHS)
    assert printed == str(err.value)


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize("read", _DATA_READS_OF_A_VIEW)
def test_alias_bomb_read_from_a_round_trip_view_is_refused(read):
    """Reading a view whose aliases expand past the budget raises the alias bomb error."""
    printed = _read_merge_bomb(_DATA_READS_OF_A_VIEW[read], _LAUGHS)
    assert printed.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


def test_alias_bomb_still_loads_and_writes_back_as_a_round_trip_document():
    """Only reading the bomb as data is refused: the document loads and re-emits byte for byte."""
    doc = yamlrocks.loads(_LAUGHS, option=yamlrocks.OPT_ROUND_TRIP)

    assert doc.to_yaml() == _LAUGHS.encode()
    assert yamlrocks.dumps(doc) == _LAUGHS.encode()
    # A part that expands within the budget still reads.
    assert doc["a1"].to_dict() == [["x"] * 9] * 9


def _aliases_of_a_wide_list(aliases: int) -> str:
    """A list of a thousand and one nodes, and a list of `aliases` aliases of it."""
    return "b: &b [" + ", ".join(["1"] * 1000) + "]\nrefs:\n" + "- *b\n" * aliases


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_round_trip_reads_draw_the_alias_budget_where_loads_does():
    """A round-trip read takes what loads takes and refuses one alias more, like loads."""
    # Each alias expands to 1,001 nodes: 9,990 of them fit in the budget of
    # ten million, one more does not.
    read = (
        "data = yamlrocks.loads(source, option=RT).to_dict(); "
        "assert data == yamlrocks.loads(source); "
        'assert all(ref is data["b"] for ref in data["refs"])'
    )

    assert _read_merge_bomb(read, _aliases_of_a_wide_list(9_990)) == (
        "read without an error"
    )
    printed = _read_merge_bomb(read, _aliases_of_a_wide_list(9_991))
    assert printed == (
        "document expands to too many nodes (possible alias bomb) "
        "at line 9993, column 3"
    )


def test_round_trip_reads_below_the_budget_still_share_one_object():
    """Heavy but legitimate aliasing reads from a round-trip document, each alias the anchor's object."""
    source = _alias_bomb(width=10, depth=6).decode()
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)

    data = doc.to_dict()
    assert data["a5"][0] is data["a4"]
    assert data["a5"][0] is data["a5"][9]
    view = doc["a5"].to_dict()
    assert view[0] is view[9]


def test_a_view_is_charged_for_what_it_expands_to():
    """A view within the budget reads, even when the whole document is past it."""
    # `b` expands to 3.5 million nodes, and `c` to twice that: within the
    # budget. The whole document holds `b` three times over, which is not.
    ones = ", ".join(["1"] * 1000)
    source = f"a: &a [{ones}]\nb: &b [{', '.join(['*a'] * 3_500)}]\nc: [*b, *b]\n"
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)

    with pytest.raises(yamlrocks.YAMLRocksParseError, match="too many nodes"):
        doc.to_dict()
    # The definition `b` lies outside the view, and its aliases of `a` are
    # part of what each `*b` expands to, not charged on top of it.
    first, second = doc["c"].to_dict()
    assert first is second
    assert len(first) == 3_500


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_kept_merge_list_is_charged_for_every_repeat_of_a_node():
    """A `<<` list read through a view pays for each time aliases repeat a node in it."""
    # `a6` expands to 5.4 million nodes: once fits in the budget, twice does not.
    laughs = _alias_bomb(width=9, depth=7).decode()
    read = 'yamlrocks.loads(source, option=RT)["m"]["<<"]'

    once = laughs + "m: {<<: [*a6, {}]}\n"
    assert _read_merge_bomb(read, once) == "read without an error"

    for repeats in (2, 50):
        again = laughs + "m: {<<: [" + ", ".join(["*a6"] * repeats) + ", {}]}\n"
        assert _read_merge_bomb(read, again).startswith(
            "document expands to too many nodes (possible alias bomb)"
        )


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_kept_merge_list_is_charged_for_a_node_converted_inside_another():
    """A `<<` list pays for a node again when an earlier item of it converted that node already."""
    # `b` expands to 3.5 million nodes and `c` holds it twice. `c` alone fits
    # in the budget, `c` and `b` together do not.
    ones = ", ".join(["1"] * 1000)
    anchors = f"a: &a [{ones}]\nb: &b [{', '.join(['*a'] * 3_500)}]\nc: &c [*b, *b]\n"
    read = 'yamlrocks.loads(source, option=RT)["m"]["<<"]'

    alone = anchors + "m: {<<: [*c, {}]}\n"
    assert _read_merge_bomb(read, alone) == "read without an error"

    together = anchors + "m: {<<: [*c, *b, {}]}\n"
    assert _read_merge_bomb(read, together).startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_kept_merge_list_is_charged_for_a_definition_written_inside_another_node():
    """A `<<` list pays for a definition again when it meets it written inside a later item."""
    # `b` expands to six million nodes and is written inside `c`. Either fits
    # in the budget on its own, in either order the two together do not.
    ones = ", ".join(["1"] * 1000)
    anchors = f"a: &a [{ones}]\nc: &c [&b [{', '.join(['*a'] * 6_000)}]]\n"
    read = 'yamlrocks.loads(source, option=RT)["m"]["<<"]'

    for alone in ("*b", "*c"):
        fits = anchors + f"m: {{<<: [{alone}, {{}}]}}\n"
        assert _read_merge_bomb(read, fits) == "read without an error"

    for both in ("*b, *c", "*c, *b"):
        together = anchors + f"m: {{<<: [{both}, {{}}]}}\n"
        assert _read_merge_bomb(read, together).startswith(
            "document expands to too many nodes (possible alias bomb)"
        )


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_kept_merge_list_is_charged_for_definitions_nested_without_an_alias():
    """A `<<` list pays for each alias of nested definitions that hold no alias themselves."""
    # Each `n` wraps the next one around 30,000 scalars, and none of them holds
    # an alias. One alias to each of 300 fits in the budget, to each of 400
    # does not, which is where `loads()` draws the line too.
    scalars = ", ".join(["1"] * 30_000)
    read = 'yamlrocks.loads(source, option=RT)["m"]["<<"]'

    def nested(count):
        opened = "".join(f"&n{index} [" for index in range(count))
        aliases = ", ".join(f"*n{index}" for index in range(count))
        return f"a: {opened}[{scalars}]{']' * count}\nm: {{<<: [{aliases}, {{}}]}}\n"

    assert _read_merge_bomb(read, nested(300)) == "read without an error"
    yamlrocks.loads(nested(300))

    refused = _read_merge_bomb(read, nested(400))
    assert refused.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )
    with pytest.raises(yamlrocks.YAMLRocksParseError) as loads_refused:
        yamlrocks.loads(nested(400))
    assert refused == str(loads_refused.value)


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_kept_merge_keys_are_each_charged_for_their_alias():
    """Several `<<` keys that do not merge each pay for the alias they hold."""
    # The same nested definitions as above, each behind a `<<` key of its own,
    # so what they keep is joined into one list.
    scalars = ", ".join(["1"] * 30_000)
    read = 'yamlrocks.loads(source, option=RT)["m"]["<<"]'

    def nested(count):
        opened = "".join(f"&n{index} [" for index in range(count))
        merges = "".join(f"  <<: *n{index}\n" for index in range(count))
        return f"a: {opened}[{scalars}]{']' * count}\nm:\n{merges}"

    assert _read_merge_bomb(read, nested(300)) == "read without an error"
    yamlrocks.loads(nested(300))

    refused = _read_merge_bomb(read, nested(400))
    with pytest.raises(yamlrocks.YAMLRocksParseError) as loads_refused:
        yamlrocks.loads(nested(400))
    assert refused == str(loads_refused.value)


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_items_charges_a_collection_key_and_a_kept_value_to_one_budget():
    """`items()` draws one alias budget for the keys and the kept values it hands out."""
    # The key and the kept `<<` value each hold `b`: at four million nodes
    # both fit in the budget, at six million only one of them does.
    ones = ", ".join(["1"] * 1000)

    def source(repeats):
        aliases = ", ".join(["*a"] * repeats)
        return f"a: &a [{ones}]\nb: &b [{aliases}]\nm: {{? [*b]: 1, <<: [*b, {{}}]}}\n"

    items = 'list(yamlrocks.loads(source, option=RT)["m"].items())'
    to_dict = 'yamlrocks.loads(source, option=RT)["m"].to_dict()'

    assert _read_merge_bomb(items, source(4_000)) == "read without an error"

    refused = _read_merge_bomb(items, source(6_000))
    assert refused.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )
    assert refused == _read_merge_bomb(to_dict, source(6_000))


def test_a_stream_read_whole_draws_one_alias_budget_for_all_its_documents():
    """`to_dict()` of a multi-document stream charges every document to one alias budget."""
    # Each document expands to six million nodes: one fits in the budget, two
    # read in one go do not, which is how `loads_all()` counts them.
    ones = ", ".join(["1"] * 1000)
    document = f"a: &a [{ones}]\nb: [{', '.join(['*a'] * 6_000)}]\n"
    stream = f"{document}---\n{document}"

    assert (
        len(yamlrocks.loads(document, option=yamlrocks.OPT_ROUND_TRIP).to_dict()["b"])
        == 6_000
    )

    with pytest.raises(yamlrocks.YAMLRocksParseError) as loads_refused:
        yamlrocks.loads_all(stream)
    with pytest.raises(yamlrocks.YAMLRocksParseError) as refused:
        yamlrocks.loads(stream, option=yamlrocks.OPT_ROUND_TRIP).to_dict()
    assert str(refused.value) == str(loads_refused.value)


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_finding_a_view_by_a_collection_key_leaves_its_budget_alone():
    """Comparing collection keys on the way to a view is not charged to what the view expands to."""
    # The key and the value each hold `b`, six million nodes: either fits in
    # the budget, both together would not.
    ones = ", ".join(["1"] * 1000)
    source = (
        f"a: &a [{ones}]\nb: &b [{', '.join(['*a'] * 6_000)}]\nm:\n  ? [*b]\n  : [*b]\n"
    )
    read = (
        "key = (((1,) * 1000,) * 6000,); "
        'value = yamlrocks.loads(source, option=RT)["m"][key].to_dict(); '
        "assert len(value[0]) == 6000"
    )

    assert _read_merge_bomb(read, source) == "read without an error"


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_aliases_in_collection_keys_and_in_values_share_one_budget():
    """Aliases in collection keys count toward the budget the aliases in values count toward."""
    # Five thousand aliases of a 1,001-node list fit in the budget on their
    # own, as values or inside keys. Together they do not, and `loads` refuses
    # the document at the same key.
    ones = ", ".join(["1"] * 1000)
    values = "v:\n" + "- *a\n" * 5_000
    keys = "k:\n" + "".join(f"  ? [*a, {i}]\n  : 1\n" for i in range(5_000))
    read = "yamlrocks.loads(source, option=RT).to_dict()"

    for half in (values, keys):
        assert _read_merge_bomb(read, f"a: &a [{ones}]\n{half}") == (
            "read without an error"
        )

    source = f"a: &a [{ones}]\n{values}{keys}"
    with pytest.raises(yamlrocks.YAMLRocksParseError) as err:
        yamlrocks.loads(source)
    # The read names the alias that goes past the budget, as `loads` does.
    assert _read_merge_bomb(read, source) == str(err.value)


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
@pytest.mark.parametrize(
    "read",
    [
        'yamlrocks.loads(source, option=RT)["ref"].to_dict()',
        'yamlrocks.loads(source, option=RT)["ref"].unwrap()',
        'yamlrocks.loads(source, option=RT).node["ref"].value',
        'yamlrocks.dumps(yamlrocks.loads(source, option=RT)["ref"])',
    ],
)
def test_a_view_at_an_alias_is_charged_for_the_alias(read):
    """A view at an alias pays what the alias expands to, the definition's own nodes included."""
    # Each `*a` expands to 1,001 nodes, so the aliases in `b` come to 9,999,990.
    # With the list itself and its scalars on top, `*b` expands to two nodes
    # more than the budget with eleven scalars, and to the budget with nine.
    ones = ", ".join(["1"] * 1000)

    def aliased(scalars: int) -> str:
        fill = ", ".join(["*a"] * 9_990 + ["1"] * scalars)
        return f"a: &a [{ones}]\nb: &b [{fill}]\nref: *b\n"

    assert _read_merge_bomb(read, aliased(11)).startswith(
        "document expands to too many nodes (possible alias bomb)"
    )
    assert _read_merge_bomb(read, aliased(9)) == "read without an error"


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_secret_alias_bomb_is_refused(tmp_path):
    """A secrets.yaml whose aliases expand past the budget raises the alias bomb error."""
    lines = _nine_wide_laughs(7)
    (tmp_path / "secrets.yaml").write_text("\n".join(lines) + "\npw: *a6\n")
    read = (
        "yamlrocks.loads(source, option=yamlrocks.OPT_SECRETS, "
        f"include_dir={str(tmp_path)!r})"
    )

    printed = _read_merge_bomb(read, "password: !secret pw\n")
    assert printed.startswith(
        "document expands to too many nodes (possible alias bomb)"
    )


def _nine_wide_laughs(levels: int) -> list[str]:
    """`levels` anchors, each a list of nine aliases of the one before."""
    nine = ", ".join(["x"] * 9)
    lines = [f"a0: &a0 [{nine}]"]
    lines += [
        f"a{i}: &a{i} [{', '.join([f'*a{i - 1}'] * 9)}]" for i in range(1, levels)
    ]
    return lines


def test_secret_beside_an_unused_alias_bomb_reads(tmp_path):
    """A secret reads even when another secret in the file is an alias bomb nobody asks for."""
    lines = [*_nine_wide_laughs(7), "big: *a6", "ok: fine"]
    (tmp_path / "secrets.yaml").write_text("\n".join(lines) + "\n")

    loaded = yamlrocks.loads(
        "password: !secret ok\n", option=yamlrocks.OPT_SECRETS, include_dir=tmp_path
    )
    assert loaded == {"password": "fine"}


def test_aliased_secrets_each_have_their_own_budget(tmp_path):
    """Aliased secrets that together repeat more than a million nodes still read one by one."""
    # Each secret repeats some 66,000 nodes, all of them together more than a
    # million: `loads()` takes the file, so each secret reads on its own.
    lines = [*_nine_wide_laughs(5)]
    lines += [f"s{i}: *a4" for i in range(16)]
    (tmp_path / "secrets.yaml").write_text("\n".join(lines) + "\nok: fine\n")

    loaded = yamlrocks.loads(
        "password: !secret ok\nlist: !secret s15\n",
        option=yamlrocks.OPT_SECRETS,
        include_dir=tmp_path,
    )
    assert loaded["password"] == "fine"
    assert loaded["list"] == yamlrocks.loads("\n".join(lines) + "\n")["s15"]


# A large secrets file with many aliased secrets, each asked for. Resolving
# the file's aliases again for every secret asked for took half a minute.
_MANY_ALIASED_SECRETS_SCRIPT = """
import pathlib, sys, yamlrocks
directory = pathlib.Path(sys.argv[1])
lines = ["a: &a [1, 2, 3]"] + [f"p{i}: v{i}" for i in range(200_000)]
lines += [f"s{i}: *a" for i in range(10_000)]
(directory / "secrets.yaml").write_text("\\n".join(lines) + "\\n")
source = "".join(f"k{i}: !secret s{i}\\nr{i}: !secret s0\\n" for i in range(10_000))
loaded = yamlrocks.loads(source, option=yamlrocks.OPT_SECRETS, include_dir=directory)
assert loaded["k9999"] == loaded["r9999"] == [1, 2, 3]
print("OK")
"""


def test_many_aliased_secrets_resolve_the_file_once(tmp_path):
    """Asking for 20,000 aliased secrets resolves the aliases of their file once, not once per secret."""
    # Well under a second when the file is resolved once.
    proc = subprocess.run(
        [sys.executable, "-c", _MANY_ALIASED_SECRETS_SCRIPT, str(tmp_path)],
        capture_output=True,
        timeout=15,
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    assert proc.stdout.strip() == b"OK"


# 40,000 anchors 500 lists deep in a secret nobody asks for. Finding them for
# an aliased secret kept the full path to each, some 150 MB for this 0.4 MB
# file; the steps they share are kept once.
_DEEP_SECRET_ANCHORS_SCRIPT = """
import pathlib, resource, sys, yamlrocks
directory = pathlib.Path(sys.argv[1])
deep = "[" * 500 + ", ".join(f"&a{i} x" for i in range(40_000)) + "]" * 500
(directory / "secrets.yaml").write_text(f"unused: {deep}\\npw: &p hunter2\\ns: *p\\n")
before = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
loaded = yamlrocks.loads("k: !secret s\\n", option=yamlrocks.OPT_SECRETS, include_dir=directory)
assert loaded == {"k": "hunter2"}
grown = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss - before
# Kilobytes on Linux, bytes on macOS.
print(grown // (1024 * 1024 if sys.platform == "darwin" else 1024))
"""


@pytest.mark.skipif(sys.platform == "win32", reason="no resource module")
def test_secret_aliases_resolve_in_memory_linear_in_the_file(tmp_path):
    """Resolving the aliases of a secrets file with deeply nested anchors takes memory linear in the file."""
    proc = subprocess.run(
        [sys.executable, "-c", _DEEP_SECRET_ANCHORS_SCRIPT, str(tmp_path)],
        capture_output=True,
        timeout=60,
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    # Some 22 MB, and 34 MB on the release before secrets were read lazily.
    assert int(proc.stdout) < 80


def test_alias_bomb_in_an_included_file_names_that_file(tmp_path):
    """A schema check refusing an alias bomb in an included file reports it in that file."""
    lines = [*_nine_wide_laughs(9)]
    (tmp_path / "inc.yaml").write_text("\n".join(lines) + "\n")
    main = tmp_path / "main.yaml"
    main.write_text("first: 1\nsecond: 2\ninc: !include inc.yaml\n")
    option = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES

    with pytest.raises(yamlrocks.YAMLRocksParseError, match="alias bomb") as error:
        yamlrocks.load(str(main), option=option, schema={})
    assert error.value.file == str(tmp_path / "inc.yaml")
    assert error.value.line == 8

    # Read from a string, the root has no name, and an include still has one.
    with pytest.raises(yamlrocks.YAMLRocksParseError, match="alias bomb") as error:
        yamlrocks.loads(
            main.read_text(), option=option, include_dir=tmp_path, schema={}
        )
    assert error.value.file == str(tmp_path / "inc.yaml")


def test_round_trip_schema_holds_a_stream_to_the_bound_of_one_document():
    """A schema check takes the aliases of every document of a stream from one budget."""
    # About 600,000 nodes written out, far below the 10 million a load takes.
    levels = ["a0: &a0 [1, 1, 1, 1, 1, 1, 1, 1, 1]"]
    levels += [
        f"a{level}: &a{level} [{', '.join([f'*a{level - 1}'] * 9)}]"
        for level in range(1, 6)
    ]
    document = "\n".join(levels) + "\n"
    option = yamlrocks.OPT_ROUND_TRIP

    few = "---\n".join([document] * 4)
    assert yamlrocks.loads(few, option=option, schema={}) is not None

    # Twenty of them take more than the budget, though none does alone.
    many = "---\n".join([document] * 20)
    with pytest.raises(yamlrocks.YAMLRocksParseError, match="alias bomb") as raised:
        yamlrocks.loads(many, option=option, schema={})
    assert raised.value.line > document.count("\n")

    # Without a schema nothing reads the aliases, and the stream loads.
    assert yamlrocks.loads(many, option=option) is not None


# Merges nest as deep as the input does, through aliases or written out, and
# the schema validator merges each level before the one that merges it.
_DEEP_MERGE_SCHEMA_SCRIPT = """
import threading, yamlrocks
chain = "d0: &d0 {x: 1}\\n" + "".join(
    f"d{k}: &d{k} {{<<: *d{k - 1}}}\\n" for k in range(1, 1000)
)
nested = "a: " + "{<<: " * 500 + "{x: 1}" + "}" * 500 + "\\n"
x_is_an_integer = {"properties": {"x": {"type": "integer"}}}
def work():
    for option in (0, yamlrocks.OPT_ROUND_TRIP):
        yamlrocks.loads(
            chain,
            option=option,
            schema={"additionalProperties": x_is_an_integer},
        )
        yamlrocks.loads(
            nested, option=option, schema={"properties": {"a": x_is_an_integer}}
        )
failures = []
def run():
    try:
        work()
    except BaseException as error:
        failures.append(repr(error))
threading.stack_size(128 * 1024)
t = threading.Thread(target=run)
t.start()
t.join()
print(failures or "OK")
"""


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX thread stack sizing")
def test_schema_validates_deep_merges_on_a_small_thread_stack():
    """A schema validates merges nested 1,000 deep through aliases, and 500 written out, on a 128 KB thread stack."""
    proc = subprocess.run(
        [sys.executable, "-c", _DEEP_MERGE_SCHEMA_SCRIPT],
        capture_output=True,
        timeout=60,
    )
    assert proc.returncode == 0, (
        f"deep merges crashed the schema validator on a 128 KB thread stack: "
        f"rc={proc.returncode} stderr={proc.stderr.decode()[:400]}"
    )
    assert proc.stdout.strip() == b"OK"


# A schema that checks the same mapping many times over: every branch of the
# `allOf` reads its merged entries. Merging again on every read took time
# merge depth times branches, about half a minute for the chain here.
_MERGE_PER_BRANCH_SCRIPT = """
import yamlrocks
chain = "d0: &d0 {x: 1}\\n" + "".join(
    f"d{k}: &d{k} {{<<: *d{k - 1}}}\\n" for k in range(1, 2500)
)
fan_in = "d0: &d0 {x: 1}\\n" + "".join(
    f"d{k}: &d{k} {{<<: [*d{k - 1}, *d{k - 1}]}}\\n" for k in range(1, 19)
)
x_is_an_integer = {"type": "object", "properties": {"x": {"type": "integer"}}}
for source, branches in ((chain, 20), (fan_in, 40)):
    yamlrocks.loads(
        source,
        option=yamlrocks.OPT_ROUND_TRIP,
        schema={"additionalProperties": {"allOf": [x_is_an_integer] * branches}},
    )
print("OK")
"""


def test_schema_merges_each_mapping_once():
    """A schema whose branches all read a deeply merged mapping merges it once, not once per branch."""
    # Well under a second when each mapping merges once.
    proc = subprocess.run(
        [sys.executable, "-c", _MERGE_PER_BRANCH_SCRIPT],
        capture_output=True,
        timeout=15,
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    assert proc.stdout.strip() == b"OK"


# 500 mappings merge one aliased list holding a mapping that merges 100
# levels of written merges around 2,000 entries. Merging that item again for
# every mapping took half a minute; merged once, it takes a fraction of one.
_SHARED_MERGE_LIST_SCRIPT = """
import yamlrocks
entries = ", ".join(f"k{i}: {i}" for i in range(2000))
chain = "{<<: " * 100 + "{" + entries + "}" + "}" * 100
lines = [f"s: &s [{chain}]"] + [f"m{i}: {{<<: *s}}" for i in range(500)]
yamlrocks.loads(
    "\\n".join(lines) + "\\n",
    option=yamlrocks.OPT_ROUND_TRIP,
    schema={"additionalProperties": {"minProperties": 2000}},
)
print("OK")
"""


def test_schema_merges_the_items_of_a_shared_merge_list_once():
    """Mappings merging one aliased list of merged mappings merge each item once, not once per mapping."""
    proc = subprocess.run(
        [sys.executable, "-c", _SHARED_MERGE_LIST_SCRIPT],
        capture_output=True,
        timeout=15,
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    assert proc.stdout.strip() == b"OK"


# One 300,000 digit integer, aliased 100,000 times in keys that repeat. The
# validator read the digits again for every alias, to tell whether the data
# keeps such keys apart: over half a minute.
_LONG_KEY_SCRIPT = """
import yamlrocks
keys = {keys}
source = "a: &k 0x" + "f" * 300_000 + "\\nb:\\n"
source += "".join(f"  ? {{key}}\\n  : 1\\n" for key in keys)
schema = {{"properties": {{"b": {{"maxProperties": len(set(keys))}}}}}}
yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP, schema=schema)
print("OK")
"""


@pytest.mark.parametrize(
    "keys",
    [
        '["*k"] * 100_000',
        '[f"[*k, {i}]" for i in range(50_000)] * 2',
        '["[" + ", ".join(["*k"] * 50_000) + "]"] * 2',
    ],
    ids=["whole", "in-other-keys", "many-in-one-key"],
)
def test_schema_reads_a_long_aliased_key_once(keys):
    """A long key behind many aliases costs the validator its length once."""
    proc = subprocess.run(
        [sys.executable, "-c", _LONG_KEY_SCRIPT.format(keys=keys)],
        capture_output=True,
        timeout=15,
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    assert proc.stdout.strip() == b"OK"


# 900 anchored lists, each nested in the one before, around 900,000 scalars, and
# a key holding an alias of every one of them. Measuring that key walked each
# definition again for every alias of an outer one: some 810 million visits
# before the copy budget refused it. The read refuses it all the same, so
# only the time tells the two apart.
_NESTED_DEFINITIONS_KEY_SCRIPT = """
import yamlrocks
levels = 900
data = "[" + ",".join(["0"] * 900_000) + "]"
for level in range(levels, 0, -1):
    data = f"&a{level} [{data}]"
key = "[" + ", ".join(f"*a{level}" for level in range(1, levels + 1)) + "]"
source = f"d: {data}\\n? {key}\\n: v\\n"
doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
for read in (doc.to_dict, lambda: list(doc.keys())):
    try:
        read()
    except yamlrocks.YAMLRocksParseError as error:
        assert "too many nodes" in str(error), error
    else:
        raise AssertionError("the key was read")
print("OK")
"""


def test_a_key_of_aliases_measures_each_nested_definition_once():
    """A key aliasing many nested definitions measures each one once, not once per alias around it."""
    proc = subprocess.run(
        [sys.executable, "-c", _NESTED_DEFINITIONS_KEY_SCRIPT],
        capture_output=True,
        timeout=15,
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    assert proc.stdout.strip() == b"OK"


# Each anchor nests the one before, 1,000 levels in all, and a mapping key
# wraps the last in two more lists: past what the parser reads, from a document
# a few levels deep. Python hashes a tuple key by recursing into it, which ran
# out of stack on a small thread (an abort, where the interpreter does not catch
# it). The values stay within the limit, so only the key is past it: an aliased
# value much deeper than that cannot be freed on a 128 KB musl thread.
_DEEP_ALIASED_KEY_SCRIPT = """
import platform, sys, threading, yamlrocks
Y = yamlrocks
lines = ["a0: &a0 [x]"] + [f"a{i}: &a{i} [*a{i - 1}]" for i in range(1, 999)]
source = "\\n".join(lines) + "\\n? [[*a998]]\\n: v\\n"
reads = {
    "loads": lambda: Y.loads(source),
    "to_dict": lambda: Y.loads(source, option=Y.OPT_ROUND_TRIP).to_dict(),
    "view": lambda: list(Y.loads(source, option=Y.OPT_ROUND_TRIP).keys()),
}
# Freeing the annotated objects built before the limit recurses through
# CPython's deallocators, which a 128 KB thread survives only from 3.14 on
# glibc (see DEEP_PYTHON_OBJECTS below).
if sys.version_info >= (3, 14) and (
    sys.platform != "linux" or platform.libc_ver()[0] == "glibc"
):
    reads["annotated"] = lambda: Y.loads(source, option=Y.OPT_ANNOTATED)
outcomes = []
def run():
    for name, read in reads.items():
        try:
            read()
            outcomes.append(f"{name}: read")
        except Y.YAMLRocksParseError as error:
            if "maximum nesting depth (1000) exceeded" not in str(error):
                outcomes.append(f"{name}: {error}")
        except BaseException as error:
            outcomes.append(f"{name}: {type(error).__name__}")
threading.stack_size(128 * 1024)
t = threading.Thread(target=run)
t.start()
t.join()
print(outcomes or "OK")
"""


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX thread stack sizing")
def test_a_key_aliases_nest_past_the_nesting_limit_is_refused():
    """A mapping key aliases nest deeper than the parser reads is refused with its nesting error on every read path."""
    proc = subprocess.run(
        [sys.executable, "-c", _DEEP_ALIASED_KEY_SCRIPT],
        capture_output=True,
        timeout=60,
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    assert proc.stdout.strip() == b"OK"


def test_a_key_aliases_nest_to_the_nesting_limit_reads():
    """A mapping key aliases nest exactly as deep as the parser reads still reads, on every path."""
    # `a998` is 999 lists around a scalar: 1,000 levels.
    lines = ["a0: &a0 [x]"] + [f"a{i}: &a{i} [*a{i - 1}]" for i in range(1, 999)]
    source = "\n".join(lines) + "\n? *a998\n: v\n"

    expected = yamlrocks.loads(source)
    assert list(expected.values())[-1] == "v"
    document = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    assert deep.equal(document.to_dict(), expected)
    annotated = yamlrocks.loads(source, option=yamlrocks.OPT_ANNOTATED)
    assert deep.equal(annotated, expected)


def _mapping_key_chain(depth: int, key: str) -> str:
    """Anchors each a mapping around the one before, `depth` of them, and `key` as a mapping key."""
    lines = ["a0: &a0 {k: x}"]
    lines += [f"a{i}: &a{i} {{k: *a{i - 1}}}" for i in range(1, depth)]
    return "\n".join(lines) + f"\n? {key}\n: v\n"


@pytest.mark.parametrize(
    "read",
    [
        pytest.param(yamlrocks.loads, id="loads"),
        pytest.param(
            lambda text: yamlrocks.loads(
                text, option=yamlrocks.OPT_ROUND_TRIP
            ).to_dict(),
            id="to_dict",
        ),
    ],
)
def test_a_mapping_key_nests_through_aliases_as_deep_as_written(read):
    """A mapping key reads as deep through aliases as written out, and one level past the parser's limit is refused."""
    written = "? " + "{k: " * 998 + "x" + "}" * 998 + "\n: v\n"
    aliased = _mapping_key_chain(998, "*a997")

    written_key = next(key for key in read(written) if isinstance(key, tuple))
    aliased_key = next(key for key in read(aliased) if isinstance(key, tuple))
    assert deep.equal(aliased_key, written_key)

    with pytest.raises(
        yamlrocks.YAMLRocksParseError, match=r"maximum nesting depth \(1000\) exceeded"
    ):
        read(_mapping_key_chain(999, "[[*a998]]"))


# Each alias repeats 2,001 nodes for the decoder: the list, and each scalar
# under its tag. Counted without the tags, 5,000 of them fit. `loads()` builds
# some 500 MB before it refuses, which the allocator keeps afterwards, so this
# runs in its own process to keep the suite under its memory cap.
_TAGGED_ALIAS_BUDGET_SCRIPT = """
import yamlrocks
tagged = ", ".join(["!t x"] * 1000)
aliases = ", ".join(["*a"] * 5000)
source = f"a: &a [{tagged}]\\nb: [{aliases}]\\n"

for option, schema in ((0, None), (yamlrocks.OPT_ROUND_TRIP, {})):
    try:
        yamlrocks.loads(source, option=option, schema=schema)
    except yamlrocks.YAMLRocksParseError as error:
        assert "alias bomb" in str(error), error
    else:
        raise AssertionError(f"option {option} took the alias bomb")

# A hundred fewer aliases fit.
fewer = source.replace(", *a" * 100 + "]", "]")
yamlrocks.loads(fewer, option=yamlrocks.OPT_ROUND_TRIP, schema={})
print("OK")
"""


def test_schema_counts_aliases_of_custom_tagged_nodes_as_loads_does():
    """A tag the decoder wraps a node in counts toward the alias budget, so the schema refuses what `loads()` refuses."""
    proc = subprocess.run(
        [sys.executable, "-c", _TAGGED_ALIAS_BUDGET_SCRIPT],
        capture_output=True,
        timeout=120,
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    assert proc.stdout.strip() == b"OK"


# A merge list nested 3,000 lists deep through aliases, around one value that
# does not merge: what the merge keeps under `<<` nests as deep, and has to
# be freed without recursing.
_DEEP_LEFTOVER_SCRIPT = """
import threading, yamlrocks
lines = ["a0: &a0 [x]"] + [f"a{i}: &a{i} [*a{i - 1}]" for i in range(1, 3000)]
source = "\\n".join(lines) + "\\nm: {<<: *a2999}\\n"
failures = []
def run():
    # The round-trip read only: the fast path validates with the same code,
    # and copying the chain there takes seconds.
    try:
        yamlrocks.loads(
            source, option=yamlrocks.OPT_ROUND_TRIP, schema={"properties": {"m": {}}}
        )
    except BaseException as error:
        failures.append(repr(error))
threading.stack_size(128 * 1024)
t = threading.Thread(target=run)
t.start()
t.join()
print(failures or "OK")
"""


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX thread stack sizing")
def test_schema_frees_deeply_nested_merge_leftovers_on_a_small_thread_stack():
    """What a merge list nested 3,000 deep leaves over is freed on a 128 KB thread stack."""
    proc = subprocess.run(
        [sys.executable, "-c", _DEEP_LEFTOVER_SCRIPT],
        capture_output=True,
        timeout=60,
    )
    assert proc.returncode == 0, (
        f"freeing merge leftovers crashed on a 128 KB thread stack: "
        f"rc={proc.returncode} stderr={proc.stderr.decode()[:400]}"
    )
    assert proc.stdout.strip() == b"OK"


# Two keys nested 900 tuples deep that are written alike, and two that are not:
# comparing them copies, reads and frees every level.
_DEEP_KEYS_SCRIPT = """
import threading, yamlrocks
def deep(leaf):
    for _ in range(900):
        leaf = (leaf,)
    return leaf
distinct = {deep(1): 1, deep(2): 2}
repeated = {deep("a"): 1, deep(b"a"): 2}
results = []
def run():
    results.append(yamlrocks.dumps(distinct).count(b"["))
    try:
        yamlrocks.dumps(repeated)
    except yamlrocks.YAMLRocksEncodeError as error:
        results.append("same key" in str(error))
threading.stack_size(128 * 1024)
t = threading.Thread(target=run)
t.start()
t.join()
print(results)
"""


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX thread stack sizing")
def test_dumps_compares_deeply_nested_keys_on_a_small_thread_stack():
    """Keys nested 900 deep are compared, written or refused on a 128 KB thread stack."""
    proc = subprocess.run(
        [sys.executable, "-c", _DEEP_KEYS_SCRIPT],
        capture_output=True,
        timeout=60,
    )
    assert proc.returncode == 0, (
        f"comparing deep keys crashed on a 128 KB thread stack: "
        f"rc={proc.returncode} stderr={proc.stderr.decode()[:400]}"
    )
    assert proc.stdout.strip() == b"[1800, True]"


# Merge sources written inside one another, 200 deep around 10,000 entries.
# Each level merges every entry, and keeping each level's entries took memory
# for 2,000,000 of them, some 200 MB. Only the mapping read keeps its own.
_NESTED_MERGE_MEMORY_SCRIPT = """
import resource, sys, yamlrocks
entries = ", ".join(f"k{i}: {i}" for i in range(10_000))
source = "a: " + "{<<: " * 200 + "{" + entries + "}" + "}" * 200 + "\\n"
schema = {"properties": {"a": {"minProperties": 10_000}}}
doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
before = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP, schema=schema)
grown = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss - before
# Kilobytes on Linux, bytes on macOS.
print(grown // (1024 * 1024 if sys.platform == "darwin" else 1024))
"""


@pytest.mark.skipif(sys.platform == "win32", reason="no resource module")
def test_schema_memory_stays_flat_on_nested_merge_sources():
    """Validating merge sources written inside one another takes memory for one level, not for every level."""
    proc = subprocess.run(
        [sys.executable, "-c", _NESTED_MERGE_MEMORY_SCRIPT],
        capture_output=True,
        timeout=60,
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    # Some 15 MB, and 40 MB on the release before merges were read in place.
    assert int(proc.stdout) < 64


# Anchors written inside one another, 900 deep around 150,000 items, with no
# alias anywhere. Binding each anchor copied what it holds, so the load took
# memory for 135 million items, over 4 GB from a 450 KB document. Runs in a
# subprocess under a memory cap, so a regression fails the test instead of
# taking pytest down with it.
_NESTED_ANCHORS_MEMORY_SCRIPT = """
import sys, yamlrocks
# Free-threaded CPython reserves far more address space (see conftest.py).
gil_enabled = getattr(sys, "_is_gil_enabled", lambda: True)()
limit = (1 if gil_enabled else 3) << 30
try:
    import resource
    resource.setrlimit(resource.RLIMIT_AS, (limit, limit))
except (ImportError, ValueError, OSError):
    pass
levels, width = 900, 150_000
source = (
    "".join(f"{{k{i}: &a{i} " for i in range(levels))
    + "[" + ", ".join(["x"] * width) + "]"
    + "}" * levels + "\\n"
)
data = yamlrocks.loads(source)
for i in range(levels):
    data = data[f"k{i}"]
assert data == ["x"] * width
print("OK")
"""


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess memory cap")
def test_nested_anchors_load_without_copying_what_they_hold():
    """Anchors nested 900 deep load in memory for the document, not for a copy of it per anchor."""
    proc = subprocess.run(
        [sys.executable, "-c", _NESTED_ANCHORS_MEMORY_SCRIPT],
        capture_output=True,
        timeout=60,
    )
    assert proc.returncode == 0, proc.stderr.decode()[-400:]
    assert proc.stdout.strip() == b"OK"


@pytest.mark.parametrize("levels", [18, 19])
def test_reads_of_part_of_a_document_match_to_dict(levels):
    """Each read of one entry gives what `to_dict()` holds there, past a million aliased nodes."""
    source = _merge_list_bomb(levels).replace("\nm: {", "\nm: &m {") + "w: *m\n"
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    data = doc.to_dict()

    assert doc["m"].to_dict() == data["m"]
    assert doc["m"].unwrap() == data["m"]
    assert doc.node["m"].value == data["m"]
    assert doc.node["w"].value == data["w"]

    leaves = dict(doc.walk())
    assert leaves[("w",)] == data["w"]
    assert doc["m"].walk() == [(("<<",), data["m"]["<<"])]


def test_schema_validates_aliases_past_a_million_nodes_in_full():
    """A schema checks every node of a document `loads()` takes, more than a million of them through aliases."""
    ones = ", ".join(["1"] * 1000)
    aliases = ", ".join(["*a"] * 1199)
    source = f"a: &a [{ones}]\nc: &c [1]\nb: [{aliases}, *c]\n"
    schema = {
        "properties": {"b": {"items": {"type": "array", "items": {"type": "integer"}}}}
    }

    assert yamlrocks.loads(source, schema=schema) == yamlrocks.loads(source)
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP, schema=schema)
    assert doc.to_dict() == yamlrocks.loads(source)

    # The last item is checked too, not cut off as a null.
    bad = source.replace("c: &c [1]", "c: &c [x]")
    with pytest.raises(yamlrocks.YAMLRocksSchemaError, match=r"\$\.b\[1199\]\[0\]"):
        yamlrocks.loads(bad, option=yamlrocks.OPT_ROUND_TRIP, schema=schema)


# -- Deep nesting (stack exhaustion) -----------------------------------------


@pytest.mark.parametrize("opener", [b"[", b"{"])
def test_deeply_nested_flow_is_rejected(opener):
    """Deeply nested flow collections hit the depth limit, not a crash."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="nesting depth"):
        yamlrocks.loads(opener * 5000)


def test_deeply_nested_block_is_bounded():
    """Deeply nested block mappings are handled without crashing."""
    src = "".join(f"{'  ' * i}k{i}:\n" for i in range(2000))
    # Either parses or raises a clean depth error, but never crashes.
    try:
        yamlrocks.loads(src.encode())
    except yamlrocks.YAMLRocksDecodeError:
        pass


def test_reasonable_nesting_still_parses():
    """Nesting well within the limit parses correctly."""
    depth = 100
    src = "".join(f"{'  ' * i}k{i}:\n" for i in range(depth)) + "  " * depth + "v: 1\n"
    result = yamlrocks.loads(src.encode())
    assert isinstance(result, dict)


# Run in a subprocess so that a regression (a real stack overflow aborts the
# interpreter) fails this test cleanly instead of killing the whole pytest run.
# A 1 MB worker stack at near-maximum nesting overflowed the recursive Rust paths
# before the ``stacker`` integration grew the native stack on demand.
_SMALL_STACK_SCRIPT = """
import threading, yamlrocks
deep_map = b"".join(b" " * i + b"k:\\n" for i in range(%(depth)d))
deep_seq = b"[" * %(depth)d + b"]" * %(depth)d
py_deep = None
for _ in range(%(depth)d):
    py_deep = {"k": py_deep}
def work():
    yamlrocks.loads(deep_map)            # fast decode + value-tree teardown
    yamlrocks.loads(deep_seq)            # deep flow
    doc = yamlrocks.loads(deep_map, option=yamlrocks.OPT_ROUND_TRIP)
    doc.to_yaml()                        # compose + comment walk + emit
    doc.to_dict()                        # AST -> Python conversion
    yamlrocks.dumps(py_deep)             # Python -> value tree + emit
    yamlrocks.to_json(py_deep)
threading.stack_size(1024 * 1024)
t = threading.Thread(target=work)
t.start()
t.join()
print("OK")
"""


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX thread stack sizing")
def test_deeply_nested_input_survives_small_thread_stack():
    """Deeply nested input must not overflow a worker thread's stack and abort.

    The recursive scan/decode/compose/comment-attach/emit/teardown paths grow the
    native stack on demand (the ``stacker`` integration), so a 1 MB worker thread
    parsing and emitting near-maximum-depth input succeeds cleanly instead of
    segfaulting the interpreter under ``panic = "abort"`` (it overflowed around
    depth 400 before). Runs in a subprocess so a regression cannot abort pytest.
    """
    script = _SMALL_STACK_SCRIPT % {"depth": 900}
    proc = subprocess.run(
        [sys.executable, "-c", script], capture_output=True, timeout=60
    )
    assert proc.returncode == 0, (
        f"deep input crashed on a 1 MB thread stack: rc={proc.returncode} "
        f"stderr={proc.stderr.decode()[:400]}"
    )
    assert proc.stdout.strip() == b"OK"


# The hashable-key conversion (a sequence/mapping used as a mapping key becomes
# a nested tuple) recurses per level of the key, so it needs the same on-demand
# stack growth as the value paths above. Its frames are small, so only a stack
# well under 1 MB exposes an unguarded recursion; 256 KB crashed (SIGSEGV) at
# depth 900 before the guard.
_COMPLEX_KEY_SCRIPT = """
import threading, yamlrocks
deep_key = b"? " + b"[" * %(depth)d + b"]" * %(depth)d + b"\\n: 1\\n"
def work():
    yamlrocks.loads(deep_key)
threading.stack_size(256 * 1024)
t = threading.Thread(target=work)
t.start()
t.join()
print("OK")
"""


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX thread stack sizing")
def test_deep_complex_key_survives_small_thread_stack():
    """A deeply nested complex key must not overflow a small thread stack.

    Converting a collection key to its hashable Python counterpart recurses per
    key level; the guard grows the native stack on demand so a near-maximum
    -depth key on a 256 KB worker thread converts cleanly instead of
    segfaulting the interpreter. Runs in a subprocess so a regression cannot
    abort pytest.
    """
    script = _COMPLEX_KEY_SCRIPT % {"depth": 900}
    proc = subprocess.run(
        [sys.executable, "-c", script], capture_output=True, timeout=60
    )
    assert proc.returncode == 0, (
        f"deep complex key crashed on a 256 KB thread stack: rc={proc.returncode} "
        f"stderr={proc.stderr.decode()[:400]}"
    )
    assert proc.stdout.strip() == b"OK"


# An anchored value is copied when the anchor is recorded and again for every
# alias to it, and the decoder's anchor table drops its copies at each document
# end and on an error. Those copies and drops ran outside the decoder's grown
# stack, so an anchored value near the depth cap overflowed a 128 KB thread
# stack (musl's default) even though the same value without an anchor decoded
# fine.
_DEEP_ANCHOR_SCRIPT = """
import threading, yamlrocks
deep = "[" * %(depth)d + "]" * %(depth)d
def work():
    yamlrocks.loads("a: &x " + deep + "\\nb: *x\\n")
    yamlrocks.loads("a: &x " + deep + "\\nb: *x\\nc: *x\\n")
    yamlrocks.loads("a: &x " + deep + "\\nb: &x 1\\nc: *x\\n")
    yamlrocks.loads_all("--- &x " + deep + "\\n--- &y " + deep + "\\n--- 1\\n")
    yamlrocks.loads(
        "a: &x " + deep + "\\nb: *x\\nb: 1\\n",
        option=yamlrocks.OPT_DUPLICATE_KEYS_WARN,
    )
    for stream, option in (
        ("a: &x " + deep + "\\nb: *x\\nc: *missing\\n", 0),
        ("--- &x " + deep + "\\n--- *x\\n", 0),
        ("a: &x " + deep + "\\nb: *x\\nb: 1\\n", yamlrocks.OPT_DUPLICATE_KEYS_ERROR),
    ):
        try:
            yamlrocks.loads_all(stream, option=option)
        except yamlrocks.YAMLRocksDecodeError:
            pass
        else:
            raise AssertionError("expected a decode error")
failures = []
def run():
    try:
        work()
    # A Rust panic surfaces as PyO3's PanicException, a BaseException; left
    # uncaught it goes to threading.excepthook and the run would print OK.
    except BaseException as error:
        failures.append(repr(error))
threading.stack_size(128 * 1024)
t = threading.Thread(target=run)
t.start()
t.join()
print(failures or "OK")
"""


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX thread stack sizing")
def test_deep_anchored_value_survives_small_thread_stack():
    """An anchored value near the depth cap decodes on a 128 KB thread stack.

    Recording the anchor, expanding its aliases, and dropping the anchor table
    at a document end or on an error all copy or free the whole value, so each
    must stay within the stack the decoder grows on demand. Runs in a subprocess
    so a regression cannot abort pytest.
    """
    script = _DEEP_ANCHOR_SCRIPT % {"depth": 998}
    proc = subprocess.run(
        [sys.executable, "-c", script], capture_output=True, timeout=60
    )
    assert proc.returncode == 0, (
        f"deep anchored value crashed on a 128 KB thread stack: "
        f"rc={proc.returncode} stderr={proc.stderr.decode()[:400]}"
    )
    assert proc.stdout.strip() == b"OK"


# `loads_all` converts every document before it drops the decoded trees. A
# decimal past Python's digit limit fails that conversion, and the error used to
# return before the iterative drop, so a deep document next to it was freed by
# plain recursion on the caller's stack. The rest of `loads_all` fits in 64 KB
# at this depth, so that is the stack that tells the two apart.
_DEEP_STREAM_SCRIPT = """
import threading, yamlrocks
deep = "[" * 998 + "]" * 998
outcome = []
def run():
    try:
        yamlrocks.loads_all("--- " + %(first)s + "\\n--- " + deep + "\\n")
        outcome.append("loaded")
    except BaseException as error:
        outcome.append(type(error).__name__)
threading.stack_size(64 * 1024)
t = threading.Thread(target=run)
t.start()
t.join()
print(*outcome)
"""


def _run_deep_stream(first: str) -> bytes:
    """Run `_DEEP_STREAM_SCRIPT` in a subprocess and return what it printed."""
    script = _DEEP_STREAM_SCRIPT % {"first": first}
    proc = subprocess.run(
        [sys.executable, "-c", script], capture_output=True, timeout=60
    )
    assert proc.returncode == 0, (
        f"deep stream crashed on a 64 KB thread stack: "
        f"rc={proc.returncode} stderr={proc.stderr.decode()[:400]}"
    )
    return proc.stdout.strip()


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX thread stack sizing")
def test_stream_conversion_error_frees_a_deep_document_on_a_small_stack():
    """A conversion error in `loads_all` frees a deep sibling document on a 64 KB stack."""
    # The same stream without the error must fit first, or this platform's
    # frames are too large for 64 KB to tell anything apart.
    try:
        control = _run_deep_stream('"1"')
    except AssertionError:
        pytest.skip("a deep stream does not fit a 64 KB thread stack here")
    assert control == b"loaded"

    assert _run_deep_stream('"9" * 5000') == b"ValueError"


# Every walk over a round-trip tree recurses once per level of nesting: loading
# (the comment walk measured each collection's end by walking its subtree
# again), converting, emitting, editing (an edit snapshots and drops whole
# subtrees), `.anchors`, `upgrade()`, include and secret resolution, and schema
# validation. So does the block emitter of `dumps` for a list nested directly
# in a list. Each must stay within a 128 KB thread stack (musl's default) at
# near-maximum depth; they overflowed it before. The cases run in a subprocess
# each, so a regression fails its own case instead of aborting pytest.
_DEEP_ROUND_TRIP_PRELUDE = """
import os, platform, sys, tempfile, threading, yamlrocks

DEPTH = int(sys.argv[1])
RT = yamlrocks.OPT_ROUND_TRIP
# Freeing a deep tree of yamlrocks Python objects (the annotated types, the
# `to_tree` nodes) recurses through CPython's deallocators and the ones PyO3
# generates for our types. Before 3.14, CPython only defers that teardown after
# a fixed number of levels, not by the stack left, and a 128 KB thread runs out
# first; on musl it still does on 3.15. That is object teardown, not one of the
# Rust walks under test here.
DEEP_PYTHON_OBJECTS = sys.version_info >= (3, 14) and (
    sys.platform != "linux" or platform.libc_ver()[0] == "glibc"
)
deep_map = "".join(" " * i + "k:\\n" for i in range(DEPTH)) + " " * DEPTH + "v\\n"
deep_seq = "".join("  " * i + "-\\n" for i in range(DEPTH)) + "  " * DEPTH + "- x\\n"
deep_flow = "[" * DEPTH + "]" * DEPTH
commented = "".join(
    " " * i + "# above\\n" + " " * i + "k: # beside\\n" for i in range(DEPTH)
) + " " * DEPTH + "v\\n"
anchored = "".join(" " * i + f"k{i}: &a{i}\\n" for i in range(DEPTH)) + " " * DEPTH + "v: yes\\n"
explicit_keys = "".join("  " * i + "?\\n" for i in range(DEPTH - 2)) + "  " * (DEPTH - 2) + "? x\\n"

deep_list = []
for _ in range(DEPTH):
    deep_list = [deep_list]
deep_dict = {}
for _ in range(DEPTH):
    deep_dict = {"k": deep_dict}
deep_mixed = 1
for level in range(DEPTH):
    deep_mixed = [deep_mixed] if level % 2 else {"k": deep_mixed}
"""

_DEEP_ROUND_TRIP_RUNNER = """
failures = []
def run():
    try:
        work()
    # A Rust panic surfaces as PyO3's PanicException, a BaseException; left
    # uncaught it goes to threading.excepthook and the run would print OK.
    except BaseException as error:
        failures.append(f"{type(error).__name__}: {str(error)[:200]}")
threading.stack_size(128 * 1024)
thread = threading.Thread(target=run)
thread.start()
thread.join()
print(failures or "OK")
"""

_DEEP_ROUND_TRIP_CASES = {
    "dumps": """
yamlrocks.dumps({"a": deep_list})
yamlrocks.dumps(deep_list)
yamlrocks.dumps({"a": deep_dict})
yamlrocks.dumps({"a": deep_mixed})
yamlrocks.dumps(
    {"a": deep_mixed, "b": deep_list}, option=yamlrocks.OPT_INDENTLESS_SEQUENCES
)
yamlrocks.dumps([yamlrocks.YAMLRocksTag("!t", deep_list)])
""",
    "round_trip_load": """
for source in (deep_map, deep_seq, deep_flow, commented):
    doc = yamlrocks.loads(source, option=RT)
    assert doc.to_yaml() == source.encode()
    doc.to_dict()
    doc.walk()
    doc.range()
    if DEEP_PYTHON_OBJECTS:
        doc.to_tree()
""",
    "round_trip_edit": """
doc = yamlrocks.loads(deep_map + "other: 1\\n", option=RT)
view = doc
for _ in range(DEPTH - 2):
    view = view["k"]
view["k"] = {"new": [1, {"x": 2}]}
doc.to_yaml()
del doc["k"]
assert doc.to_yaml() == b"other: 1\\n"

doc = yamlrocks.loads(anchored + "z: *a0\\nw: *a0\\n", option=RT)
del doc["w"]
doc["z"] = 1
doc.to_yaml()

doc = yamlrocks.loads(explicit_keys + "z: 1\\n", option=RT)
doc["z"] = 2
doc.to_yaml()
""",
    "anchors": """
doc = yamlrocks.loads(anchored + "z: *a0\\n", option=RT)
assert len(doc.anchors) == DEPTH
assert len(doc.node["k0"].aliases) == 1
""",
    "upgrade": """
assert yamlrocks.upgrade(anchored).endswith(b"v: true\\n")
yamlrocks.upgrade(deep_seq)
yamlrocks.loads(anchored, option=yamlrocks.OPT_UPGRADE_1_1 | RT).to_yaml()
""",
    "annotated": """
if DEEP_PYTHON_OBJECTS:
    for source in (deep_map, deep_seq, anchored, commented):
        yamlrocks.loads(source, option=yamlrocks.OPT_ANNOTATED)
    yamlrocks.loads(
        anchored, option=yamlrocks.OPT_YAML_1_1_WARN | yamlrocks.OPT_ANNOTATED
    )
""",
    "includes": """
with tempfile.TemporaryDirectory() as tmp:
    os.mkdir(os.path.join(tmp, "parts"))
    for name in ("deep.yaml", "parts/one.yaml", "parts/two.yaml"):
        with open(os.path.join(tmp, name), "w") as file:
            file.write(deep_map)
    main = os.path.join(tmp, "main.yaml")
    with open(main, "w") as file:
        file.write("a: !include deep.yaml\\nb: !include_dir_named parts\\n")
    yamlrocks.load(main, option=yamlrocks.OPT_INCLUDES)
    if DEEP_PYTHON_OBJECTS:
        yamlrocks.load(main, option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_ANNOTATED)
    doc = yamlrocks.load(main, option=yamlrocks.OPT_INCLUDES | RT)
    doc.to_yaml()
    doc["c"] = 1
    doc.save()
""",
    "secrets": """
with tempfile.TemporaryDirectory() as tmp:
    with open(os.path.join(tmp, "secrets.yaml"), "w") as file:
        file.write("password: hunter2\\nnested:\\n")
        file.writelines(" " + line + "\\n" for line in deep_map.splitlines())
    main = os.path.join(tmp, "main.yaml")
    with open(main, "w") as file:
        file.write("a: !secret password\\n")
    loaded = yamlrocks.load(main, option=yamlrocks.OPT_SECRETS, include_dir=tmp)
    assert loaded == {"a": "hunter2"}
""",
    "schema": """
yamlrocks.loads(deep_map, schema={"type": "object"})
yamlrocks.loads(deep_map, option=RT, schema={"type": "object"})
yamlrocks.loads("<<: " + deep_flow + "\\n", schema={})
try:
    yamlrocks.loads(
        "- " + deep_flow + "\\n- " + deep_flow + "\\n", schema={"uniqueItems": True}
    )
except yamlrocks.YAMLRocksDecodeError:
    pass
else:
    raise AssertionError("expected the duplicate items to be rejected")
""",
}


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX thread stack sizing")
@pytest.mark.parametrize("case", sorted(_DEEP_ROUND_TRIP_CASES))
def test_deep_round_trip_survives_small_thread_stack(case):
    """Deep input through each round-trip, upgrade, include, schema and dumps walk survives a 128 KB thread."""
    import subprocess
    import textwrap

    work = "def work():\n" + textwrap.indent(_DEEP_ROUND_TRIP_CASES[case], "    ")
    script = _DEEP_ROUND_TRIP_PRELUDE + work + _DEEP_ROUND_TRIP_RUNNER
    proc = subprocess.run(
        [sys.executable, "-c", script, "990"], capture_output=True, timeout=120
    )
    assert proc.returncode == 0, (
        f"{case} crashed on a 128 KB thread stack: rc={proc.returncode} "
        f"stderr={proc.stderr.decode()[:400]}"
    )
    assert proc.stdout.strip() == b"OK", proc.stdout.decode()[:400]


# -- Circular includes -------------------------------------------------------


def test_circular_include_is_rejected(tmp_path):
    """A cycle a -> b -> a must raise, not recurse forever."""
    (tmp_path / "a.yaml").write_text("x: !include b.yaml\n")
    (tmp_path / "b.yaml").write_text("y: !include a.yaml\n")
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="circular include"):
        yamlrocks.loads(
            b"root: !include a.yaml\n",
            option=yamlrocks.OPT_INCLUDES,
            include_dir=str(tmp_path),
        )


def test_self_include_is_rejected(tmp_path):
    """A file including itself is a cycle and must be rejected."""
    (tmp_path / "self.yaml").write_text("x: !include self.yaml\n")
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="circular include"):
        yamlrocks.loads(
            b"r: !include self.yaml\n",
            option=yamlrocks.OPT_INCLUDES,
            include_dir=str(tmp_path),
        )


def test_include_chain_depth_is_bounded(tmp_path):
    """A long acyclic include chain is rejected before exhausting the stack."""
    for i in range(60):
        target = f"!include f{i + 1}.yaml" if i < 59 else "done"
        (tmp_path / f"f{i}.yaml").write_text(f"v: {target}\n")
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="depth"):
        yamlrocks.load(str(tmp_path / "f0.yaml"), option=yamlrocks.OPT_INCLUDES)


# -- Include path confinement ------------------------------------------------


def test_include_rejects_parent_traversal(tmp_path):
    """An include escaping the base directory via ``..`` is rejected."""
    (tmp_path / "outside.yaml").write_text("secret: data\n")
    cfg = tmp_path / "config"
    cfg.mkdir()
    (cfg / "main.yaml").write_text("x: !include ../outside.yaml\n")
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="outside"):
        yamlrocks.load(str(cfg / "main.yaml"), option=yamlrocks.OPT_INCLUDES)


def test_include_rejects_absolute_path(tmp_path):
    """An absolute include target outside the base directory is rejected."""
    outside = tmp_path / "outside.yaml"
    outside.write_text("secret: data\n")
    cfg = tmp_path / "config"
    cfg.mkdir()
    (cfg / "main.yaml").write_text(f"x: !include {outside}\n")
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="outside"):
        yamlrocks.load(str(cfg / "main.yaml"), option=yamlrocks.OPT_INCLUDES)


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
def test_include_dir_rejects_symlink_escape(tmp_path):
    """A symlink inside an ``!include_dir_*`` directory cannot escape the base."""
    secret = tmp_path / "outside.yaml"
    secret.write_text("password: hunter2\n")
    cfg = tmp_path / "config"
    cfg.mkdir()
    pkgs = cfg / "packages"
    pkgs.mkdir()
    # A planted symlink resolving outside the base tree.
    (pkgs / "leak.yaml").symlink_to(secret)
    (cfg / "main.yaml").write_text("data: !include_dir_named packages\n")
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="outside"):
        yamlrocks.load(str(cfg / "main.yaml"), option=yamlrocks.OPT_INCLUDES)


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
def test_include_dir_list_rejects_symlink_escape(tmp_path):
    """``!include_dir_list`` confines its entries the same way."""
    secret = tmp_path / "outside.yaml"
    secret.write_text("- leaked\n")
    cfg = tmp_path / "config"
    cfg.mkdir()
    items = cfg / "items"
    items.mkdir()
    (items / "leak.yaml").symlink_to(secret)
    (cfg / "main.yaml").write_text("data: !include_dir_list items\n")
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="outside"):
        yamlrocks.load(str(cfg / "main.yaml"), option=yamlrocks.OPT_INCLUDES)


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
def test_include_dangling_symlink_is_not_read(tmp_path):
    """A `!include` of a dangling symlink is refused, not read through.

    A symlink whose target does not currently resolve cannot be confined: it
    would have to be re-followed at read time, and the target could be swapped to
    point outside the base after the confinement check (a TOCTOU escape). Such a
    symlink is reported as not-found rather than opened.
    """
    outside = tmp_path / "outside.yaml"
    outside.write_text("leaked: true\n")
    cfg = tmp_path / "config"
    cfg.mkdir()
    # A symlink to a (currently) non-existent in-base target: it does not
    # canonicalize, so it must not be returned for reading.
    (cfg / "link.yaml").symlink_to(cfg / "absent.yaml")
    (cfg / "main.yaml").write_text("x: !include link.yaml\n")
    with pytest.raises(yamlrocks.YAMLRocksDecodeError):
        yamlrocks.load(str(cfg / "main.yaml"), option=yamlrocks.OPT_INCLUDES)


def test_include_dir_missing_directory_resolves_to_empty(tmp_path):
    """A `!include_dir_*` of a genuinely-missing (non-symlink) directory yields an
    empty mapping, matching Home Assistant, rather than erroring."""
    cfg = tmp_path / "config"
    cfg.mkdir()
    # `themes/` does not exist, but the path stays inside the base directory.
    (cfg / "main.yaml").write_text("themes: !include_dir_merge_named themes\n")
    data = yamlrocks.load(str(cfg / "main.yaml"), option=yamlrocks.OPT_INCLUDES)
    assert data == {"themes": {}}


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
def test_include_dir_entry_read_through_canonical_path(tmp_path):
    """An in-base directory entry is read through its canonical (symlink-resolved)
    path, so the read targets the validated file rather than the pre-check
    candidate, while the entry is still keyed by its own filename."""
    cfg = tmp_path / "config"
    cfg.mkdir()
    pkgs = cfg / "packages"
    pkgs.mkdir()
    (pkgs / "real.yaml").write_text("value: 42\n")
    # An in-base symlink is allowed and followed to its real target on read.
    (pkgs / "alias.yaml").symlink_to(pkgs / "real.yaml")
    (cfg / "main.yaml").write_text("data: !include_dir_named packages\n")
    data = yamlrocks.load(str(cfg / "main.yaml"), option=yamlrocks.OPT_INCLUDES)
    # Keyed by the entry's own name (`alias`), not the resolved target (`real`),
    # and the canonical read returns the target's content.
    assert data["data"]["alias"] == {"value": 42}
    assert data["data"]["real"] == {"value": 42}


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
def test_secrets_symlink_escape_is_not_read(tmp_path):
    """A ``secrets.yaml`` symlinked outside the base tree is refused, never read."""
    outside = tmp_path / "real_secrets.yaml"
    outside.write_text("api_key: leaked\n")
    cfg = tmp_path / "config"
    cfg.mkdir()
    (cfg / "secrets.yaml").symlink_to(outside)
    (cfg / "main.yaml").write_text("token: !secret api_key\n")
    with pytest.raises(
        yamlrocks.YAMLRocksIncludeConfinementError, match="resolves outside"
    ) as caught:
        yamlrocks.load(
            str(cfg / "main.yaml"),
            option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS,
        )
    assert "leaked" not in str(caught.value)


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
def test_secrets_symlink_escape_does_not_fall_back_to_one_above(tmp_path):
    """A ``secrets.yaml`` that leads out of the base is not skipped for the one above."""
    (tmp_path / "outside.yaml").write_text("api_key: leaked\n")
    cfg = tmp_path / "config"
    (cfg / "sub").mkdir(parents=True)
    (cfg / "secrets.yaml").write_text("api_key: from-above\n")
    (cfg / "sub" / "secrets.yaml").symlink_to(tmp_path / "outside.yaml")
    (cfg / "sub" / "x.yaml").write_text("!secret api_key\n")

    with pytest.raises(
        yamlrocks.YAMLRocksIncludeConfinementError, match="resolves outside"
    ):
        yamlrocks.loads(
            b"token: !include sub/x.yaml",
            option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS,
            include_dir=cfg,
        )


# -- A tree that would never finish loading -----------------------------------

# Loads the document in argv[2] with every include feature on, against the base
# in argv[1]. A load that hangs holds the GIL, so only a process of its own can
# be stopped. The memory cap is for a walk that collects without end.
_LOAD_IN_TIME_SCRIPT = """
import sys, yamlrocks
# Free-threaded CPython reserves far more address space (see conftest.py).
if getattr(sys, "_is_gil_enabled", lambda: True)() and sys.platform == "linux":
    # Not on Windows, so imported where it is used.
    import resource
    resource.setrlimit(resource.RLIMIT_AS, (1 << 30, 1 << 30))
option = (
    yamlrocks.OPT_INCLUDES | yamlrocks.OPT_INCLUDE_DIR_RECURSIVE | yamlrocks.OPT_SECRETS
)
try:
    print(yamlrocks.loads(sys.argv[2].encode(), option=option, include_dir=sys.argv[1]))
except yamlrocks.YAMLRocksError as error:
    print(type(error).__name__, error)
"""


def _load_in_time(base, document, timeout=20):
    """Load `document` against `base` in a process that may not hang; what it printed."""
    process = subprocess.run(
        [sys.executable, "-c", _LOAD_IN_TIME_SCRIPT, str(base), document],
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    assert process.returncode == 0, process.stderr[-300:]
    return process.stdout.strip()


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
@pytest.mark.parametrize("target", ["..", "."], ids=["parent", "itself"])
def test_include_dir_skips_a_symlink_to_a_directory_it_is_inside(tmp_path, target):
    """A symlink back into the walk is skipped, and the rest is still included."""
    (tmp_path / "t" / "sub").mkdir(parents=True)
    (tmp_path / "t" / "one.yaml").write_text("one")
    (tmp_path / "t" / "sub" / "two.yaml").write_text("two")
    (tmp_path / "t" / "sub" / "loop").symlink_to(target, target_is_directory=True)

    assert _load_in_time(tmp_path, "k: !include_dir_list t") == "{'k': ['one', 'two']}"


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
def test_include_dir_skips_the_loop_of_two_siblings(tmp_path):
    """Two directories linking to each other are each read from both sides, once."""
    for name, other in (("a", "b"), ("b", "a")):
        (tmp_path / "t" / name).mkdir(parents=True)
        (tmp_path / "t" / name / f"in_{name}.yaml").write_text(f"in_{name}")
        (tmp_path / "t" / name / "link").symlink_to(
            f"../{other}", target_is_directory=True
        )

    loaded = _load_in_time(tmp_path, "k: !include_dir_list t")

    assert loaded == "{'k': ['in_a', 'in_b', 'in_b', 'in_a']}"


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
def test_include_dir_through_directories_that_all_link_to_each_other_is_cut_off(
    tmp_path,
):
    """Directories that all link to each other hit the limit on listed directories."""
    # No route through them is a loop, but there are more routes than any real
    # tree has directories, and listing them needs no file to be read.
    names = "abcdefghi"
    for name in names:
        (tmp_path / "t" / name).mkdir(parents=True)
        for other in names.replace(name, ""):
            (tmp_path / "t" / name / other).symlink_to(
                f"../{other}", target_is_directory=True
            )

    refused = _load_in_time(tmp_path, "k: !include_dir_list t")

    assert refused.startswith(
        "YAMLRocksIncludeDepthError include expansion exceeded the maximum of 10000"
    )


def test_directories_listed_add_up_over_the_whole_load(tmp_path):
    """The limit on listed directories is one for the load, not one per directive."""
    for number in range(100):
        (tmp_path / "t" / f"d{number}").mkdir(parents=True)
    (tmp_path / "t" / "one.yaml").write_text("one")

    # One walk lists 101 directories and reads one file.
    few = "\n".join(f"k{number}: !include_dir_list t" for number in range(50))
    assert _load_in_time(tmp_path, few).count("'one'") == 50

    many = "\n".join(f"k{number}: !include_dir_list t" for number in range(200))
    assert _load_in_time(tmp_path, many).startswith(
        "YAMLRocksIncludeDepthError include expansion exceeded the maximum of 10000"
    )


def test_a_file_read_after_many_listed_directories_is_charged_with_them(tmp_path):
    """A plain include counts against what directory includes have used up."""
    (tmp_path / "one.yaml").write_text("one")
    for number in range(9_998):
        (tmp_path / "t" / f"d{number}").mkdir(parents=True)

    # The walk lists `t` and its 9,998 directories, and reads nothing.
    within = "d: !include_dir_list t\na: !include one.yaml"
    assert _load_in_time(tmp_path, within) == "{'d': [], 'a': 'one'}"

    beyond = within + "\nb: !include one.yaml"
    assert _load_in_time(tmp_path, beyond).startswith(
        "YAMLRocksIncludeDepthError include expansion exceeded the maximum of 10000"
    )


def test_one_directory_with_more_files_than_a_load_may_read_is_refused(tmp_path):
    """Files count when the walk finds them, so a huge directory is refused up front."""
    (tmp_path / "t").mkdir()
    for number in range(10_000):
        (tmp_path / "t" / f"f{number}.yaml").touch()

    # The directory itself and its files are one more than the limit.
    refused = _load_in_time(tmp_path, "k: !include_dir_list t")

    assert refused.startswith(
        "YAMLRocksIncludeDepthError include expansion exceeded the maximum of 10000"
        " files and directories"
    )


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
def test_directory_entries_looked_at_are_bounded(tmp_path):
    """Entries that are never read still count: listing them is the work."""
    (tmp_path / "t" / "big").mkdir(parents=True)
    for number in range(2000):
        (tmp_path / "t" / "big" / f"asset{number}.png").touch()
    # Every link lists the 2000 entries again, without one YAML file in them.
    for number in range(600):
        (tmp_path / "t" / f"link{number}").symlink_to("big", target_is_directory=True)

    # A million entries are looked at before the budget ends it. That is quick
    # on real hardware and takes minutes on an emulated one, where the usual
    # limit failed a run that was not hanging.
    refused = _load_in_time(tmp_path, "k: !include_dir_list t", timeout=300)

    assert refused.startswith(
        "YAMLRocksIncludeDepthError directory includes listed more than the maximum"
        " of 1000000 directory entries"
    )


@pytest.mark.skipif(sys.platform != "linux", reason="file leases are a Linux feature")
def test_include_of_a_leased_file_waits_for_the_lease(tmp_path):
    """A file another process holds a lease on is read once the lease is given up."""
    # File servers take such leases. An open that may not wait fails on one, so
    # the loader has to try again until the holder has let go.
    import fcntl
    import signal
    import threading

    (tmp_path / "x.yaml").write_text("leased")
    descriptor = os.open(tmp_path / "x.yaml", os.O_RDONLY)
    # The kernel tells the holder with SIGIO that an open ran into its lease.
    # That signal ends a process that does not handle it, and it is the proof
    # here that the loader's open did meet the lease.
    met = threading.Event()
    previous = signal.signal(signal.SIGIO, lambda *_: met.set())
    try:
        try:
            fcntl.fcntl(descriptor, fcntl.F_SETLEASE, fcntl.F_WRLCK)
        except OSError:
            pytest.skip("this filesystem or user cannot take a file lease")

        def release_once_met():
            met.wait(timeout=15)
            fcntl.fcntl(descriptor, fcntl.F_SETLEASE, fcntl.F_UNLCK)

        release = threading.Thread(target=release_once_met)
        release.start()
        try:
            loaded = _load_in_time(tmp_path, "k: !include x.yaml")
        finally:
            release.join()
    finally:
        signal.signal(signal.SIGIO, previous)
        os.close(descriptor)

    assert met.is_set(), "the open of the include never met the lease"
    assert loaded == "{'k': 'leased'}"


@pytest.mark.skipif(sys.platform == "win32", reason="needs named pipes")
@pytest.mark.parametrize("document", ["k: !include t/x.yaml", "k: !include_dir_list t"])
def test_include_of_a_named_pipe_is_refused(tmp_path, document):
    """A named pipe is an unreadable include, not one to wait for."""
    (tmp_path / "t").mkdir()
    os.mkfifo(tmp_path / "t" / "x.yaml")

    refused = _load_in_time(tmp_path, document)

    assert refused.startswith("YAMLRocksIncludeNotFoundError cannot read included file")
    assert "not a regular file" in refused


@pytest.mark.skipif(sys.platform == "win32", reason="needs named pipes")
def test_secrets_yaml_that_is_a_named_pipe_is_an_error(tmp_path):
    """A `secrets.yaml` that is a named pipe fails the load without waiting for it."""
    os.mkfifo(tmp_path / "secrets.yaml")

    refused = _load_in_time(tmp_path, "k: !secret pw")

    assert refused.startswith(
        "YAMLRocksIncludeNotFoundError cannot read 'secrets.yaml'"
    )
    assert "not a regular file" in refused


@pytest.mark.skipif(sys.platform == "win32", reason="needs named pipes")
def test_an_unreadable_secrets_yaml_does_not_fall_back_to_one_above(tmp_path):
    """A `secrets.yaml` that cannot be read is not skipped for the one above it."""
    # Skipping it would hand out the parent's value for a name the nearer file
    # was meant to define, without a word.
    (tmp_path / "secrets.yaml").write_text("pw: from-above\n")
    (tmp_path / "sub").mkdir()
    (tmp_path / "sub" / "x.yaml").write_text("!secret pw\n")

    # Without a nearer file the search does go up.
    assert _load_in_time(tmp_path, "k: !include sub/x.yaml") == "{'k': 'from-above'}"

    os.mkfifo(tmp_path / "sub" / "secrets.yaml")
    refused = _load_in_time(tmp_path, "k: !include sub/x.yaml")

    assert refused.startswith(
        "YAMLRocksIncludeNotFoundError cannot read 'secrets.yaml'"
    )


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
def test_a_secrets_yaml_that_does_not_resolve_does_not_fall_back_either(tmp_path):
    """A `secrets.yaml` that links to itself is there, so it is not skipped."""
    (tmp_path / "secrets.yaml").write_text("pw: from-above\n")
    (tmp_path / "sub").mkdir()
    (tmp_path / "sub" / "x.yaml").write_text("!secret pw\n")
    (tmp_path / "sub" / "secrets.yaml").symlink_to("secrets.yaml")

    refused = _load_in_time(tmp_path, "k: !include sub/x.yaml")

    assert refused.startswith(
        "YAMLRocksIncludeNotFoundError cannot read 'secrets.yaml'"
    )


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
def test_a_secrets_yaml_that_links_to_nothing_is_missing(tmp_path):
    """A `secrets.yaml` that is a link to a file that is not there counts as missing."""
    (tmp_path / "secrets.yaml").write_text("pw: from-above\n")
    (tmp_path / "sub").mkdir()
    (tmp_path / "sub" / "x.yaml").write_text("!secret pw\n")
    (tmp_path / "sub" / "secrets.yaml").symlink_to("gone.yaml")

    assert _load_in_time(tmp_path, "k: !include sub/x.yaml") == "{'k': 'from-above'}"


# -- A tree that changes while it is read -------------------------------------

# Swaps two directory entries as fast as it can, in the directory it runs in. It
# ends on its own after a while, so it cannot outlive a test that was killed.
_SWAPPER = """
import ctypes, time

AT_FDCWD, RENAME_EXCHANGE = -100, 2
renameat2 = ctypes.CDLL(None).renameat2
deadline = time.monotonic() + 20
print("ready", flush=True)
while time.monotonic() < deadline:
    for _ in range(200):
        renameat2(AT_FDCWD, b"sub", AT_FDCWD, b"swap", RENAME_EXCHANGE)
"""

# Replaces a file with a new one of the same content, the way editors and
# configuration tools save: write beside it, then rename over it.
_REPLACER = """
import os, time

deadline = time.monotonic() + 20
print("ready", flush=True)
while time.monotonic() < deadline:
    for _ in range(200):
        with open("new.tmp", "w") as file:
            file.write("v: inside\\n")
        os.replace("new.tmp", "x.yaml")
"""


@contextlib.contextmanager
def _running(script, directory):
    """Run `script` in `directory` for as long as the block lasts."""
    process = subprocess.Popen(
        [sys.executable, "-c", script], cwd=directory, stdout=subprocess.PIPE
    )
    try:
        assert process.stdout.readline().strip() == b"ready"
        yield
        assert process.poll() is None, "the process stopped before the test did"
    finally:
        process.kill()
        process.communicate()


def _can_exchange(directory):
    """Whether two entries of `directory` can be exchanged in one step."""
    renameat2 = getattr(ctypes.CDLL(None), "renameat2", None)
    if renameat2 is None:
        return False

    one, two = os.fsencode(directory / "sub"), os.fsencode(directory / "swap")
    # Twice, which leaves the two entries where they were.
    return all(renameat2(-100, one, -100, two, 2) == 0 for _ in range(2))


@pytest.mark.skipif(sys.platform != "linux", reason="needs renameat2")
def test_directory_swapped_during_the_load_cannot_leave_the_base(tmp_path):
    """A directory swapped during a load gets no include or secret read outside the base."""
    base, outside = tmp_path / "base", tmp_path / "outside"
    (base / "sub").mkdir(parents=True)
    outside.mkdir()
    # The same names on both sides: a directory is listed by its path, so a
    # swapped one decides which files are read, though never what is in them.
    for name in ("x.yaml", "token.yaml", "secrets.yaml"):
        (base / "sub" / name).write_text("v: inside\n")
        (outside / name).write_text("v: outside\n")
    (base / "sub" / "token.yaml").write_text("v: !secret v\n")
    (base / "swap").symlink_to(outside, target_is_directory=True)
    if not _can_exchange(base):
        pytest.skip("this system cannot exchange two directory entries")
    # Without it the load has only the check of the path before the open,
    # which a swap gets past: the documented fallback, not what is tested here.
    opened_file.skip_unless_located()

    allowed = {
        b"a: !include sub/x.yaml\n": {"v": "inside"},
        b"a: !include sub/token.yaml\n": {"v": "inside"},
        b"a: !include_dir_named sub\n": {
            "token": {"v": "inside"},
            "x": {"v": "inside"},
        },
    }
    option = yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS

    with _running(_SWAPPER, base):
        deadline = time.monotonic() + 2
        # At least one round, also when the process was held up past the
        # deadline before it got here.
        while True:
            for document, expected in allowed.items():
                try:
                    data = yamlrocks.loads(document, option=option, include_dir=base)
                except yamlrocks.YAMLRocksError:
                    continue
                assert data == {"a": expected}

            if time.monotonic() >= deadline:
                break


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX rename semantics")
def test_file_replaced_during_the_load_still_reads(tmp_path):
    """A file replaced by a rename over and over during a load still reads."""
    (tmp_path / "x.yaml").write_text("v: inside\n")

    with _running(_REPLACER, tmp_path):
        deadline = time.monotonic() + 1
        # The file that was opened may be gone by the time it is checked,
        # which is no escape: it is opened again. At least one load, also
        # when the process was held up past the deadline before it got here.
        while True:
            data = yamlrocks.loads(
                b"a: !include x.yaml\n",
                option=yamlrocks.OPT_INCLUDES,
                include_dir=tmp_path,
            )
            assert data == {"a": {"v": "inside"}}

            if time.monotonic() >= deadline:
                break


# -- Environment exposure via !env_var ---------------------------------------


def test_env_var_reaches_arbitrary_environment_when_enabled(monkeypatch):
    """``OPT_ENV_VAR`` grants the document any environment variable by name.

    This documents the trust boundary: there is no allowlist, so the flag must
    only be enabled for configuration the caller fully trusts. See the security
    reference.
    """
    monkeypatch.setenv("YAMLROCKS_FAKE_SECRET", "leaked")
    data = yamlrocks.loads(
        b"value: !env_var YAMLROCKS_FAKE_SECRET\n",
        option=yamlrocks.OPT_ENV_VAR,
    )
    assert data["value"] == "leaked"


def test_env_var_is_inert_without_the_flag(monkeypatch):
    """Without ``OPT_ENV_VAR`` the environment is never consulted."""
    monkeypatch.setenv("YAMLROCKS_FAKE_SECRET", "leaked")
    data = yamlrocks.loads(b"value: !env_var YAMLROCKS_FAKE_SECRET\n")
    # The tag is inert: the scalar passes through literally, never expanded.
    assert data["value"] == "YAMLROCKS_FAKE_SECRET"


# -- Encoder callback reentrancy ---------------------------------------------


def test_dumps_default_mutating_outer_list_is_memory_safe():
    """A ``default`` callback that mutates the list being dumped must not crash.

    The encoder snapshots an exact list before conversion, so a callback that
    clears it mid-dump operates on a stable snapshot rather than a freed buffer.
    """

    class Unsupported:
        pass

    data = [1, Unsupported(), 3]

    def default(_obj):
        data.clear()  # mutate the very list being walked
        return "x"

    out = yamlrocks.dumps(data, default=default)
    assert yamlrocks.loads(out) == [1, "x", 3]


def test_dumps_default_mutating_outer_dict_is_memory_safe():
    """The same protection for an exact dict walked while ``default`` runs."""

    class Unsupported:
        pass

    data = {"a": 1, "b": Unsupported(), "c": 3}

    def default(_obj):
        data.clear()  # `PyDict_Next` forbids mutation mid-walk; we snapshot first
        return "x"

    out = yamlrocks.dumps(data, default=default)
    assert yamlrocks.loads(out) == {"a": 1, "b": "x", "c": 3}


# -- Malformed input ---------------------------------------------------------


def test_invalid_utf8_is_rejected_cleanly():
    """Invalid UTF-8 raises a clean error rather than crashing.

    Leading ASCII rules out UTF-16/32 BOM detection, so the bytes are decoded as
    UTF-8 and the malformed sequence is rejected.
    """
    with pytest.raises(ValueError):
        yamlrocks.loads(b"a: \xc0\x80bad")


@pytest.mark.parametrize(
    "junk",
    [b"\x00\x01\x02", b"{[}]", b": : :", b"!!!!", b"&&&&", b"****", b"]]]]"],
)
def test_random_junk_does_not_crash(junk):
    """Structurally invalid input returns or raises, never crashes."""
    try:
        yamlrocks.loads(junk)
    except (yamlrocks.YAMLRocksDecodeError, ValueError, TypeError):
        pass


def test_large_flat_document_is_handled():
    """A large but flat document parses without issue."""
    src = b"".join(b"key%d: value%d\n" % (i, i) for i in range(50000))
    result = yamlrocks.loads(src)
    assert len(result) == 50000


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX path semantics")
def test_missing_include_does_not_leak_paths(tmp_path):
    """A missing include raises a decode error, not a raw OS error."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError):
        yamlrocks.loads(
            b"x: !include /nonexistent/secret.yaml\n",
            option=yamlrocks.OPT_INCLUDES,
            include_dir=str(tmp_path),
        )


def test_dumps_mutating_container_does_not_use_after_free():
    """Converting an element runs Python (here a fake datetime mutates the list);
    dumps must snapshot first, not walk freed storage (was a SIGSEGV)."""
    import gc

    lst = []

    class FakeDate:
        @property
        def isoformat(self):
            def f():
                del lst[:]
                gc.collect()
                return "2020-01-01"

            return f

    lst += [[i] * 8 for i in range(60)]
    lst.append(FakeDate())
    lst += [[i] * 8 for i in range(60)]
    # Must not crash (it raises or succeeds, but the process survives).
    try:
        yamlrocks.dumps(lst)
    except Exception:
        pass


def test_roundtrip_assign_mutating_dict_does_not_panic():
    """Assigning a dict whose conversion mutates it must not panic the process.

    Building the AST node runs Python (here a value's ``__float__`` adds a key);
    the round-trip converter snapshots the entries first, so it does not iterate
    the live dict (which raised ``dictionary changed size during iteration``).
    """
    doc = yamlrocks.loads(b"x: 1\n", option=yamlrocks.OPT_ROUND_TRIP)

    class Evil:
        def __init__(self, d):
            self.d = d

        def __float__(self):
            self.d["injected"] = 99  # mutate the dict mid-conversion
            return 1.0

    data = {"a": None, "b": None}
    data["a"] = Evil(data)
    doc["x"] = data  # must not crash
    assert b"a: 1.0" in yamlrocks.dumps(doc)


def test_roundtrip_assign_mutating_list_does_not_panic():
    """The same protection for a list assigned into a round-trip document."""
    doc = yamlrocks.loads(b"x: 1\n", option=yamlrocks.OPT_ROUND_TRIP)
    items: list = []

    class Evil:
        def __float__(self):
            items.append("injected")  # mutate the list mid-conversion
            return 2.0

    items.extend([Evil(), None])
    doc["x"] = items  # must not crash
    yamlrocks.dumps(doc)


def test_annotated_alias_bomb_is_bounded():
    """A doubling alias bomb (2^N nodes at N hops) must be bounded on the
    annotated/round-trip paths, not expand until OOM."""
    src = "a0: &a0 [x]\n"
    for i in range(1, 40):
        src += f"a{i}: &a{i} [*a{i - 1}, *a{i - 1}]\n"
    src += "top: *a39\n"
    # Returns quickly and bounded, rather than hanging or exhausting memory.
    doc = yamlrocks.loads(src.encode(), option=yamlrocks.OPT_ROUND_TRIP)
    assert doc.to_yaml()  # terminates


def test_schema_validation_alias_bomb_is_bounded():
    """Validating a round-trip document against a schema must bound alias
    expansion, not abort the process.

    The schema validator has its own alias-expansion pass; before it shared the
    node budget the rest of the library uses, a sub-400-byte bomb loaded with
    OPT_ROUND_TRIP plus any schema expanded exponentially and aborted the
    interpreter (an uncatchable SIGABRT), bypassing the decode-time guard.
    """
    src = "a0: &a0 [x]\n"
    for i in range(1, 40):
        src += f"a{i}: &a{i} [*a{i - 1}, *a{i - 1}]\n"
    src += "top: *a39\n"
    # Must terminate (raise or succeed) without aborting the process.
    try:
        yamlrocks.loads(
            src.encode(), option=yamlrocks.OPT_ROUND_TRIP, schema={"type": "object"}
        )
    except Exception:
        pass


# A doubling alias bomb (2^N nodes at N hops) run through the round-trip and
# schema-validation paths. The in-process tests above catch a crash or OOM
# quickly; this script runs in a subprocess so a *time* regression (the bomb
# expanding for a long time before terminating, or hanging outright) is caught
# by the parent's wall-clock timeout instead of silently passing after the work.
_ALIAS_BOMB_SCRIPT = """
import yamlrocks
src = b"a0: &a0 [x]\\n"
for i in range(1, 40):
    src += f"a{i}: &a{i} [*a{i - 1}, *a{i - 1}]\\n".encode()
src += b"top: *a39\\n"
try:
    yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP, schema={"type": "object"})
except Exception:
    pass
yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_yaml()
print("OK")
"""


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess timeout semantics")
def test_alias_bomb_terminates_within_time_budget():
    """An alias bomb must terminate well within a wall-clock budget, not just
    "eventually". The shared alias-node budget bounds the work, so a regression
    that lets it expand unbounded would hang; the subprocess timeout turns that
    into a clean failure instead of a multi-minute (or infinite) test.
    """
    proc = subprocess.run(
        [sys.executable, "-c", _ALIAS_BOMB_SCRIPT], capture_output=True, timeout=30
    )
    assert proc.returncode == 0, (
        f"alias bomb did not terminate cleanly: rc={proc.returncode} "
        f"stderr={proc.stderr.decode()[:300]}"
    )
    assert proc.stdout.strip() == b"OK"


# A round-trip document resolves an alias when a read reaches it, against a node
# budget for that read alone. A bomb nobody reads costs nothing, and cannot spend
# the budget an alias elsewhere in the document needs.
_UNREAD_LAUGHS = _alias_bomb(width=9, depth=9).decode()


def test_round_trip_alias_after_an_unread_bomb_reads_whole():
    """An alias after an alias bomb reads its whole value on every read that leaves the bomb out."""
    doc = yamlrocks.loads(
        _UNREAD_LAUGHS + "ok: &o {v: 1}\nr: *o\n", option=yamlrocks.OPT_ROUND_TRIP
    )
    assert doc["r"].to_dict() == {"v": 1}
    assert doc.node["r"].value == {"v": 1}
    assert doc.node["r"]["v"].value == 1

    # The whole document holds the bomb, and is refused like `loads` refuses it.
    with pytest.raises(yamlrocks.YAMLRocksParseError, match="too many nodes"):
        doc.to_dict()


def test_round_trip_alias_into_a_bomb_is_refused():
    """An alias into a bomb raises the alias bomb error at the alias, before anything is built."""
    doc = yamlrocks.loads(
        _UNREAD_LAUGHS + "top: *a8\n", option=yamlrocks.OPT_ROUND_TRIP
    )

    # Nine objects would hold its 9^9 leaves, but anything that encodes them
    # goes through them all.
    with pytest.raises(yamlrocks.YAMLRocksParseError) as err:
        _ = doc.node["top"].value
    assert str(err.value) == (
        "document expands to too many nodes (possible alias bomb) at line 10, column 6"
    )


# Peak memory only grows, so this runs in a fresh process: what the reads add
# shows only against a peak the load set. Expanding the bomb on every read, as
# eager expansion did, peaked some 300 MB above it.
_UNREAD_BOMB_SCRIPT = """
import resource, sys, yamlrocks
doc = yamlrocks.loads(sys.stdin.read(), option=yamlrocks.OPT_ROUND_TRIP)
before = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
doc["z"]
len(doc)
doc.node["z"].value
after = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
# The peak in bytes on macOS, in kilobytes elsewhere.
print((after - before) * (1 if sys.platform == "darwin" else 1024))
"""


@pytest.mark.skipif(sys.platform == "win32", reason="no resource module")
def test_round_trip_reads_past_an_unread_bomb_do_not_expand_it():
    """Reading a key next to an alias bomb does not expand the bomb."""
    proc = subprocess.run(
        [sys.executable, "-c", _UNREAD_BOMB_SCRIPT],
        input=(_UNREAD_LAUGHS + "z: 1\n").encode(),
        capture_output=True,
        timeout=60,
        check=True,
    )
    assert int(proc.stdout) < 50 * 1024 * 1024


# A doubling lattice of includes (each file includes the next twice) re-expands a
# shared subtree once per route, so without a total-expansion budget it reads the
# leaf 2**depth times: a few tiny files, billions of reads. The depth cap does not
# catch it (the lattice is wide, not deep). Runs in a subprocess so a regression
# that removes the budget is caught by the wall-clock timeout, not left to hang.
_INCLUDE_FANOUT_SCRIPT = """
import os, tempfile, yamlrocks
d = tempfile.mkdtemp()
depth = 40  # 2**40 leaf reads without the expansion budget
for i in range(depth):
    with open(os.path.join(d, f"c{i}.yaml"), "w") as f:
        f.write(f"a: !include c{i + 1}.yaml\\nb: !include c{i + 1}.yaml\\n")
with open(os.path.join(d, f"c{depth}.yaml"), "w") as f:
    f.write("leaf: 1\\n")
try:
    yamlrocks.loads(
        b"root: !include c0.yaml\\n", option=yamlrocks.OPT_INCLUDES, include_dir=d
    )
    raise SystemExit("include fan-out was not rejected")
except yamlrocks.YAMLRocksDecodeError:
    pass
print("OK")
"""


@pytest.mark.skipif(sys.platform == "win32", reason="subprocess timeout semantics")
def test_include_fanout_terminates_within_time_budget():
    """A diamond lattice of includes must terminate within a wall-clock budget,
    not just "eventually". The total-expansion budget bounds the work; a
    regression that drops it would re-expand a shared subtree 2**depth times and
    hang, which the subprocess timeout turns into a clean failure.
    """
    proc = subprocess.run(
        [sys.executable, "-c", _INCLUDE_FANOUT_SCRIPT], capture_output=True, timeout=30
    )
    assert proc.returncode == 0, (
        f"include fan-out did not terminate cleanly: rc={proc.returncode} "
        f"stderr={proc.stderr.decode()[:300]}"
    )
    assert proc.stdout.strip() == b"OK"


# -- Files included more than once --------------------------------------------

# Aliases stand in for size below: the budget of ten million nodes is crossed
# with a few thousand nodes in memory.
_INCLUDE_BUDGET = "include expansion exceeded the maximum of 10000000 nodes"
_ALIAS_BUDGET = "document expands to too many nodes"

_REPEAT_LOADS = pytest.mark.parametrize(
    "option",
    [0, yamlrocks.OPT_ANNOTATED, yamlrocks.OPT_ROUND_TRIP],
    ids=["fast", "annotated", "round-trip"],
)


def _repeating_file(aliases: int) -> str:
    """A file of `1005 + 1001 * aliases` nodes with its aliases written out."""
    ones = ", ".join(["1"] * 1000)
    repeats = ", ".join(["*a"] * aliases)
    return f"a: &a [{ones}]\nb: [{repeats}]\n"


def _plain_file(nodes: int) -> str:
    """A file of `nodes` nodes: a sequence and its items."""
    return "- 1\n" * (nodes - 1)


def _include_many(target: str, times: int, name: str = "k") -> str:
    """Block mapping entries that include `target` `times` times."""
    return "".join(f"{name}{n}: !include {target}\n" for n in range(times))


def _load_included(base, document: str, option: int = 0):
    """Load `document` with its includes resolved against `base`."""
    return yamlrocks.loads(
        document, option=option | yamlrocks.OPT_INCLUDES, include_dir=base
    )


@_REPEAT_LOADS
def test_a_file_included_past_the_node_budget_is_refused(tmp_path, option):
    """A file of a million nodes is refused when its repeats pass ten million."""
    (tmp_path / "big.yaml").write_text(_repeating_file(1000))

    # A read charges the aliases it meets on top of the repeats, so the fast
    # path fits fewer of this file than a round-trip load does.
    assert len(_load_included(tmp_path, _include_many("big.yaml", 5), option)) == 5

    with pytest.raises(
        yamlrocks.YAMLRocksIncludeDepthError, match=_INCLUDE_BUDGET
    ) as error:
        _load_included(tmp_path, _include_many("big.yaml", 12), option)
    assert "big.yaml" in str(error.value)
    assert error.value.file == str((tmp_path / "big.yaml").resolve())


def test_plain_nodes_of_a_repeat_count_on_a_round_trip_load(tmp_path):
    """Nodes written out are charged to the same budget as what aliases repeat."""
    # Ten times leaves 17,992 nodes of the budget.
    (tmp_path / "big.yaml").write_text(_repeating_file(1107))
    (tmp_path / "small.yaml").write_text(_plain_file(1000))
    used = _include_many("big.yaml", 10)
    option = yamlrocks.OPT_ROUND_TRIP

    # The first one is free, so these are 17 repeats.
    within = used + _include_many("small.yaml", 18, "s")
    assert _load_included(tmp_path, within, option).to_yaml().decode() == within

    beyond = used + _include_many("small.yaml", 19, "s")
    with pytest.raises(yamlrocks.YAMLRocksIncludeDepthError, match=_INCLUDE_BUDGET):
        _load_included(tmp_path, beyond, option)


@pytest.mark.parametrize("option", [0, yamlrocks.OPT_ANNOTATED])
def test_repeated_files_and_aliases_share_one_budget(tmp_path, option):
    """What the root's aliases expand to and what included files repeat add up."""
    # The aliases leave 19,021 nodes of the budget.
    ones = ", ".join(["1"] * 1000)
    used = (
        f"a: &a [{ones}]\n"
        f"b: &b [{', '.join(['*a'] * 999)}]\n"
        f"c: [{', '.join(['*b'] * 8)}]\n"
        f"d: [{', '.join(['*a'] * 980)}]\n"
    )
    (tmp_path / "small.yaml").write_text(_plain_file(1000))
    (tmp_path / "large.yaml").write_text(_plain_file(20_000))

    within = _load_included(tmp_path, used + _include_many("small.yaml", 20), option)
    assert within["k19"] == [1] * 999
    with pytest.raises(yamlrocks.YAMLRocksParseError, match=_ALIAS_BUDGET):
        _load_included(tmp_path, used + _include_many("small.yaml", 21), option)

    # A file larger than what is left is real input the first time.
    once = _load_included(tmp_path, used + _include_many("large.yaml", 1), option)
    assert len(once["k0"]) == 19_999
    with pytest.raises(yamlrocks.YAMLRocksParseError, match=_ALIAS_BUDGET):
        _load_included(tmp_path, used + _include_many("large.yaml", 2), option)


@_REPEAT_LOADS
def test_a_small_file_included_many_times_loads(tmp_path, option):
    """Hundreds of repeats of an ordinary file load, each with its content."""
    (tmp_path / "small.yaml").write_text("x: 1\ny: [2, 3]\n")

    loaded = _load_included(tmp_path, _include_many("small.yaml", 500), option)

    if option == yamlrocks.OPT_ROUND_TRIP:
        loaded = loaded.to_dict()
    assert loaded == {f"k{n}": {"x": 1, "y": [2, 3]} for n in range(500)}


@_REPEAT_LOADS
def test_a_repeat_reached_through_other_files_is_charged(tmp_path, option):
    """Files that are each included once still repeat the one they all include."""
    (tmp_path / "big.yaml").write_text(_repeating_file(1000))
    for number in range(12):
        (tmp_path / f"via{number}.yaml").write_text("x: !include big.yaml\n")
    root = "".join(f"k{n}: !include via{n}.yaml\n" for n in range(12))

    with pytest.raises(yamlrocks.YAMLRocksIncludeDepthError, match=_INCLUDE_BUDGET):
        _load_included(tmp_path, root, option)


@_REPEAT_LOADS
@pytest.mark.parametrize("form", ["named", "list", "merge_named", "merge_list"])
def test_a_directory_included_past_the_node_budget_is_refused(tmp_path, form, option):
    """A directory directive that reads the same file again repeats that file."""
    (tmp_path / "t").mkdir()
    (tmp_path / "t" / "big.yaml").write_text(_repeating_file(1000))

    def root(times):
        return "".join(f"k{n}: !include_dir_{form} t\n" for n in range(times))

    assert len(_load_included(tmp_path, root(5), option)) == 5
    with pytest.raises(yamlrocks.YAMLRocksIncludeDepthError, match=_INCLUDE_BUDGET):
        _load_included(tmp_path, root(12), option)


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
@_REPEAT_LOADS
def test_symlinks_to_one_file_in_a_directory_are_repeats(tmp_path, option):
    """Links to one file are the same file, whatever they are called."""
    (tmp_path / "big.yaml").write_text(_repeating_file(1000))
    (tmp_path / "t").mkdir()
    for number in range(12):
        (tmp_path / "t" / f"link{number}.yaml").symlink_to("../big.yaml")

    with pytest.raises(yamlrocks.YAMLRocksIncludeDepthError, match=_INCLUDE_BUDGET):
        _load_included(tmp_path, "k: !include_dir_named t", option)


# -- Secrets used more than once ----------------------------------------------


def _use_secret(name: str, times: int) -> str:
    """Block mapping entries that use the secret `name` `times` times."""
    return "".join(f"u{n}: !secret {name}\n" for n in range(times))


def _write_secrets(base, **secrets: int) -> None:
    """A secrets.yaml in `base` with each named secret a list of that many nodes."""
    text = "".join(
        f"{name}:\n" + "  - 1\n" * (nodes - 1) for name, nodes in secrets.items()
    )
    (base / "secrets.yaml").write_text(text)


@pytest.mark.parametrize("option", [0, yamlrocks.OPT_ANNOTATED])
def test_repeated_secrets_and_aliases_share_one_budget(tmp_path, option):
    """What the root's aliases expand to and what a secret used again repeats add up."""
    # The aliases leave 19,021 nodes of the budget.
    ones = ", ".join(["1"] * 1000)
    used = (
        f"a: &a [{ones}]\n"
        f"b: &b [{', '.join(['*a'] * 999)}]\n"
        f"c: [{', '.join(['*b'] * 8)}]\n"
        f"d: [{', '.join(['*a'] * 980)}]\n"
    )
    _write_secrets(tmp_path, small=1000, large=20_000)
    option |= yamlrocks.OPT_SECRETS

    # The first use is free, so these are 19 repeats.
    within = yamlrocks.loads(
        used + _use_secret("small", 20), option=option, include_dir=tmp_path
    )
    assert within["u19"] == [1] * 999
    with pytest.raises(yamlrocks.YAMLRocksParseError, match=_ALIAS_BUDGET):
        yamlrocks.loads(
            used + _use_secret("small", 21), option=option, include_dir=tmp_path
        )

    # A secret larger than what is left is real input the first time.
    once = yamlrocks.loads(
        used + _use_secret("large", 1), option=option, include_dir=tmp_path
    )
    assert len(once["u0"]) == 19_999
    with pytest.raises(yamlrocks.YAMLRocksParseError, match=_ALIAS_BUDGET):
        yamlrocks.loads(
            used + _use_secret("large", 2), option=option, include_dir=tmp_path
        )


def test_a_secret_used_again_counts_on_a_round_trip_load(tmp_path):
    """A round-trip load charges a secret used again to the budget of repeated files."""
    # Ten times leaves 17,992 nodes of the budget.
    (tmp_path / "big.yaml").write_text(_repeating_file(1107))
    _write_secrets(tmp_path, small=1000)
    used = _include_many("big.yaml", 10)
    option = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS

    # The first use is free, so these are 17 repeats.
    within = used + _use_secret("small", 18)
    document = yamlrocks.loads(within, option=option, include_dir=tmp_path)
    assert document.to_yaml().decode() == within

    beyond = used + _use_secret("small", 19)
    with pytest.raises(yamlrocks.YAMLRocksParseError, match=_ALIAS_BUDGET) as error:
        yamlrocks.loads(beyond, option=option, include_dir=tmp_path)
    # The use that goes over the budget is the one reported.
    assert error.value.line == 29


def test_secrets_of_one_file_are_each_free_the_first_time(tmp_path):
    """Two secrets used once each repeat nothing, however large they are."""
    (tmp_path / "big.yaml").write_text(_repeating_file(1107))
    _write_secrets(tmp_path, one=15_000, two=15_000)
    used = _include_many("big.yaml", 10)
    option = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS

    once = used + "a: !secret one\nb: !secret two\n"
    document = yamlrocks.loads(once, option=option, include_dir=tmp_path)
    assert document.to_yaml().decode() == once

    with pytest.raises(yamlrocks.YAMLRocksParseError, match=_ALIAS_BUDGET):
        yamlrocks.loads(
            once + "c: !secret one\nd: !secret two\n",
            option=option,
            include_dir=tmp_path,
        )


def test_secrets_that_alias_one_anchor_are_each_charged(tmp_path):
    """Secrets that are aliases of one anchor repeat it, each used only once."""
    # Ten times leaves 17,992 nodes of the budget.
    (tmp_path / "big.yaml").write_text(_repeating_file(1107))
    aliases = "".join(f"s{n}: *a\n" for n in range(18))
    (tmp_path / "secrets.yaml").write_text("base: &a\n" + "  - 1\n" * 999 + aliases)
    used = _include_many("big.yaml", 10)
    option = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS

    def root(secrets: int) -> str:
        return used + "".join(f"u{n}: !secret s{n}\n" for n in range(secrets))

    document = yamlrocks.loads(root(17), option=option, include_dir=tmp_path)
    assert document.to_yaml().decode() == root(17)

    with pytest.raises(yamlrocks.YAMLRocksParseError, match=_ALIAS_BUDGET):
        yamlrocks.loads(root(18), option=option, include_dir=tmp_path)


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX symlink semantics")
def test_links_to_one_secrets_file_are_the_same_secrets(tmp_path):
    """A secret read through links to one secrets.yaml is one secret used again."""
    # Ten times leaves 17,992 nodes of the budget.
    (tmp_path / "big.yaml").write_text(_repeating_file(1107))
    _write_secrets(tmp_path, small=1000)
    for number in range(19):
        (tmp_path / f"d{number}").mkdir()
        (tmp_path / f"d{number}" / "secrets.yaml").symlink_to("../secrets.yaml")
        (tmp_path / f"d{number}" / "uses.yaml").write_text("x: !secret small\n")
    used = _include_many("big.yaml", 10)
    option = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS

    def root(directories: int) -> str:
        return used + "".join(
            f"u{n}: !include d{n}/uses.yaml\n" for n in range(directories)
        )

    # The first use is free, so these are 17 repeats.
    document = yamlrocks.loads(root(18), option=option, include_dir=tmp_path)
    assert document.to_yaml().decode() == root(18)

    with pytest.raises(yamlrocks.YAMLRocksParseError, match=_ALIAS_BUDGET):
        yamlrocks.loads(root(19), option=option, include_dir=tmp_path)


@_REPEAT_LOADS
def test_a_small_secret_used_many_times_loads(tmp_path, option):
    """Hundreds of uses of an ordinary secret load, each with its value."""
    (tmp_path / "secrets.yaml").write_text("login: {user: me, hosts: [a, b]}\n")

    loaded = yamlrocks.loads(
        _use_secret("login", 500),
        option=option | yamlrocks.OPT_SECRETS,
        include_dir=tmp_path,
    )

    if option == yamlrocks.OPT_ROUND_TRIP:
        loaded = loaded.to_dict()
    assert loaded == {f"u{n}": {"user": "me", "hosts": ["a", "b"]} for n in range(500)}


def test_schema_validation_resolves_aliases():
    """The schema validator still sees an alias as its referent, not null."""
    src = b"defaults: &d {port: 80}\nserver: *d\n"
    schema = {
        "type": "object",
        "properties": {
            "server": {
                "type": "object",
                "properties": {"port": {"type": "integer"}},
                "required": ["port"],
            }
        },
    }
    # Validates cleanly: `*d` resolves to `{port: 80}`, satisfying the schema.
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP, schema=schema)


# -- YAML 1.1 line breaks in emitted scalars ---------------------------------
#
# NEL (U+0085), LS (U+2028) and PS (U+2029) are ordinary characters in YAML 1.2,
# but PyYAML and libyaml break lines on them. Written raw, a string an honest
# application dumps would turn into new structure for those readers, so every
# new scalar holding one is written double-quoted with `\N`, `\L` or `\P`.

YAML_11_LINE_BREAKS = ["\x85", "\u2028", "\u2029"]

LINE_BREAK_STRINGS = [
    pytest.param(text, id=f"{position}-U+{ord(char):04X}")
    for char in YAML_11_LINE_BREAKS
    for position, text in (
        ("start", f"{char}value"),
        ("middle", f"va{char}lue"),
        ("end", f"value{char}"),
    )
]

LINE_BREAK_DUMPS = {
    "default": lambda data: yamlrocks.dumps(data),
    "yaml-1.1": lambda data: yamlrocks.dumps(data, option=yamlrocks.OPT_YAML_1_1),
    "pyyaml-compat": lambda data: yamlrocks.dumps(
        data, option=yamlrocks.OPT_PYYAML_COMPAT
    ),
    "flow": lambda data: yamlrocks.dumps(data, option=yamlrocks.OPT_FLOW_STYLE),
    "single-quotes": lambda data: yamlrocks.dumps(
        data, option=yamlrocks.OPT_SINGLE_QUOTES
    ),
    "represent-auto": lambda data: yamlrocks.dumps(data, represent=lambda _: None),
    "compat-safe-dump": lambda data: yamlrocks.compat.safe_dump(data).encode(),
}


def _pyyaml_loaders():
    """The PyYAML safe loaders available here: the pure one, and libyaml's when built."""
    yaml = pytest.importorskip("yaml")
    loaders = [yaml.SafeLoader]
    if hasattr(yaml, "CSafeLoader"):
        loaders.append(yaml.CSafeLoader)
    return yaml, loaders


def _assert_reads_back_everywhere(out: bytes, expected) -> None:
    """Assert `out` holds no raw NEL/LS/PS and reads as `expected` in YAMLRocks and PyYAML."""
    text = out.decode("utf-8")
    for char in YAML_11_LINE_BREAKS:
        assert char not in text, f"raw U+{ord(char):04X} in {out!r}"

    assert yamlrocks.loads(out) == expected

    yaml, loaders = _pyyaml_loaders()
    for loader in loaders:
        assert yaml.load(text, Loader=loader) == expected, loader.__name__


def _line_break_shapes(text: str):
    """The shapes a string reaches the emitter in: block and flow, value and key."""
    return [
        {"value": text},
        {text: "value"},
        [text],
        {"outer": {"key": [text, {text: text}]}},
        {"multi": f"line one\n{text}\nline three\n"},
    ]


def test_line_separator_injection_into_admin_key_is_escaped():
    """A string carrying LS-separated `admin: true` stays one string for PyYAML."""
    evil = {"admin": False, "user": "bob\u2028admin:\u2028 true"}

    out = yamlrocks.dumps(evil)

    assert out == b'admin: false\nuser: "bob\\Ladmin:\\L true"\n'
    _assert_reads_back_everywhere(out, evil)


def test_nel_cannot_start_a_sequence_entry_or_a_comment():
    """A NEL before `- ` or `#` neither adds an entry nor cuts the value in PyYAML."""
    for data in (["bob\x85- evil"], {"k": "a\x85#b"}, ["a\x85b"]):
        _assert_reads_back_everywhere(yamlrocks.dumps(data), data)


@pytest.mark.parametrize("dump", LINE_BREAK_DUMPS.values(), ids=LINE_BREAK_DUMPS)
@pytest.mark.parametrize("text", LINE_BREAK_STRINGS)
def test_yaml_11_line_breaks_are_escaped_by_every_dumper(text, dump):
    """Every dump mode writes NEL/LS/PS escaped, in keys and values, block and flow."""
    for data in _line_break_shapes(text):
        _assert_reads_back_everywhere(dump(data), data)


@pytest.mark.parametrize("text", LINE_BREAK_STRINGS)
def test_yaml_11_line_breaks_are_escaped_in_round_trip_assignment(text):
    """A string assigned into a round-trip document is written with NEL/LS/PS escaped."""
    source = "admin: false\nuser: bob\nflow: [a, {b: c}]\n"
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    doc["user"] = text
    doc["flow"][0] = text
    doc["flow"][1][text] = text
    doc[text] = f"first\n{text}\n"

    expected = {
        "admin": False,
        "user": text,
        "flow": [text, {"b": "c", text: text}],
        text: f"first\n{text}\n",
    }
    _assert_reads_back_everywhere(doc.to_yaml(), expected)


@pytest.mark.parametrize("style", ["single", "plain", "literal", "folded"])
@pytest.mark.parametrize("text", LINE_BREAK_STRINGS)
def test_explicit_styles_refuse_yaml_11_line_breaks(text, style):
    """An explicit style that cannot escape NEL/LS/PS refuses the value, like a control character."""
    with pytest.raises(ValueError, match="NEL, LS, or PS"):
        yamlrocks.dumps(
            {"k": "s"},
            represent=lambda v: (
                yamlrocks.YAMLRocksScalar(text, style=style) if v == "s" else None
            ),
        )


@pytest.mark.parametrize("text", LINE_BREAK_STRINGS)
def test_explicit_double_style_escapes_yaml_11_line_breaks(text):
    """An explicit double-quoted style writes NEL/LS/PS escaped, in a key and a value."""
    out = yamlrocks.dumps(
        {"k": "s"},
        represent=lambda v: (
            yamlrocks.YAMLRocksScalar(text, style="double") if v in ("k", "s") else None
        ),
    )
    _assert_reads_back_everywhere(out, {text: text})


@pytest.mark.parametrize("style", ["single", "plain", "literal", "folded"])
def test_node_style_setter_refuses_yaml_11_line_breaks(style):
    """Restyling a scalar holding LS to a style that cannot escape it is refused."""
    doc = yamlrocks.loads("k: x\n", option=yamlrocks.OPT_ROUND_TRIP)
    doc["k"] = "a\u2028b"
    with pytest.raises(ValueError, match="NEL, LS, or PS"):
        doc.node["k"].style = style

    doc.node["k"].style = "double"
    _assert_reads_back_everywhere(doc.to_yaml(), {"k": "a\u2028b"})


def test_unmodified_source_with_raw_yaml_11_line_breaks_reemits_byte_for_byte():
    """A source that wrote NEL/LS/PS raw re-emits byte for byte, also with edits elsewhere."""
    source = (
        "plain: a\u2028b\n"
        "single: 'c\x85d'\n"
        'double: "e\u2029f"\n'
        "k\u2028ey: v\n"
        "block: |\n  g\x85h\n"
        "flow: [i\u2028j, 'k\u2029', {l\x85: \"m\u2028\"}]\n"
    )
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    assert doc.to_yaml() == source.encode("utf-8")

    # An edit next to them leaves the loaded scalars as they were written,
    # also inside a flow collection the edit makes the emitter rebuild.
    doc["flow"][2]["new"] = 1
    doc["added"] = "n\u2028o"
    out = doc.to_yaml().decode("utf-8")
    assert out.startswith(source.replace("}]\n", ", new: 1}]\n"))
    assert out.endswith('added: "n\\Lo"\n')
    assert yamlrocks.loads(out)["flow"] == [
        "i\u2028j",
        "k\u2029",
        {"l\x85": "m\u2028", "new": 1},
    ]


def test_comment_on_a_loaded_scalar_keeps_its_raw_yaml_11_line_breaks():
    """A comment set on a loaded scalar leaves a NEL/LS/PS its source wrote raw as it was."""
    doc = yamlrocks.loads(
        "flow: [a\u2028b, 'c\x85d', \"e\u2029f\"]\n", option=yamlrocks.OPT_ROUND_TRIP
    )

    for index in range(3):
        doc.locate(["flow", index]).comment = "note"

    out = doc.to_yaml().decode("utf-8")
    for written in ("a\u2028b,", "'c\x85d',", '"e\u2029f"'):
        assert written in out
    assert yamlrocks.loads(out) == {"flow": ["a\u2028b", "c\x85d", "e\u2029f"]}


def test_restyling_a_loaded_scalar_escapes_its_raw_yaml_11_line_breaks():
    """A loaded scalar given another style is written anew, so its NEL/LS/PS is escaped."""
    doc = yamlrocks.loads(
        "plain: a\u2028b\nsingle: 'c\x85x'\n", option=yamlrocks.OPT_ROUND_TRIP
    )

    doc.locate(["plain"]).style = "double"
    doc.locate(["single"]).style = "double"

    assert doc.to_yaml() == b'plain: "a\\Lb"\nsingle: "c\\Nx"\n'
    _assert_reads_back_everywhere(
        doc.to_yaml(), {"plain": "a\u2028b", "single": "c\x85x"}
    )


def test_rebuilt_include_directive_keeps_its_raw_yaml_11_line_breaks(tmp_path):
    """An include directive written back keeps a NEL/LS/PS its target was written with."""
    (tmp_path / "p\u2028q.yaml").write_bytes(b"k: v\n")
    source = "d: {x: !include 'p\u2028q.yaml', y: 1}\n"
    main = tmp_path / "main.yaml"
    # As bytes: text mode would write `\r\n` on Windows.
    main.write_bytes(source.encode("utf-8"))
    doc = yamlrocks.load(main, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES)

    # A new entry makes the emitter rebuild the flow mapping, directive included.
    doc["d"]["z"] = 3

    assert doc.to_yaml().decode("utf-8") == source.replace("y: 1}", "y: 1, z: 3}")


def test_rebuilt_include_directive_keeps_an_escaped_yaml_11_line_break_escaped(
    tmp_path,
):
    """An include directive whose double-quoted target escaped a NEL/LS/PS is written back escaped."""
    (tmp_path / "p\u2028q.yaml").write_bytes(b"k: v\n")
    source = 'd: {x: !include "p\\Lq.yaml", y: 1}\n'
    main = tmp_path / "main.yaml"
    # As bytes: text mode would write `\r\n` on Windows.
    main.write_bytes(source.encode("utf-8"))
    doc = yamlrocks.load(main, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES)

    doc["d"]["z"] = 3

    assert doc.to_yaml().decode("utf-8") == source.replace("y: 1}", "y: 1, z: 3}")


def test_loaded_scalar_moved_to_double_quotes_escapes_its_yaml_11_line_breaks():
    """A loaded scalar the emitter has to move to double quotes gets its raw NEL/LS/PS escaped."""
    # Single quotes cannot hold the line break this scalar folds to, so a
    # rebuild writes it in double quotes, where a raw NEL would be a line
    # break to PyYAML.
    doc = yamlrocks.loads("flow: ['a\x85b\n\n  c']\n", option=yamlrocks.OPT_ROUND_TRIP)

    doc.locate(["flow", 0]).comment = "note"

    out = doc.to_yaml()
    assert b'"a\\Nb\\nc"' in out
    _assert_reads_back_everywhere(out, {"flow": ["a\x85b\nc"]})


@pytest.mark.parametrize("escaped", ["\\L", "\\u2028", "\\x85"])
def test_rebuilt_scalar_mixing_raw_and_escaped_yaml_11_line_breaks_escapes_both(
    escaped,
):
    """A loaded scalar that wrote one NEL/LS/PS raw and escaped another is rebuilt with both escaped."""
    # Written raw, the escaped one would turn into a line break for PyYAML,
    # which read it as the character before the rebuild.
    source = f'flow: ["a\u2028b{escaped}c", two]\n'
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    assert doc.to_yaml() == source.encode("utf-8")
    value = doc.to_dict()

    doc.locate(["flow", 0]).comment = "note"

    out = doc.to_yaml()
    assert "\u2028".encode() not in out
    assert "\x85".encode() not in out
    _assert_reads_back_everywhere(out, value)


def test_rebuilt_key_mixing_raw_and_escaped_yaml_11_line_breaks_escapes_both():
    """A loaded key that wrote one NEL raw and escaped another is rebuilt with both escaped."""
    # A key is never replayed from its source, so an edit anywhere in the
    # document has it written anew.
    source = '"x\x85y\\Nz": 1\nm: {"p\x85q\\Nr": 1}\n'
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    assert doc.to_yaml() == source.encode("utf-8")

    doc["m"]["new"] = 2
    doc["added"] = 3

    out = doc.to_yaml()
    assert out == b'"x\\Ny\\Nz": 1\nm: {"p\\Nq\\Nr": 1, new: 2}\nadded: 3\n'
    _assert_reads_back_everywhere(
        out, {"x\x85y\x85z": 1, "m": {"p\x85q\x85r": 1, "new": 2}, "added": 3}
    )
