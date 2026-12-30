"""Assigning a parsed node: every kind of source, in every kind of place."""

import copy
import itertools
import random
import re

import pytest
import yaml

import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

# What `src` holds. Every comment is different, so one that is lost or written
# twice shows.
SOURCES = {
    "plain": "src: text # behind\n",
    "number": "src: 0x1F\n",
    "quoted": "src: 'it''s' # behind\n",
    "null": "src:\n",
    "null with comment": "src: # behind\n",
    "tagged": "src: !!str 12\n",
    "multi-line plain": "src: one\n  two\n  three\n",
    "multi-line quoted": 'src: "one\n  two\\\n  three"\n',
    "literal": "src: | # behind\n  one\n    two\n\n  three\n",
    "folded keep": "src: >+\n    one\n    two\n\n",
    "indented literal": "src: |2-\n     one\n    two\n",
    "empty list": "src: [] # behind\n",
    "empty mapping": "src: {}\n",
    "flow list": "src: [a, 'b', [0x1F, {c: d}]] # behind\n",
    "flow over lines": "src: [\n    a, # first\n    # second\n    b,\n  ]\n",
    "flow over lines without comments": (
        "src: [\n    a,\n\n    {b: 1,\n     c: [2,\n      3]},\n  ]\n"
    ),
    "flow below its key": "src:\n   [a,\n    b\n   ]\n",
    "flow mapping": 'src: {a: 1, "b": [x, y]}\n',
    "block list": "src: # behind\n  # head\n  - a # first\n  # second\n  - 'b'\n  # foot\n",
    "indentless list": "src:\n- a\n- b: 1\n  c: 2\n- - x\n  - y\n",
    "block mapping": "src:\n  # head\n  a: 1 # first\n\n  # second\n  b: 0x11\n  # foot\n",
    "wide indent": "src:\n    a:\n        -   x: 1\n            y: 2\n        -   z\n    b:   3\n",
    "deep": "src:\n  - a:\n      - b:\n          c: |\n            text\n          d: [1]\n      # foot\n",
    "inner anchor": "src:\n  a: &in [1, 2]\n  b: *in\n  c:\n    - *in\n",
    "whole anchor": "src: &whole\n  a: 1 # first\n  b: 2\n",
    "merge": "src:\n  <<: {a: 1}\n  b: 2\n",
    "alias": "src: *base # behind\n",
    "holds alias": "src:\n  # head\n  - *base\n  - x: *base\n",
    "alias to mapping": "src: *map\n",
    "merged alias": "src:\n  <<: *map\n  own: 1\n",
}
BEFORE = "# header\n\nbase: &base 'b'\nmap: &map\n  # in map\n  m: 1\n"
AFTER = "last: 1 # last\n"


def new_key(data, value):
    """Give `value` a new key at the end."""
    data["new"] = value


def existing_scalar(data, value):
    """Put `value` over a scalar."""
    data["scalar"] = value


def existing_block(data, value):
    """Put `value` over a block collection."""
    data["block"] = value


def existing_flow(data, value):
    """Put `value` over a flow collection."""
    data["flow"] = value


def nested_key(data, value):
    """Give `value` a new key in a nested block mapping."""
    data["block"]["new"] = value


def nested_existing(data, value):
    """Put `value` over the first entry of a nested block mapping."""
    data["block"]["one"] = value


def append(data, value):
    """Append `value` to a block sequence."""
    data["block"]["list"].append(value)


def insert(data, value):
    """Insert `value` at the start of a block sequence."""
    data["block"]["list"].insert(0, value)


def item(data, value):
    """Put `value` over an item of a block sequence."""
    data["block"]["list"][1] = value


def flow_key(data, value):
    """Give `value` a new key in a flow mapping."""
    data["flow"]["new"] = value


def flow_item(data, value):
    """Append `value` to a flow sequence in a flow mapping."""
    data["flow"]["list"].append(value)


def wrapped(data, value):
    """Give a list and a dict that hold `value` twice a new key."""
    data["new"] = [{"then": value}, value]


PLACES = [
    new_key,
    existing_scalar,
    existing_block,
    existing_flow,
    nested_key,
    nested_existing,
    append,
    insert,
    item,
    flow_key,
    flow_item,
    wrapped,
]
IN_FLOW = (flow_key, flow_item)
TARGET = (
    "scalar: 1 # scalar\n"
    "block: # block\n{i}# inside\n{i}one: 1\n{i}list: # list\n{i}{d}- 1\n{i}{d}- 2 # two\n{i}{d}- 3\n"
    "flow: {{k: 1, list: [1, 2]}}\n"
)
INDENTS = {"two": ("  ", "  "), "indentless": ("  ", ""), "four": ("    ", "    ")}


def read(text):
    """The data of `text`, loaded anew."""
    return yamlrocks.loads(text)


def comments(text):
    """The comments of `text`."""
    return sorted(re.findall(r"# [a-z ]+$", text, re.MULTILINE))


def expect(data, place, value):
    """What the plain `data` holds once `value` is assigned at `place`."""
    expected = copy.deepcopy(data)
    place(expected, copy.deepcopy(value))
    return expected


def target(indent):
    """The target part of a document, indented as `indent` says."""
    inner, dash = INDENTS[indent]
    return TARGET.format(i=inner, d=dash)


def assert_reads_as(doc, expected):
    """The document and its output hold `expected`, and the output loads and writes the same."""
    text = doc.to_yaml().decode()
    assert doc.to_dict() == expected, text
    assert read(text) == expected, text
    assert yaml.safe_load(text) == expected, text
    assert yamlrocks.loads(text, option=RT).to_yaml().decode() == text


def source_node(doc, how):
    """The parsed node under `src`, as a cursor, or as a view where it is a collection."""
    if how == "view" and isinstance(doc["src"], (yamlrocks.YAMLRocksDocumentView,)):
        return doc["src"]
    return doc.node["src"]


@pytest.mark.parametrize("indent", INDENTS)
@pytest.mark.parametrize("place", PLACES, ids=lambda place: place.__name__)
@pytest.mark.parametrize("source", SOURCES)
def test_a_copy_reads_as_its_original_in_the_same_document(source, place, indent):
    """A copy within one document holds the data of its original and changes nothing else."""
    text = BEFORE + target(indent) + SOURCES[source] + AFTER
    for how in ("view", "cursor"):
        doc = yamlrocks.loads(text, option=RT)
        data = read(text)
        place(doc, source_node(doc, how))

        assert_reads_as(doc, expect(data, place, data["src"]))
        # An edit inside a flow collection can lay out other ones anew.
        if source != "flow over lines" or place not in IN_FLOW:
            assert SOURCES[source] in doc.to_yaml().decode()


@pytest.mark.parametrize("ending", ["\n", "\r\n"], ids=["lf", "crlf"])
@pytest.mark.parametrize("place", PLACES, ids=lambda place: place.__name__)
@pytest.mark.parametrize("source", SOURCES)
def test_a_copy_reads_as_its_original_in_another_document(source, place, ending):
    """A copy into another document holds the data of its original, in the line endings there."""
    origin = yamlrocks.loads(BEFORE + SOURCES[source] + AFTER, option=RT)
    before = origin.to_yaml()
    data = read(target("two"))
    doc = yamlrocks.loads(target("two").replace("\n", ending), option=RT)
    place(doc, origin.node["src"])

    assert_reads_as(doc, expect(data, place, read(before)["src"]))
    assert origin.to_yaml() == before
    if ending == "\n":
        assert b"\r" not in doc.to_yaml()
    else:
        assert doc.to_yaml().count(b"\n") == doc.to_yaml().count(b"\r\n")


@pytest.mark.parametrize("indent", INDENTS)
@pytest.mark.parametrize("source", SOURCES)
def test_a_copy_and_a_delete_is_a_move(source, indent):
    """A copy to a new key and a `del` of the original keep every comment, once each."""
    text = BEFORE + target(indent) + "# above\n" + SOURCES[source] + AFTER
    for how in ("view", "cursor"):
        doc = yamlrocks.loads(text, option=RT)
        data = read(text)
        doc["new"] = source_node(doc, how)
        del doc["src"]

        data["new"] = data.pop("src")
        assert_reads_as(doc, data)
        assert comments(doc.to_yaml().decode()) == comments(text)


@pytest.mark.parametrize("place", [new_key, nested_key, append, insert])
@pytest.mark.parametrize("source", SOURCES)
def test_deleting_a_copy_restores_the_document(source, place):
    """Deleting a copy gives the text from before it was made."""
    text = BEFORE + target("two") + SOURCES[source] + AFTER
    doc = yamlrocks.loads(text, option=RT)
    place(doc, doc.node["src"])
    if place is new_key:
        del doc["new"]
    elif place is nested_key:
        del doc["block"]["new"]
    else:
        del doc["block"]["list"][-1 if place is append else 0]

    assert doc.to_yaml().decode() == text


def at(value, path):
    """What `value` holds at `path`."""
    for key in path:
        value = value[key]
    return value


def is_written(doc, path):
    """Whether `path` leads to a node written there, not one a merge key or an alias brings in."""
    try:
        at(doc.node, path)
    except (KeyError, IndexError, TypeError):
        return False
    return True


def is_own(doc, path):
    """Whether an edit at `path` changes that place alone: no anchor or alias is on the way."""
    if not is_written(doc, path):
        return False
    nodes = [at(doc.node, path[:length]) for length in range(1, len(path) + 1)]
    return not any(node.anchor or node.is_alias for node in nodes)


@pytest.mark.parametrize("seed", range(150))
def test_random_copies_and_edits_match_plain_data(seed):
    """A run of copies, deletes and edits gives what the same run gives on plain data."""
    rng = random.Random(seed)
    names = rng.sample(sorted(SOURCES), 3)
    indent = rng.choice(sorted(INDENTS))
    text = BEFORE + target(indent)
    text += "".join(
        SOURCES[name]
        .replace("src:", f"src{number}:", 1)
        .replace("&", f"&n{number}")
        # An anchor inside a source is its own, `base` and `map` are shared.
        .replace("*in", f"*n{number}in")
        for number, name in enumerate(names)
    )
    text += AFTER
    doc = yamlrocks.loads(text, option=RT)
    data = read(text)

    def entries(value, path=()):
        """Every path in `value` that can be assigned at or copied from."""
        pairs = value.items() if isinstance(value, dict) else enumerate(value)
        for key, child in pairs:
            yield (*path, key)
            if isinstance(child, (dict, list)):
                yield from entries(child, (*path, key))

    for step in range(6):
        paths = [path for path in entries(data) if path[0] not in ("base", "map")]
        origin, here = rng.choice(paths), rng.choice(paths)
        if not is_written(doc, origin) or not is_own(doc, here):
            continue

        node = at(doc.node, origin)
        holder = at(doc, here[:-1])
        value = copy.deepcopy(at(data, origin))
        plain_holder = at(data, here[:-1])
        action = rng.choice(["assign", "add", "delete", "node"])
        before = doc.to_yaml()
        try:
            if action == "assign":
                holder[here[-1]] = node
            elif action == "node":
                at(doc.node, here).value = node
            elif action == "add" and isinstance(plain_holder, dict):
                holder[f"added{step}"] = node
            elif action == "add":
                holder.append(node)
            else:
                del holder[here[-1]]
        except ValueError as refusal:
            # An anchor that is still used, or a value a merge key brings in.
            assert "anchor" in str(refusal) or "merge key" in str(refusal)
            assert doc.to_yaml() == before
            continue

        if action == "delete" and isinstance(plain_holder, dict) and here[-1] in holder:
            # The value the merge key brings in shows again.
            plain_holder[here[-1]] = copy.deepcopy(data["map"][here[-1]])
        elif action in ("assign", "node"):
            plain_holder[here[-1]] = value
        elif action == "add" and isinstance(plain_holder, dict):
            plain_holder[f"added{step}"] = value
        elif action == "add":
            plain_holder.append(value)
        else:
            del plain_holder[here[-1]]
        assert_reads_as(doc, data)


def test_the_matrix_covers_every_pair():
    """Sources and places are all different, so no case hides another."""
    assert len(set(SOURCES.values())) == len(SOURCES)
    assert len(list(itertools.product(SOURCES, PLACES, INDENTS))) > 900
