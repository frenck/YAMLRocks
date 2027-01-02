"""A text over several lines keeps them in a flow collection on a rebuild."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"{m\n  n: v, b: 1}\n", id="plain-key"),
        pytest.param(b'{"m\n  n": v, b: 1}\n', id="double-quoted-key"),
        pytest.param(b"{'m\n  n' : v, b: 1}\n", id="single-quoted-key"),
        pytest.param(b"{m\n  n, b: 1}\n", id="key-alone"),
        pytest.param(b'{"m\n  n", b: 1}\n', id="quoted-key-alone"),
        pytest.param(b"{m\n  n: , b: 1}\n", id="key-with-an-empty-value"),
        pytest.param(b"{m\n  n\n  : v}\n", id="colon-on-a-line-of-its-own"),
        pytest.param(b'{"m\n  n":v}\n', id="value-right-behind-the-colon"),
        pytest.param(b"{&x 'm\n  n': v}\n", id="key-with-an-anchor"),
        pytest.param(b"{&x m\n  n: v, b: *x}\n", id="plain-key-with-an-anchor"),
        pytest.param(b"{!t m\n  n: v}\n", id="plain-key-with-a-tag"),
        pytest.param(b"{a: 1, &x !t m\n  n\n  : v}\n", id="plain-key-with-both"),
        pytest.param(b"{m\n  n: !!str o\n  p}\n", id="key-and-value"),
        pytest.param(b"[m\n  n, 'o\n  p']\n", id="items"),
        pytest.param(b"[a: m\n  n]\n", id="value-of-a-pair"),
        pytest.param(b"[\n? m\n n : v\n]\n", id="explicit-key-of-a-pair"),
        pytest.param(b"{? m\n  n : v, ? o\n  p}\n", id="explicit-keys"),
        pytest.param(b"{? [m\n  n] : v}\n", id="in-an-explicit-key"),
        pytest.param(b"{a: {m\n  n: [{o\n  p: 1}]}}\n", id="nested"),
        pytest.param(b"{\n  m\n    n: v,\n  b: 1,\n}\n", id="one-entry-per-line"),
    ],
)
def test_a_text_keeps_its_lines_in_a_flow_collection(source: bytes) -> None:
    """A text comes back on its lines wherever a flow collection can hold it."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "text",
    [
        pytest.param("m\n\n  n", id="blank-line"),
        pytest.param("m  \n   \n  n", id="blanks-at-the-line-ends"),
        pytest.param("m\n  n\n     o\n   p", id="lines-in-different-columns"),
        pytest.param("m\n \tn", id="tab-behind-the-indentation"),
        pytest.param('"m\\\n  \\  n\\t"', id="escaped-line-break"),
        pytest.param('"\n  m \\u00C4\n  "', id="breaks-next-to-the-quotes"),
        pytest.param("'it''s\n\n  n'", id="single-quoted-with-a-quote"),
        pytest.param('"m\n  # n, o: [ }"', id="indicators-in-quotes"),
        pytest.param("m\n  - n#o:p", id="indicators-in-a-plain-text"),
        pytest.param("m\n  --- n", id="indented-document-marker"),
        pytest.param("'m\n  ...'", id="indented-document-end"),
    ],
)
@pytest.mark.parametrize("line_break", ["\n", "\r\n", "\r"], ids=["lf", "crlf", "cr"])
def test_the_lines_of_a_text_come_back_as_written(text: str, line_break: str) -> None:
    """The blanks, escapes and line breaks inside a text are kept as well."""
    source = f"k: {{{text}: {text}}}\nz: 1\n".replace("\n", line_break).encode()
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"{ m\n% : 20 }\n", id="percent-sign"),
        pytest.param(b"{m\n%n: 1}\n---\n2\n", id="percent-sign-above-a-document"),
        pytest.param(b"[m\n---]\n", id="dashes-that-are-no-marker"),
        pytest.param(b"{m\n\tn: 1}\n", id="tab"),
        pytest.param(b"{'m\nn': 1}\n", id="text"),
    ],
)
def test_a_line_in_the_first_column_stays_there(source: bytes) -> None:
    """A line of a text at the root may start in the first column."""
    docs = yamlrocks.loads_all(source)
    doc = yamlrocks.loads(source, option=RT)

    output = reemit.emit_from_tree(doc)
    assert output == source
    assert yamlrocks.loads_all(output) == docs


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b'["m\n  n": v]\n', b'["m n": v]\n', id="pair-without-braces"),
        pytest.param(b"{[m\n  n]: v}\n", b"{[m n]: v}\n", id="list-as-key"),
        pytest.param(b"{{m\n  n: 1}: v}\n", b"{{m n: 1}: v}\n", id="mapping-as-key"),
    ],
)
def test_a_key_that_takes_one_line_is_joined(source: bytes, expected: bytes) -> None:
    """A key goes on one line where it would not be read over more than one."""
    doc = yamlrocks.loads(source, option=RT)

    output = reemit.emit_from_tree(doc)
    assert output == expected
    assert yamlrocks.loads(output) == yamlrocks.loads(source)


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"{m\n  n # c\n  : v}\n",
            b"{\n    # c\n    m\n  n: v\n  }\n",
            id="plain-key",
        ),
        pytest.param(
            b"{&x m\n  n # c\n  : v}\n",
            b"{\n    # c\n    &x m\n  n: v\n  }\n",
            id="plain-key-with-an-anchor",
        ),
    ],
)
def test_a_key_with_a_comment_behind_it_keeps_its_lines(
    source: bytes, expected: bytes
) -> None:
    """A key keeps its lines when its comment moves above it, with an anchor too."""
    doc = yamlrocks.loads(source, option=RT)

    output = reemit.emit_from_tree(doc)
    assert output == expected
    assert yamlrocks.loads(output) == yamlrocks.loads(source)
    assert reemit.emit_from_tree(yamlrocks.loads(output, option=RT)) == output


def test_a_commented_collection_keeps_the_lines_of_a_text() -> None:
    """A comment in the collection goes on a line of its own, not into the text."""
    source = b"k: {\n    m\n      n: o\n      p, # c\n    b: 1\n  }\n"
    doc = yamlrocks.loads(source, option=RT)

    output = reemit.emit_from_tree(doc)
    assert output == source
    assert yamlrocks.loads(output) == {"k": {"m n": "o p", "b": 1}}


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda doc: doc["k"].__setitem__("b", 2),
            b"k: {m\n   n: v, b: 2}\n",
            id="set-a-neighbour",
        ),
        pytest.param(
            lambda doc: doc["k"].__setitem__("c", 2),
            b"k: {m\n   n: v, b: 1, c: 2}\n",
            id="add-a-neighbour",
        ),
        pytest.param(
            lambda doc: doc["k"].__delitem__("b"),
            b"k: {m\n   n: v}\n",
            id="delete-a-neighbour",
        ),
        pytest.param(
            lambda doc: doc["k"].__setitem__("m n", "w"),
            b"k: {m\n   n: w, b: 1}\n",
            id="set-its-value",
        ),
        pytest.param(
            lambda doc: doc["k"].__delitem__("m n"),
            b"k: {b: 1}\n",
            id="delete-it",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["k"], "style", "block"),
            b"k:\n  m n: v\n  b: 1\n",
            id="as-a-block-mapping",
        ),
    ],
)
def test_an_edit_keeps_the_lines_of_a_key(
    edit: Callable[[Any], object], expected: bytes
) -> None:
    """Edits around a key over lines leave them, where a key can have them."""
    doc = yamlrocks.loads(b"k: {m\n   n: v, b: 1}\n", option=RT)
    edit(doc)

    assert reemit.emit_both_ways(doc) == expected
    assert yamlrocks.loads(expected) == doc.to_dict()


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda doc: setattr(doc.node[0], "value", "x y"),
            b"[x y, b]\n",
            id="new-text",
        ),
        pytest.param(
            lambda doc: setattr(doc.node[0], "style", "double"),
            b'["m n", b]\n',
            id="new-style",
        ),
        pytest.param(
            lambda doc: doc.insert(0, "a"), b"[a, m\n  n, b]\n", id="insert-above"
        ),
        pytest.param(lambda doc: doc.pop(), b"[m\n  n]\n", id="delete-the-next"),
    ],
)
def test_an_edit_of_a_list_keeps_the_lines_of_an_unchanged_text(
    edit: Callable[[Any], object], expected: bytes
) -> None:
    """Only a text that was changed itself goes on one line."""
    doc = yamlrocks.loads(b"[m\n  n, b]\n", option=RT)
    edit(doc)

    assert reemit.emit_both_ways(doc) == expected
    assert yamlrocks.loads(expected) == doc.to_dict()


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(
            b"a: {m\n   n: o\n  p}\n",
            ("a",),
            b"z:\n  q:\n    r: {m\n       n: o\n      p}\n",
            id="further-in",
        ),
        pytest.param(
            b"a:\n  b:\n    c: {m\n       n: 'o\n\n      p'}\n",
            ("a", "b", "c"),
            b"z:\n  q:\n    r: {m\n       n: 'o\n\n      p'}\n",
            id="at-the-same-depth",
        ),
        pytest.param(
            b"a:\n  b:\n    c:\n      d: {m\n         n: 1}\n",
            ("a", "b", "c", "d"),
            b"z:\n  q:\n    r: {m\n       n: 1}\n",
            id="further-out",
        ),
    ],
)
def test_the_lines_of_a_text_move_with_a_copy(
    source: bytes, path: tuple[str, ...], expected: bytes
) -> None:
    """In a copied flow collection the lines keep their distance to its entry."""
    doc = yamlrocks.loads(source + b"z:\n  q:\n    r: 1\n", option=RT)
    node = doc.node
    for key in path:
        node = node[key]
    doc["z"]["q"]["r"] = node

    output = reemit.emit_both_ways(doc)
    assert output == source + expected
    assert yamlrocks.loads(output) == doc.to_dict()


def test_a_line_does_not_move_out_onto_a_document_marker() -> None:
    """A `---` further in is text, and would end the document in column 0."""
    doc = yamlrocks.loads(b"k: {m\n ---\n n: 1}\n", option=RT)
    doc.node.value = doc.node["k"]

    output = reemit.emit_both_ways(doc)
    assert output == b"{m\n ---\n n: 1}\n"
    assert yamlrocks.loads(output) == {"m --- n": 1}


@pytest.mark.parametrize(
    ("write", "expected"),
    [
        pytest.param(
            lambda doc, node: doc.__setitem__("z", node),
            b"z: m\n   n\n",
            id="block-value",
        ),
        pytest.param(
            lambda doc, node: doc["y"].append(node),
            b"y: [1, m n]\n",
            id="flow-item",
        ),
    ],
)
def test_a_copied_text_reads_the_same(
    write: Callable[[Any, Any], object], expected: bytes
) -> None:
    """A text copied on its own keeps its lines in a block collection only."""
    doc = yamlrocks.loads(b"a: {k: m\n   n}\ny: [1]\n", option=RT)
    write(doc, doc.node["a"]["k"])

    output = reemit.emit_both_ways(doc)
    assert expected in output
    assert yamlrocks.loads(output) == doc.to_dict()


def test_an_alias_written_out_keeps_the_lines() -> None:
    """The definition an alias is replaced with has its text on the same lines."""
    doc = yamlrocks.loads(b"a: &x {m\n   n: 1}\nb: *x\n", option=RT)
    doc.node["b"].detach()

    output = reemit.emit_both_ways(doc)
    assert output == b"a: &x {m\n   n: 1}\nb: {m\n   n: 1}\n"
    assert yamlrocks.loads(output) == {"a": {"m n": 1}, "b": {"m n": 1}}


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"[m\n---, b\n]\n",
            lambda doc: doc.pop(),
            b"[m\n ---\n]\n",
            id="item-above-the-bracket",
        ),
        pytest.param(
            b"{m\n..., b: 2\n}\n",
            lambda doc: doc.__delitem__("b"),
            b"{m\n ...\n}\n",
            id="key-above-the-bracket",
        ),
        pytest.param(
            b"[m\n---, b]\n",
            lambda doc: setattr(doc.node, "value", doc.node[0]),
            b"m\n ---\n",
            id="item-as-the-document",
        ),
        pytest.param(
            b"[m\n---, b]\n",
            lambda doc: doc.append(1),
            b"[m\n---, b, 1]\n",
            id="comma-behind-it",
        ),
    ],
)
def test_a_last_line_of_dashes_never_becomes_a_document_marker(
    source: bytes, edit: Callable[[Any], object], expected: bytes
) -> None:
    """In the first column such a line moves in once a blank would follow it."""
    doc = yamlrocks.loads(source, option=RT)
    edit(doc)

    assert reemit.emit_both_ways(doc) == expected
    assert yamlrocks.loads(expected) == doc.to_dict()


def test_a_comment_behind_a_last_line_of_dashes_reads_back() -> None:
    """A last key of dashes is text with its comment behind it as well."""
    source = b"{m\n---, # c\n}\n"
    doc = yamlrocks.loads(source, option=RT)

    output = reemit.emit_from_tree(doc)
    assert output == b"{\n    m\n --- # c\n  }\n"
    assert yamlrocks.loads(output) == {"m ---": None}
