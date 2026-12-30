"""The spaces and tabs between a block mapping key and its `:` stay on a rebuild."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP


@pytest.mark.parametrize(
    "line_break", [b"\n", b"\r\n", b"\r"], ids=["lf", "crlf", "cr"]
)
@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"a : 1\n", id="one-space"),
        pytest.param(b"name    : x\nlong_key: y\nk       : z\n", id="aligned"),
        pytest.param(b"a\t: 1\n", id="tab"),
        pytest.param(b"'a' : 1\n\"b\"  : 2\n", id="quoted-keys"),
        pytest.param(b"'a'\t: 1\n\"b\" \t: 2\n", id="tab-behind-quoted-keys"),
        pytest.param(b"a b  : 1\n", id="key-with-a-space"),
        pytest.param(b"a :   1\n", id="padding-on-both-sides"),
        pytest.param(b"a :\n  b  : 1\n  cc : 2\n", id="nested"),
        pytest.param(b"a :\n  - 1\n", id="above-a-list"),
        pytest.param(b"- a : 1\n  b  : 2\n", id="in-a-list-item"),
        pytest.param(b"&x a : 1\n!!str b  : 2\n", id="anchor-and-tag"),
        pytest.param(b"a : &y 1\nb : !t 2\n", id="value-with-properties"),
        pytest.param(b"a : |\n  t\n", id="block-scalar"),
        pytest.param(b"a   :\n", id="no-value"),
        pytest.param(b"a  : # c\n  b: 1\n", id="comment-behind-the-colon"),
        pytest.param(b"a : [1, 2]\nb : {c : 3}\n", id="flow-values"),
        pytest.param(b"[a, b] : 1\n{c: d}  : 2\n", id="collection-keys"),
        pytest.param(
            b"m:\n  --- : 1\n  ...  : 2\n", id="marker-like-keys-off-column-0"
        ),
        pytest.param(
            b"&a --- : 1\n!t ... : 2\n", id="marker-like-keys-behind-a-property"
        ),
        pytest.param(b"r: &r v\n*r  : 1\n", id="alias-key"),
        pytest.param(b"r: &r v\n*r : 1\n", id="alias-key-with-its-one-space"),
    ],
)
def test_a_rebuild_keeps_the_blanks_before_a_colon(
    source: bytes, line_break: bytes
) -> None:
    """A key written as `key : value` comes back with the same blanks in front of its colon."""
    source = source.replace(b"\n", line_break)
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda doc: doc.__setitem__("name", "new"),
            b"name    : new\nlong_key: y\nk       : z\n",
            id="set-a-value",
        ),
        pytest.param(
            lambda doc: doc.__setitem__("name", [1, 2]),
            b"name    :\n- 1\n- 2\nlong_key: y\nk       : z\n",
            id="set-a-list",
        ),
        pytest.param(
            lambda doc: doc.__delitem__("long_key"),
            b"name    : x\nk       : z\n",
            id="delete-a-key",
        ),
        pytest.param(
            lambda doc: doc.__setitem__("more", 1),
            b"name    : x\nlong_key: y\nk       : z\nmore: 1\n",
            id="add-a-key",
        ),
    ],
)
def test_an_edit_keeps_the_blanks_before_a_colon(
    edit: Callable[[Any], None], expected: bytes
) -> None:
    """The keys that stay keep their blanks, and a new key gets none."""
    doc = yamlrocks.loads(b"name    : x\nlong_key: y\nk       : z\n", option=RT)

    edit(doc)

    assert reemit.emit_both_ways(doc) == expected
    assert yamlrocks.loads(expected) == doc.to_dict()


def test_a_key_with_a_mark_keeps_its_colon_on_its_own_line() -> None:
    """An explicit key has no blanks to record: its `:` opens a line of its own."""
    source = b"? a\n: 1\n"
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize("key", [b"---", b"..."])
@pytest.mark.parametrize("blanks", [b" ", b"  ", b"\t"])
def test_a_key_that_reads_as_a_document_marker_loses_its_blanks(
    key: bytes, blanks: bytes
) -> None:
    """A bare `---` or `...` key at the start of a line keeps its `:` right behind it."""
    doc = yamlrocks.loads(b"&a " + key + blanks + b": value\nb: 1\n", option=RT)
    doc.anchors["a"][0].anchor = None

    output = reemit.emit_both_ways(doc)

    assert output == key + b": value\nb: 1\n"
    assert yamlrocks.loads(output) == {key.decode(): "value", "b": 1}


def test_a_key_that_gets_quotes_keeps_a_tab_before_its_colon() -> None:
    """A key a rebuild has to quote still reads as a key with a tab behind it."""
    doc = yamlrocks.loads(b" \xef\xbb\xbf\t:", option=RT)

    output = reemit.emit_from_tree(doc)

    assert output == b' "\xef\xbb\xbf"\t:'
    assert yamlrocks.loads(output) == {"\ufeff": None}
