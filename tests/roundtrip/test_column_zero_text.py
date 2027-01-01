"""Plain text the emitter writes at column 0, across a re-emit.

A root scalar can be written at column 0, and so can the keys of a root block
mapping. There a leading ``%`` opens a directive, and ``---`` or ``...`` followed
by white space is a document marker, so plain text that starts that way is
quoted. Anywhere else on a line it stays plain.
"""

from __future__ import annotations

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP


def commented_root(src: str) -> bytes:
    """Load ``src`` for round-trip, comment its root, and re-emit it from its tree.

    The comment alone is written into the source, which keeps the indentation
    and reads back the same.
    """
    doc = yamlrocks.loads(src, option=RT)
    doc.locate([]).comment = "note"
    assert yamlrocks.loads(doc.to_yaml()) == yamlrocks.loads(src)
    return reemit.emit_from_tree(doc)


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        pytest.param("%x\n", b'"%x"\n', id="directive-start"),
        pytest.param("%\t\n", b'"%"\t\n', id="lone-percent"),
        pytest.param("--- a\n", b'"--- a"\n', id="start-marker"),
        pytest.param("...\tx\n", b'"...\\tx"\n', id="end-marker-and-tab"),
        pytest.param("---\n b\n", b'"--- b"\n', id="marker-folded-onto-a-line"),
        pytest.param("---x\n", b"---x\n", id="no-marker-without-space"),
    ],
)
@pytest.mark.parametrize("mark", ["", "\ufeff"], ids=["first", "after-bom"])
def test_root_scalar_at_column_zero(mark: str, text: str, expected: bytes):
    """A root scalar that would open a directive or marker at column 0 is quoted."""
    src = f"{mark}!t {text}"
    doc = yamlrocks.loads(src, option=RT)

    # The tag kept the text out of column 0.
    doc.node.tag = None

    out = reemit.emit_from_tree(doc)
    assert out == mark.encode() + expected
    assert yamlrocks.loads(out) == yamlrocks.loads(src)


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        pytest.param(" %x\n", b" %x # note\n", id="directive-start"),
        pytest.param("\t%\t\n", b"\t% # note\n", id="lone-percent"),
        pytest.param(" --- a\n", b" --- a # note\n", id="start-marker"),
        pytest.param("\t...\tx\n", b"\t...\tx # note\n", id="end-marker-and-tab"),
        pytest.param(" ---\nb\n", b" --- b # note\n", id="marker-folded-onto-a-line"),
        pytest.param("\ufeff %x\n", b"\xef\xbb\xbf %x # note\n", id="after-bom"),
        pytest.param("!t %x\n", b"!t %x # note\n", id="after-a-tag"),
        pytest.param("&a ... x\n", b"&a ... x # note\n", id="after-an-anchor"),
    ],
)
def test_root_scalar_past_column_zero(src: str, expected: bytes):
    """One that stands further in keeps the blanks in front of it, and stays plain."""
    out = commented_root(src)
    assert out == expected
    assert yamlrocks.loads(out) == yamlrocks.loads(src)


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        pytest.param(" %x: 1\n %y: 2\n", b'"%x": 2\n"%y": 2\n', id="directive-start"),
        pytest.param(" ... a: 1\n b: 2\n", b'"... a": 2\nb: 2\n', id="end-marker"),
        pytest.param(
            " ---: 1\n b: 2\n", b"---: 2\nb: 2\n", id="bare-marker-before-colon"
        ),
    ],
)
def test_root_mapping_key_at_column_zero(src: str, expected: bytes):
    """A root mapping key that would open a directive or marker is quoted."""
    # The text of a value on its own starts in column 0, whatever its column was.
    nested = yamlrocks.loads("k:\n" + src, option=RT)
    first_key = next(iter(nested["k"].to_dict()))
    nested["k"][first_key] = 2
    out = nested["k"].to_yaml()
    assert out == expected
    assert yamlrocks.loads(out) == {**yamlrocks.loads(src), first_key: 2}

    # A document keeps its root where it was, and so its keys as they were.
    doc = yamlrocks.loads(src, option=RT)
    doc[first_key] = 2
    assert reemit.emit_both_ways(doc) == src.replace("1", "2").encode()


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        pytest.param("a: 1\n--- %x\n", b"a: 1\n--- %x\n", id="on-the-marker-line"),
        pytest.param(
            "a: 1\n--- ... x\n",
            b"a: 1\n--- ... x\n",
            id="end-marker-on-the-marker-line",
        ),
        pytest.param("a: 1\n---\n ... x\n", b"a: 1\n---\n ... x\n", id="end-marker"),
        pytest.param("a: 1\n---\n %x\n", b"a: 1\n---\n %x\n", id="below-the-marker"),
    ],
)
def test_root_scalar_of_a_later_document(src: str, expected: bytes):
    """A root scalar that is not in column 0 stays plain, below a ``---`` and on its line."""
    doc = yamlrocks.loads("z: 0\n---\n" + src, option=RT)
    # Deleting a document rebuilds the stream from the tree; an edit would
    # leave the document holding the scalar as it was written.
    del doc[0]
    out = doc.to_yaml()
    assert out == b"---\n" + expected
    assert yamlrocks.loads_all(out) == yamlrocks.loads_all(src)


def test_value_keeps_its_plain_style():
    """Text that is only unsafe at column 0 stays plain as a mapping value."""
    doc = yamlrocks.loads("a: 1\nb: %x\nc: --- y\n", option=RT)
    doc["a"] = 2
    assert reemit.emit_both_ways(doc) == b"a: 2\nb: %x\nc: --- y\n"


def test_multiline_root_scalar_keeps_its_lines():
    """A multi-line root scalar whose lines are safe at column 0 keeps them."""
    doc = yamlrocks.loads("a\n%b\n---\nk: 1\n", option=RT)
    doc[1] = {"k": 2}
    out = doc.to_yaml()
    assert out == b"a\n%b\n---\nk: 2\n"
    assert yamlrocks.loads_all(out) == ["a %b", {"k": 2}]
