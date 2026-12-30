"""A double-quoted text keeps the escapes it was written with on a rebuild."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

ESCAPED = [
    pytest.param(rb'"\u00C4"', id="four-digit-code-point"),
    pytest.param(rb'"\u00e9"', id="lower-case-digits"),
    pytest.param(rb'"\U0001F553 hello"', id="eight-digit-code-point"),
    pytest.param(rb'"\x41\xe9"', id="two-digit-code-point"),
    pytest.param(rb'"a\/b"', id="slash"),
    pytest.param(rb'"a\ b"', id="space"),
    pytest.param(rb'"a\_b"', id="non-breaking-space"),
    pytest.param(rb'"\e\a\b\v\f"', id="named-control-characters"),
    pytest.param(b'"a\tb"', id="tab-as-itself"),
    pytest.param(
        rb'"\u00C4 and \n and \" and \\"', id="next-to-escapes-the-emitter-writes"
    ),
    pytest.param(rb'"\N\L\P"', id="escaped-line-separators"),
]


@pytest.mark.parametrize("text", ESCAPED)
@pytest.mark.parametrize(
    "layout",
    [
        pytest.param(b"key: %s\nother: 1\n", id="value"),
        pytest.param(b"%s: 1\nother: 1\n", id="key"),
        pytest.param(b"- %s\n- 1\n", id="item"),
        pytest.param(b"key: [%s, 1]\n", id="flow-item"),
        pytest.param(b"key: {%s: %s}\n", id="flow-pair"),
        pytest.param(b"? %s\n: %s\n", id="key-with-a-mark"),
        pytest.param(b"key: !t &a %s # note\n", id="with-properties-and-comment"),
    ],
)
def test_a_rebuild_keeps_the_escapes(layout: bytes, text: bytes) -> None:
    """An escape comes back as it was written, not as the character it stands for."""
    source = layout.replace(b"%s", text)
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda doc: doc.__setitem__("other", 2),
            b'"\\x41": "\\u00C4"\nother: 2\n',
            id="another-value-set",
        ),
        pytest.param(
            lambda doc: doc.__setitem__("A", "\u00c4"),
            b'"\\x41": "\\u00C4"\nother: 1\n',
            id="the-same-text-set",
        ),
        pytest.param(
            lambda doc: doc.__setitem__("A", "new"),
            b'"\\x41": "new"\nother: 1\n',
            id="another-text-set",
        ),
        pytest.param(
            lambda doc: doc.__setitem__("copy", doc.node["A"]),
            b'"\\x41": "\\u00C4"\nother: 1\ncopy: "\\u00C4"\n',
            id="copied",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["A"], "comment", "note"),
            b'"\\x41": "\\u00C4" # note\nother: 1\n',
            id="given-a-comment",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["A"], "tag", "!t"),
            b'"\\x41": !t "\\u00C4"\nother: 1\n',
            id="given-a-tag",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["A"], "anchor", "name"),
            b'"\\x41": &name "\\u00C4"\nother: 1\n',
            id="given-an-anchor",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["A"], "style", "single"),
            b"\"\\x41\": '\xc3\x84'\nother: 1\n",
            id="given-single-quotes",
        ),
    ],
)
def test_an_edit_and_the_escapes(edit: Callable[[Any], None], expected: bytes) -> None:
    """A text that stays keeps its escapes; one that is set or restyled is written anew."""
    doc = yamlrocks.loads(b'"\\x41": "\\u00C4"\nother: 1\n', option=RT)

    edit(doc)

    assert reemit.emit_both_ways(doc) == expected
    assert yamlrocks.loads(expected) == doc.to_dict()


def test_a_text_with_the_emitters_own_escapes_keeps_no_source() -> None:
    """Escapes the emitter writes the same way need no copy of the source to come back."""
    source = b'key: "line\\nbreak \\"quoted\\" back\\\\slash\\ttab"\n'
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b'key: ["\\u00C4"]\n',
            lambda doc: setattr(doc.node["key"][0], "comment", "note"),
            b'key: [\n    "\\u00C4" # note\n  ]\n',
            id="a-comment-on-a-flow-item",
        ),
        pytest.param(
            b'key: "\\u00C4"\nflow: []\n',
            lambda doc: doc["flow"].append(doc.node["key"]),
            b'key: "\\u00C4"\nflow: ["\\u00C4"]\n',
            id="copied-into-a-flow-list",
        ),
        pytest.param(
            b'key: "\\u00C4"\nflow: {}\n',
            lambda doc: doc["flow"].__setitem__("copy", doc.node["key"]),
            b'key: "\\u00C4"\nflow: {copy: "\\u00C4"}\n',
            id="copied-into-a-flow-mapping",
        ),
    ],
)
def test_the_escapes_in_a_flow_collection(
    source: bytes, edit: Callable[[Any], None], expected: bytes
) -> None:
    """A commented or copied text in a flow collection keeps its escapes too."""
    doc = yamlrocks.loads(source, option=RT)

    edit(doc)

    assert reemit.emit_both_ways(doc) == expected
    assert yamlrocks.loads(expected) == doc.to_dict()


@pytest.mark.parametrize(
    "edit",
    [
        pytest.param(lambda node: setattr(node, "comment", "note"), id="comment"),
        pytest.param(lambda node: setattr(node, "anchor", "name"), id="anchor"),
        pytest.param(lambda node: setattr(node, "tag", "!t"), id="tag"),
    ],
)
def test_a_copy_keeps_the_escapes_below_a_new_comment_or_property(
    edit: Callable[[Any], None],
) -> None:
    """A copied text that gets a comment, anchor or tag still has the text it was copied with."""
    doc = yamlrocks.loads(b'key: "\\u00C4"\n', option=RT)
    doc["copy"] = doc.node["key"]

    edit(doc.node["copy"])

    output = reemit.emit_both_ways(doc)
    assert b'"\\u00C4"' in output.split(b"\n")[1]
    assert yamlrocks.loads(output) == doc.to_dict()


@pytest.mark.parametrize(
    ("comment", "expected"),
    [
        pytest.param("new", b"key: |- # new", id="replaced"),
        pytest.param(None, b"key: |-", id="removed"),
    ],
)
def test_a_block_scalar_header_at_the_end_takes_its_new_comment(
    comment: str | None, expected: bytes
) -> None:
    """The one line of source of an empty block scalar is not written back with its old comment."""
    doc = yamlrocks.loads(b"key: | # old", option=RT)

    doc.node["key"].comment = comment

    assert reemit.emit_from_tree(doc) == expected
    assert yamlrocks.loads(reemit.emit_from_tree(doc)) == {"key": ""}
