"""Tests for running out of memory: `MemoryError`, never an aborted interpreter.

A failed allocation in Rust aborts the process by default. YAMLRocks reserves
the memory that grows with its input in a way that can fail instead, so a
process under a memory limit (`ulimit -v`, `RLIMIT_AS`) gets a `MemoryError`
it can handle.

That holds for the large vectors, texts, tables and output buffers. A small
allocation, or a Python object, can still end the process or panic when it is
the one that fails. So these cases are calls that take nearly all of their
memory in large pieces.

Each case runs in a subprocess of its own: it lowers its own memory limit, and
an abort would take pytest down with it.
"""

from __future__ import annotations

import pathlib
import subprocess
import sys

import pytest

# Runs one call over and over, with room for a little more memory each time,
# until there is enough of it. So the limit is hit at another point of the call
# each time, whatever the platform needs to get there.
_CHILD = """
import resource, sys, yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP
MIB = 1 << 20
{setup}


def leave_room(size):
    with open("/proc/self/statm") as statm:
        in_use = int(statm.read().split()[0]) * resource.getpagesize()
    _, hard = resource.getrlimit(resource.RLIMIT_AS)
    resource.setrlimit(resource.RLIMIT_AS, (in_use + size, hard))


# An emulator can accept the limit and not hold to it.
leave_room(4 * MIB)
try:
    bytearray(64 * MIB)
except MemoryError:
    pass
else:
    sys.exit("no memory limit")

failures = 0
for room in (4, 8, 16, 32, 64, 128, 256):
    leave_room(room * MIB)
    try:
        {call}
    except MemoryError:
        failures += 1
    else:
        break
else:
    sys.exit("no room even with the last limit")

# What failed left nothing behind that breaks the next call.
assert yamlrocks.loads(b"a: [1, two]") == {{"a": [1, "two"]}}
assert yamlrocks.dumps({{"a": 1}}) == b"a: 1\\n"
print(failures)
"""

# Each case is what it needs and the call that runs out of memory. What it needs
# is small enough to build quickly, and large enough that the call takes far more
# than the first limit leaves.
_CASES = {
    "moves in the lines of a long text": (
        "text = b'a: {b: {c: \"' + (b'x' * 1_000_000 + b'\\n ') * 5 + b'y\"}}\\n'\n"
        "doc = yamlrocks.loads(text, option=RT)\n"
        "doc.node.style = 'block'",
        "doc.to_yaml()",
    ),
    "loads a sequence": (
        "source = b'- a\\n' * 400_000",
        "yamlrocks.loads(source)",
    ),
    "loads UTF-16": (
        "source = ('- a\\n' * 400_000).encode('utf-16')",
        "yamlrocks.loads(source)",
    ),
    "loads_all": (
        "source = b'--- a\\n' * 300_000",
        "yamlrocks.loads_all(source)",
    ),
    "a round-trip load of a sequence": (
        "source = b'- a\\n' * 150_000",
        "yamlrocks.loads(source, option=RT)",
    ),
    "a round-trip load of a mapping": (
        "source = b''.join(b'k%d: v\\n' % i for i in range(100_000))",
        "yamlrocks.loads(source, option=RT)",
    ),
    "a round-trip load of a scalar": (
        "source = b'a: \"' + b'x\\\\n' * 2_000_000 + b'\"'",
        "yamlrocks.loads(source, option=RT)",
    ),
    "a round-trip dumps": (
        "document = yamlrocks.loads('a: ' + 'x' * 40_000_000 + '\\nb: 1\\n', option=RT)\n"
        "document['b'] = 2",
        "yamlrocks.dumps(document)",
    ),
    "dumps a string": (
        "data = 'x' * 8_000_000",
        "yamlrocks.dumps(data)",
    ),
    "dumps an escaped string": (
        "data = 'x\\n\\x01' * 3_000_000",
        "yamlrocks.dumps(data)",
    ),
    "to_json a string": (
        "data = 'x' * 8_000_000",
        "yamlrocks.to_json(data)",
    ),
}


@pytest.mark.skipif(
    not pathlib.Path("/proc/self/statm").exists(),
    reason="reads the memory in use from /proc, and needs RLIMIT_AS to hold",
)
@pytest.mark.parametrize("case", _CASES)
def test_running_out_of_memory_raises_memory_error(case):
    """A call the memory limit is too low for raises `MemoryError`, and does not abort."""
    setup, call = _CASES[case]
    child = subprocess.run(
        [sys.executable, "-c", _CHILD.format(setup=setup, call=call)],
        capture_output=True,
        text=True,
        timeout=120,
    )
    if child.stderr.strip() == "no memory limit":
        pytest.skip("this platform does not hold to RLIMIT_AS")

    assert child.returncode == 0, child.stderr[-400:]
    assert int(child.stdout) >= 1
