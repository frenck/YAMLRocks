"""An `OrderedDict` is written in its own order, which `move_to_end()` changes.

It keeps that order next to the table of the `dict` it is, so reading the table
gives the order of insertion.
"""

from __future__ import annotations

import enum
import json
from collections import OrderedDict

import pytest

import yamlrocks


class Box:
    """A type only `default` or `serializers` can write."""

    def __init__(self, value):
        self.value = value


class Section(OrderedDict):
    """A subclass, as a configuration library has them."""


class HostileOrder(OrderedDict):
    """A subclass whose own ways to read it all raise."""

    def _refuse(self, *_args):
        raise AssertionError("read through a method of the subclass")

    __iter__ = __getitem__ = keys = values = items = _refuse


def moved(kind=OrderedDict):
    """An ordered dict with the keys `c`, `b`, `a`, inserted as `a`, `b`, `c`."""
    mapping = kind(a=1, b=2, c=3)
    mapping.move_to_end("a")
    mapping.move_to_end("c", last=False)
    return mapping


@pytest.mark.parametrize("kind", [OrderedDict, Section, HostileOrder])
def test_dumps_writes_the_order_of_the_mapping(kind):
    """dumps follows move_to_end, and runs no method of a subclass for it."""
    assert yamlrocks.dumps(moved(kind)) == b"c: 3\nb: 2\na: 1\n"


@pytest.mark.parametrize(
    "options",
    [
        {"default": lambda box: box.value},
        {"serializers": {Box: lambda box: ("!box", box.value)}},
        {"represent": lambda value: None, "default": lambda box: box.value},
        {"option": yamlrocks.OPT_PYYAML_COMPAT, "default": lambda box: box.value},
        {"option": yamlrocks.OPT_YAML_1_1, "default": lambda box: box.value},
    ],
    ids=["default", "serializers", "represent", "compat", "yaml-1.1"],
)
@pytest.mark.parametrize(
    "value",
    [moved(), {"k": moved()}, [[moved()]], (moved(),), Box(moved())],
    ids=["root", "dict", "list", "tuple", "callback"],
)
def test_every_way_to_dumps_keeps_the_order(value, options):
    """The order survives nesting, callbacks and the option sets with a path of their own."""
    written = yamlrocks.dumps(value, **options).decode()

    assert written.index("c: 3") < written.index("b: 2") < written.index("a: 1")


def test_to_json_writes_the_order_of_the_mapping():
    """to_json follows move_to_end, as json.dumps does."""
    value = {"k": moved()}

    assert yamlrocks.to_json(value) == json.dumps(value, separators=(",", ":")).encode()


def test_sort_keys_still_sorts():
    """OPT_SORT_KEYS wins over the order of the mapping."""
    written = yamlrocks.dumps(moved(), option=yamlrocks.OPT_SORT_KEYS)

    assert written == b"a: 1\nb: 2\nc: 3\n"


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        (
            "x: 1\n",
            lambda doc: doc.__setitem__("x", moved()),
            "x:\n  c: 3\n  b: 2\n  a: 1\n",
        ),
        (
            "x:\n- 1\n",
            lambda doc: doc["x"].append({"k": moved()}),
            "x:\n- 1\n- k:\n    c: 3\n    b: 2\n    a: 1\n",
        ),
        (
            "x: 1\n",
            lambda doc: setattr(doc.node["x"], "value", moved()),
            "x:\n  c: 3\n  b: 2\n  a: 1\n",
        ),
    ],
    ids=["assign", "append-nested", "node-value"],
)
def test_a_document_takes_the_order_of_the_mapping(source, edit, expected):
    """A value put in a round-trip document is written in the order it has."""
    document = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)

    edit(document)

    assert document.to_yaml().decode() == expected


@pytest.mark.parametrize("source", ["<<: !moved x\nz: 0\n", "<<: [!moved x]\nz: 0\n"])
def test_a_merge_takes_the_order_of_the_mapping(source):
    """A merge source a tag handler returns is merged in the order it has."""
    loaded = yamlrocks.loads(source, tags={"!moved": lambda _: moved()})

    assert [key for key in loaded if key != "z"] == ["c", "b", "a"]


def test_keys_that_hash_by_a_python_method_keep_the_order():
    """Keys such as enum members, which Python code hashes, are written in order."""
    color = enum.Enum("color", {"RED": "red", "BLUE": "blue"})
    mapping = OrderedDict({color.RED: 1, color.BLUE: 2})
    mapping.move_to_end(color.RED)

    assert yamlrocks.dumps(mapping) == b"blue: 2\nred: 1\n"


def test_an_error_while_a_key_hashes_is_raised():
    """What the `__hash__` of a key raises during the walk comes out as it is."""

    class Key:
        broken = False

        def __hash__(self):
            if Key.broken:
                raise RuntimeError("no hash today")
            return 1

    mapping = OrderedDict({Key(): 1})
    Key.broken = True

    with pytest.raises(RuntimeError, match="no hash today"):
        yamlrocks.dumps(mapping)


def test_an_error_a_key_raises_once_is_raised():
    """A single RuntimeError of a `__hash__` is not taken for a change by another thread."""

    class Key(str):
        errors = []  # noqa: RUF012

        def __hash__(self):
            if Key.errors:
                raise Key.errors.pop()
            return str.__hash__(self)

    mapping = OrderedDict({Key("a"): 1})
    Key.errors.append(RuntimeError("just this once"))

    with pytest.raises(RuntimeError, match="just this once"):
        yamlrocks.dumps(mapping)


def test_a_key_that_changes_values_while_it_hashes_mixes_no_states():
    """The values are those of one moment, also when a `__hash__` changes them."""

    class Key(str):
        mapping = None

        def __hash__(self):
            if Key.mapping is not None:
                mapping, Key.mapping = Key.mapping, None
                mapping["a"] = 10
                mapping["b"] = 20
            return str.__hash__(self)

    mapping = OrderedDict([("a", 1), (Key("b"), 2), ("c", 3)])
    mapping.move_to_end("c", last=False)
    Key.mapping = mapping

    assert yamlrocks.dumps(mapping) == b"c: 3\na: 1\nb: 2\n"
    assert dict(mapping) == {"a": 10, "b": 20, "c": 3}


def test_a_callback_that_empties_the_mapping_changes_nothing():
    """The entries are taken before any is converted, so a callback cannot pull them away."""
    mapping = moved()
    mapping["d"] = Box(4)
    mapping.move_to_end("d", last=False)

    def default(box):
        mapping.clear()
        return box.value

    assert yamlrocks.dumps(mapping, default=default) == b"d: 4\nc: 3\nb: 2\na: 1\n"


def test_an_entry_the_order_misses_is_still_written():
    """An entry set past the OrderedDict, which its order does not know, is not lost."""
    mapping = OrderedDict(a=1)
    dict.__setitem__(mapping, "b", 2)

    assert yamlrocks.dumps(mapping) == b"a: 1\nb: 2\n"


@pytest.mark.parametrize("left", [{}, {"b": 2}], ids=["empty", "one-left"])
@pytest.mark.parametrize(
    "write",
    [
        yamlrocks.dumps,
        yamlrocks.to_json,
        lambda value: yamlrocks.dumps(value, represent=lambda _: None),
    ],
    ids=["dumps", "to_json", "represent"],
)
def test_an_entry_removed_past_the_mapping_raises(write, left):
    """A key its order still has and the dict has not raises, as `items()` does."""
    mapping = OrderedDict(a=1, **left)
    dict.__delitem__(mapping, "a")

    with pytest.raises(KeyError, match="a"):
        write(mapping)


def test_a_self_reference_is_refused():
    """A mapping that holds itself still raises the nesting error."""
    mapping = moved()
    mapping["self"] = mapping

    with pytest.raises(yamlrocks.YAMLRocksEncodeError, match="too deeply nested"):
        yamlrocks.dumps(mapping)
