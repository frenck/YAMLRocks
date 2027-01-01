"""Deep input on a thread with a small stack never runs Python code past that stack.

The Rust descents continue on a fresh stack segment when a thread's own stack
runs low, so a deep document of plain data reads and writes on any thread.
Python code must not run there: CPython 3.14.0 aborts the process, and other
versions lose their protection against C recursion. A callback at that depth
raises a clean depth error instead.

Each case runs in a subprocess, so a regression fails its own test and not the
whole run.
"""

import subprocess
import sys

import pytest

pytestmark = pytest.mark.skipif(
    sys.platform == "win32", reason="POSIX thread stack sizing"
)

# Deep enough to leave a 256 KB stack, and within reach of a normal one.
_DEPTH = 500

_PRELUDE = """
import collections, dataclasses, datetime, decimal, enum, sys, threading
import yamlrocks as Y

DEPTH = int(sys.argv[1])
SMALL, NORMAL = 256 * 1024, 16 * 1024 * 1024

class Color(enum.Enum):
    RED = "red"

class BigEnum(enum.IntEnum):
    BIG = 10**30

@dataclasses.dataclass
class Point:
    x: int = 1

class Custom:
    def __float__(self):
        return 1.5

class Indexed(str):
    def __index__(self):
        return 7

class Hashed(str):
    def __hash__(self):
        return str.__hash__(self)

def flow(leaf, depth):
    return "[" * depth + leaf + "]" * depth

def nested(leaf, depth):
    for _ in range(depth):
        leaf = [leaf]
    return leaf

# Each step is two levels: the member, and the list it holds.
def nested_enum(depth):
    value = 1
    for _ in range(depth):
        value = enum.Enum("Level", {"MEMBER": [value]}).MEMBER
    return value

def assigned(value):
    doc = Y.loads("a: 1", option=Y.OPT_ROUND_TRIP)
    doc["a"] = value
    return doc

def to_dict(leaf, depth, option=0):
    return Y.loads(flow(leaf, depth), option=Y.OPT_ROUND_TRIP | option).to_dict()

def on_thread(stack, run, *args):
    outcome = []

    def work():
        try:
            run(*args)
            outcome.append("ok")
        except Exception as error:
            outcome.append(f"{type(error).__name__}: {error}")

    threading.stack_size(stack)
    thread = threading.Thread(target=work)
    thread.start()
    thread.join()
    return outcome[0]
"""

# Each runs Python code for the value at the bottom. By name: the error it
# raises too deep for the thread, and the call.
_PYTHON_AT_THE_BOTTOM = {
    "tag_handler": (
        "YAMLRocksParseError",
        "Y.loads(flow('!t 1', depth), tag_handler=lambda tag, value: value)",
    ),
    "tags_registry": (
        "YAMLRocksParseError",
        "Y.loads(flow('!t 1', depth), tags={'!t': lambda value: value})",
    ),
    "default": (
        "YAMLRocksUnserializableError",
        "Y.dumps(nested(Custom(), depth), default=lambda value: 1)",
    ),
    "serializers": (
        "YAMLRocksUnserializableError",
        "Y.dumps(nested(Point(), depth), serializers={Point: lambda value: ('!p', 1)})",
    ),
    "enum": ("YAMLRocksUnserializableError", "Y.dumps(nested(Color.RED, depth))"),
    "nested_enum": ("YAMLRocksUnserializableError", "Y.dumps(nested_enum(depth // 2))"),
    "big_int_enum": (
        "YAMLRocksUnserializableError",
        "Y.dumps(nested(BigEnum.BIG, depth))",
    ),
    "dataclass": ("YAMLRocksUnserializableError", "Y.dumps(nested(Point(), depth))"),
    "datetime": (
        "YAMLRocksUnserializableError",
        "Y.dumps(nested(datetime.datetime(2024, 1, 15), depth))",
    ),
    "decimal": (
        "YAMLRocksUnserializableError",
        "Y.dumps(nested(decimal.Decimal('1.5'), depth))",
    ),
    "to_json": ("YAMLRocksUnserializableError", "Y.to_json(nested(Color.RED, depth))"),
    "ordered_dict_key": (
        "YAMLRocksUnserializableError",
        "Y.dumps(nested(collections.OrderedDict({Hashed('a'): 1}), depth))",
    ),
    "assignment": ("ValueError", "assigned(nested(Custom(), depth))"),
    "assignment_of_a_subclass": ("ValueError", "assigned(nested(Indexed('x'), depth))"),
}

# None of these calls Python code while it descends.
_PLAIN_DATA = {
    "loads": "assert Y.loads(flow('1', DEPTH)) == nested(1, DEPTH)",
    "loads_mapping": "Y.loads('{a: ' * DEPTH + 'b' + '}' * DEPTH)",
    "loads_merge": "Y.loads(flow('{<<: {a: 1, b: 2}, a: 3}', DEPTH))",
    "loads_date": "Y.loads(flow('2024-01-15', DEPTH), option=Y.OPT_TIMESTAMPS)",
    "loads_aware_datetime": (
        "Y.loads(flow('2024-01-15T10:00:00+02:00', DEPTH), option=Y.OPT_TIMESTAMPS)"
    ),
    "to_dict": "to_dict('{a: 1, 2: b}', DEPTH)",
    "to_dict_date": "to_dict('2024-01-15', DEPTH, Y.OPT_TIMESTAMPS)",
    "dumps": "Y.dumps(nested({'a': 1, 2: None, 'b': [1.5, True, 'é']}, DEPTH))",
    "dumps_ordered_dict": (
        "Y.dumps(nested(collections.OrderedDict({'a': 1, 2: 'b'}), DEPTH))"
    ),
    "to_json": "Y.to_json(nested({'a': 1}, DEPTH))",
    "assignment": "assigned(nested({'a': 1, 'b': [1, 'x']}, DEPTH)).to_yaml()",
}


def _run(script: str) -> list[str]:
    """Run `script` after the prelude in a subprocess; the lines it printed."""
    proc = subprocess.run(
        [sys.executable, "-c", _PRELUDE + script, str(_DEPTH)],
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert proc.returncode == 0, f"rc={proc.returncode} {proc.stderr[-400:]}"
    return proc.stdout.splitlines()


@pytest.mark.parametrize("case", _PYTHON_AT_THE_BOTTOM)
def test_python_code_past_the_thread_stack_is_refused(case):
    """A value that takes Python code raises the depth error past the thread's stack, and works above it."""
    error, call = _PYTHON_AT_THE_BOTTOM[case]
    shallow, deep, deep_on_a_normal_stack = _run(
        f"""
run = lambda depth: {call}
print(on_thread(SMALL, run, 3))
print(on_thread(SMALL, run, DEPTH))
print(on_thread(NORMAL, run, DEPTH))
"""
    )

    assert shallow == "ok"
    assert deep.startswith(f"{error}: ")
    assert "its stack has no room left to call Python code" in deep
    assert deep_on_a_normal_stack == "ok"


@pytest.mark.parametrize("case", _PLAIN_DATA)
def test_plain_data_past_the_thread_stack_still_works(case):
    """Deep data that takes no Python code reads and writes on a small thread stack."""
    assert _run(
        f"""
def run():
    {_PLAIN_DATA[case]}
print(on_thread(SMALL, run))
"""
    ) == ["ok"]


def test_a_handler_past_the_thread_stack_is_located():
    """The depth error for a tag handler names the line and column of the tag."""
    (outcome,) = _run(
        """
source = "a: 1\\nb: " + flow("!t 1", DEPTH)
print(on_thread(SMALL, lambda: Y.loads(source, tag_handler=lambda tag, value: value)))
"""
    )
    assert outcome.endswith(f"at line 2, column {4 + _DEPTH}")


def test_a_handler_recursing_in_c_past_the_thread_stack_does_not_crash():
    """A handler that recurses in C, which only Python's own stack check stops, is refused that deep."""
    (outcome,) = _run(
        """
import os

bomb = nested(1, 1_000_000)
handler = lambda tag, value: repr(bomb)
print(on_thread(SMALL, lambda: Y.loads(flow("!t 1", DEPTH), tag_handler=handler)), flush=True)

# Freeing a list this deep is not under test.
os._exit(0)
"""
    )
    assert "its stack has no room left to call Python code" in outcome
