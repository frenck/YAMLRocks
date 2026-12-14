"""Blank lines around an edited or deleted entry of a round-trip document.

Replacing a value changes that value's text and nothing else: the blank lines
the author put above the entry stay where they were, whatever the old and the
new value are. Deleting the first entry hands its spacing to the entry that
moves up, so the container does not suddenly open with a blank line.
"""

from __future__ import annotations

from typing import Any

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

SEQUENCE = b"- 1\n\n- 2\n\n- 3\n"


def edited(source: bytes, path: list[str | int], value: Any) -> bytes:
    """Load `source`, set the entry at `path` through views, and re-emit it."""
    doc = yamlrocks.loads(source, option=RT)
    container = doc
    for key in path[:-1]:
        container = container[key]
    container[path[-1]] = value
    return doc.to_yaml()


def assert_reloads(output: bytes, path: list[str | int], value: Any) -> None:
    """Check the edited output reloads, holding the new value at `path`."""
    data = yamlrocks.loads(output)
    for key in path:
        data = data[key]
    assert data == value


@pytest.mark.parametrize(
    ("source", "path", "value", "expected"),
    [
        # A sequence item, at the first, a middle and the last index.
        pytest.param(SEQUENCE, [0], 9, b"- 9\n\n- 2\n\n- 3\n", id="first-item"),
        pytest.param(SEQUENCE, [1], 9, b"- 1\n\n- 9\n\n- 3\n", id="middle-item"),
        pytest.param(SEQUENCE, [2], 9, b"- 1\n\n- 2\n\n- 9\n", id="last-item"),
        # Old and new value of every shape.
        pytest.param(
            b"- 1\n\n- 2\n",
            [1],
            {"k": 1},
            b"- 1\n\n- k: 1\n",
            id="scalar-by-mapping",
        ),
        pytest.param(
            b"- 1\n\n- 2\n",
            [1],
            [7, 8],
            b"- 1\n\n-\n  - 7\n  - 8\n",
            id="scalar-by-sequence",
        ),
        pytest.param(
            b"- 1\n\n- a: 1\n  b: 2\n",
            [1],
            5,
            b"- 1\n\n- 5\n",
            id="mapping-by-scalar",
        ),
        pytest.param(
            b"- 1\n\n- a: 1\n",
            [1],
            {"z": 2},
            b"- 1\n\n- z: 2\n",
            id="mapping-by-mapping",
        ),
        pytest.param(
            b"- 1\n\n- - 1\n  - 2\n",
            [1],
            3,
            b"- 1\n\n- 3\n",
            id="sequence-by-scalar",
        ),
        pytest.param(
            b"- 1\n\n- - 1\n  - 2\n",
            [1],
            [3],
            b"- 1\n\n-\n  - 3\n",
            id="sequence-by-sequence",
        ),
        pytest.param(
            b"- 1\n\n- |\n  text\n",
            [1],
            3,
            b"- 1\n\n- 3\n",
            id="block-scalar-by-scalar",
        ),
        # Several blank lines, and blank lines next to comments.
        pytest.param(
            b"- 1\n\n\n- 2\n", [1], 3, b"- 1\n\n\n- 3\n", id="two-blank-lines"
        ),
        pytest.param(
            b"- 1\n\n# note\n- 2\n",
            [1],
            3,
            b"- 1\n\n# note\n- 3\n",
            id="blank-line-then-comment",
        ),
        pytest.param(
            b"- 1\n\n- 2  # note\n",
            [1],
            3,
            b"- 1\n\n- 3  # note\n",
            id="inline-comment",
        ),
        pytest.param(
            b"- 1\n\n- # note\n  2\n",
            [1],
            3,
            b"- 1\n\n- # note\n  3\n",
            id="comment-on-the-dash",
        ),
        # A mapping value: the blank line above a pair sits on its key.
        pytest.param(
            b"a: 1\n\nb: 2\n", ["b"], 3, b"a: 1\n\nb: 3\n", id="mapping-value"
        ),
        pytest.param(
            b"a: 1\n\nb: 2\n",
            ["b"],
            {"x": 1},
            b"a: 1\n\nb:\n  x: 1\n",
            id="mapping-value-by-mapping",
        ),
        pytest.param(
            b"a: 1\n\nb:\n  x: 1\n",
            ["b"],
            3,
            b"a: 1\n\nb: 3\n",
            id="mapping-value-by-scalar",
        ),
        # Nested positions, reached through views.
        pytest.param(
            b"- a:\n  - 1\n\n  - 2\n",
            [0, "a", 1],
            3,
            b"- a:\n  - 1\n\n  - 3\n",
            id="item-in-a-mapping-in-a-sequence",
        ),
        pytest.param(
            b"- x: 1\n\n  y: 2\n",
            [0, "y"],
            3,
            b"- x: 1\n\n  y: 3\n",
            id="value-in-a-mapping-in-a-sequence",
        ),
        pytest.param(
            b"a:\n  - 1\n\n  - 2\nb: 3\n",
            ["a", 1],
            9,
            b"a:\n  - 1\n\n  - 9\nb: 3\n",
            id="item-under-a-key",
        ),
    ],
)
def test_replacing_a_value_keeps_the_blank_lines_above_it(
    source: bytes, path: list[str | int], value: Any, expected: bytes
) -> None:
    """Replacing a value keeps the blank lines above its entry, and nothing else changes."""
    output = edited(source, path, value)

    assert output == expected
    assert_reloads(output, path, value)


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(b"- 1\n\n- 2\n", [1], b"- 1\n\n- 3\n", id="item"),
        pytest.param(b"a: 1\n\nb: 2\n", ["b"], b"a: 1\n\nb: 3\n", id="mapping-value"),
    ],
)
def test_replacing_through_a_node_cursor_keeps_the_blank_lines(
    source: bytes, path: list[str | int], expected: bytes
) -> None:
    """Setting a value through a node cursor keeps the blank lines above its entry."""
    doc = yamlrocks.loads(source, option=RT)
    node = doc.locate(path)
    assert node is not None
    node.value = 3

    assert reemit.emit_both_ways(doc) == expected


def test_a_copied_entry_brings_no_blank_lines_of_its_own():
    """Assigning one entry's view to another slot keeps the slot's own spacing."""
    doc = yamlrocks.loads(b"- 1\n- 2\n\n- 3\n", option=RT)
    doc[1] = doc[2]

    assert reemit.emit_both_ways(doc) == b"- 1\n- 3\n\n- 3\n"


@pytest.mark.parametrize(
    ("source", "key", "expected"),
    [
        # The first entry goes: the next one takes over its spacing.
        pytest.param(SEQUENCE, 0, b"- 2\n\n- 3\n", id="first-item"),
        pytest.param(b"a: 1\n\nb: 2\n\nc: 3\n", "a", b"b: 2\n\nc: 3\n", id="first-key"),
        # Any other entry goes with its own blank lines; the next one keeps its own.
        pytest.param(SEQUENCE, 1, b"- 1\n\n- 3\n", id="middle-item"),
        pytest.param(
            b"- 1\n\n- 2\n- 3\n", 1, b"- 1\n- 3\n", id="item-after-a-blank-line"
        ),
        pytest.param(
            b"- 1\n- 2\n\n- 3\n", 1, b"- 1\n\n- 3\n", id="item-before-a-blank-line"
        ),
        pytest.param(
            b"a: 1\n\nb: 2\n\nc: 3\n", "b", b"a: 1\n\nc: 3\n", id="middle-key"
        ),
    ],
)
def test_deleting_an_entry_leaves_sensible_spacing(
    source: bytes, key: str | int, expected: bytes
) -> None:
    """Deleting an entry never leaves a blank line opening its container."""
    doc = yamlrocks.loads(source, option=RT)
    del doc[key]

    assert doc.to_yaml() == expected


def test_deleting_the_first_item_under_a_key_keeps_the_key_spacing():
    """The item that moves up under a key takes the spacing of the item it replaces."""
    doc = yamlrocks.loads(b"a:\n  - 1\n\n  - 2\nb: 3\n", option=RT)
    del doc["a"][0]

    assert doc.to_yaml() == b"a:\n  - 2\nb: 3\n"
