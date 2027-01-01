"""An explicit key without a `:` (`? key`), in a document rebuilt from its tree."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

Document = yamlrocks.YAMLRocksDocument

#: Entries without a `:` that a rebuild writes byte for byte.
LAYOUTS = [
    # What the key is.
    pytest.param(b"? a\n? b\nc:\n", id="plain"),
    pytest.param(b"? \"a b\"\n? 'c'\n", id="quoted"),
    pytest.param(b'? "a:"\n? b\n', id="quoted-text-ending-in-a-colon"),
    pytest.param(b"? |\n  a\n? >-\n  b\n  c\n", id="block-scalar"),
    pytest.param(b"? |+\n  a\n\n? b\n", id="keep-block-scalar"),
    pytest.param(b"? |\n  a\n  :\n? b\n", id="block-scalar-text-ending-in-a-colon"),
    pytest.param(b"? - a\n? - b\n  - c\n", id="list"),
    pytest.param(b"?\n  - a\n?\n- b\n", id="list-below"),
    pytest.param(b"? a: 1\n  b: 2\n? c\n", id="mapping"),
    pytest.param(b"? a:\n? - b:\n? c\n", id="collection-ending-in-a-colon"),
    pytest.param(b"? - a:", id="collection-ending-the-file-in-a-colon"),
    pytest.param(b"? : x\n", id="mapping-with-an-empty-key"),
    pytest.param(b"? [a, b]\n? {c: d}\n", id="flow-collection"),
    pytest.param(b"? [a,\n   b]\n? c\n", id="flow-collection-over-lines"),
    pytest.param(b"?\nb: 1\n", id="empty"),
    pytest.param(b"? &a\n? !t\n? &b !t\n", id="properties-alone"),
    pytest.param(b"? &a k\n? !t l\n", id="properties"),
    pytest.param(b"a: &x v\n? *x\n", id="alias"),
    pytest.param(b"a: &x: v\n? *x:", id="alias-ending-the-file-in-a-colon"),
    pytest.param(b"? ? a\n  ? b\n: c\n", id="explicit-key-in-the-key"),
    # Where the entry stands.
    pytest.param(b"- ? a\n- ? b\n  ? c\n- d\n", id="in-a-list-item"),
    pytest.param(b"-\n  ? a\n- b\n", id="below-a-dash"),
    pytest.param(b"k:\n  ? a\n  ? b\nz: 1\n", id="in-a-mapping"),
    pytest.param(b"k:\n  ? a\n: v\n", id="above-an-outer-empty-key"),
    pytest.param(b"? k\n: ? a\n  ? b\n", id="in-an-explicit-value"),
    pytest.param(b"--- !!set\n? a\n? b\n", id="set"),
    pytest.param(b"? a\n---\n? b\n...\n", id="end-of-a-document"),
    pytest.param(b"? a\n: 1\n? b\n? c\n:\n", id="next-to-entries-with-a-colon"),
    pytest.param(b"? a\n&n b: 1\n", id="above-an-anchored-key"),
    pytest.param(b"? a\n&n : 1\n", id="above-an-anchored-empty-key"),
    pytest.param(b"? a", id="no-final-line-break"),
    # What stands behind and below it.
    pytest.param(b"? a  \n? b\n", id="blanks-at-the-line-end"),
    pytest.param(b"? a\n\n\n? b\n\n", id="blank-lines"),
]

#: The same, with the comment `c` somewhere, which is no data.
COMMENTED = [
    pytest.param(b"? a # c\n? b\n", id="behind"),
    pytest.param(b"? a   #c \n? b\n", id="behind-with-its-blanks"),
    pytest.param(b"? # c\n? b\n", id="behind-an-empty-key"),
    pytest.param(b"? &a # c\n? b\n", id="behind-an-anchor"),
    pytest.param(b"? [a, b] # c\n", id="behind-a-flow-collection"),
    pytest.param(b"? - a # c\n? b\n", id="behind-an-item-of-the-key"),
    pytest.param(b"? | # c\n  a\n? b\n", id="behind-a-block-scalar-header"),
    pytest.param(b"? a\n# c\n? b\n", id="below"),
    pytest.param(b"? a\n    # c\nb: 1\n", id="below-further-in"),
    pytest.param(b"? |\n  a\n# c\n? b\n", id="below-a-block-scalar"),
    pytest.param(b"? - a: 1\n    # c\nb: 1\n", id="below-a-collection-at-its-column"),
    pytest.param(b"? a\n\n# c\n\n? b\n", id="between-blank-lines"),
    pytest.param(b"k:\n  ? a\n  # c\nz: 1\n", id="below-the-last-entry"),
    pytest.param(b"? a\n# c\n", id="end-of-the-file"),
]


@pytest.mark.parametrize("source", LAYOUTS)
def test_a_rebuild_writes_no_colon_the_source_left_out(source: bytes) -> None:
    """An explicit key without a `:` is rebuilt without one."""
    rebuilt = reemit.emit_from_tree(yamlrocks.loads(source, option=RT))

    assert rebuilt == source


@pytest.mark.parametrize("source", COMMENTED)
def test_a_rebuild_keeps_the_comment_around_such_a_key(source: bytes) -> None:
    """A comment behind or below the key stays there, and is no part of the data."""
    rebuilt = reemit.emit_from_tree(yamlrocks.loads(source, option=RT))

    assert rebuilt == source
    assert reemit.data_of(source) == reemit.data_of(
        b"\n".join(
            line.split(b" #")[0] for line in source.split(b"\n") if line[:1] != b"#"
        )
    )


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        # The `?` above the comment is one further in, not that of the next key.
        pytest.param(
            b"k: ? \n\t \n # c\n\n: ",
            b"k:\n  ?\n\t \n # c\n\n: ",
            id="left-of-an-empty-key",
        ),
        pytest.param(
            b"k:\n  ?\n # c\nb: 1\n",
            b"k:\n  ?\n # c\nb: 1\n",
            id="left-of-an-empty-key-above-a-key",
        ),
        pytest.param(
            b"k:\n  ?\n # c\n? b\n",
            b"k:\n  ?\n # c\n? b\n",
            id="left-of-an-empty-key-above-an-explicit-key",
        ),
        # The `:` that ends the file is in the comment.
        pytest.param(
            b'? ? \n  #[%"]:', b'? ?\n  #[%"]:', id="comment-ending-the-file-in-a-colon"
        ),
        pytest.param(b"? a\n# c:", b"? a\n# c:", id="the-same-below-a-plain-key"),
        # The comment stands right where the empty text of the key ends.
        pytest.param(
            b"  ? |\n  # c\n  ? b\n",
            b"  ? |\n  # c\n  ? b\n",
            id="below-an-empty-block-scalar",
        ),
    ],
)
def test_a_rebuild_of_such_a_key_above_a_comment_is_stable(
    source: bytes, expected: bytes
) -> None:
    """What a rebuild writes for a key above a comment is rebuilt as it is."""
    rebuilt = reemit.emit_from_tree(yamlrocks.loads(source, option=RT))
    again = reemit.emit_from_tree(yamlrocks.loads(rebuilt, option=RT))

    assert rebuilt == expected
    assert again == rebuilt
    assert reemit.data_of(rebuilt) == reemit.data_of(source)
    assert "#" not in repr(reemit.data_of(source))


def _set_twice(doc: Document) -> None:
    """Give `a` a value, and take it back."""
    doc["a"] = 1
    doc["a"] = None


def _comment_twice(doc: Document) -> None:
    """Give the value of `a` a comment, and take it back."""
    doc.node["a"].comment = "n"
    doc.node["a"].comment = None


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        # An edit of the value brings the `:`.
        pytest.param(
            b"? a\n? b\n",
            lambda doc: doc.__setitem__("a", 1),
            b"? a\n: 1\n? b\n",
            id="value",
        ),
        pytest.param(
            b"? a # c\n? b\n",
            lambda doc: doc.__setitem__("a", 1),
            b"? a\n: 1 # c\n? b\n",
            id="value-above-a-comment",
        ),
        pytest.param(
            b"? |\n  t\n? b\n",
            lambda doc: doc.__setitem__("t\n", [1]),
            b"? |\n  t\n:\n- 1\n? b\n",
            id="list",
        ),
        pytest.param(
            b"? a\n? b\n", _set_twice, b"? a\n:\n? b\n", id="set-back-to-none"
        ),
        pytest.param(
            b"? a\n? b\n",
            lambda doc: setattr(doc.node["a"], "anchor", "x"),
            b"? a\n: &x\n? b\n",
            id="anchor",
        ),
        pytest.param(
            b"? a\n? b\n",
            lambda doc: setattr(doc.node["a"], "tag", "!t"),
            b"? a\n: !t\n? b\n",
            id="tag",
        ),
        pytest.param(
            b"? a\n? b\n",
            lambda doc: setattr(doc.node["a"], "comment", "n"),
            b"? a\n: # n\n? b\n",
            id="first-comment",
        ),
        # One behind the key has its place there.
        pytest.param(
            b"? a # c\n? b\n",
            lambda doc: setattr(doc.node["a"], "comment", "n"),
            b"? a # n\n? b\n",
            id="other-comment",
        ),
        pytest.param(
            b"? a # c\n? b\n",
            lambda doc: setattr(doc.node["a"], "comment", None),
            b"? a\n? b\n",
            id="no-comment",
        ),
        pytest.param(b"? a\n? b\n", _comment_twice, b"? a\n? b\n", id="comment-undone"),
        # Edits next to it leave it alone.
        pytest.param(
            b"? a\n? b\n? c\n",
            lambda doc: doc.__delitem__("b"),
            b"? a\n? c\n",
            id="deleted-between",
        ),
        pytest.param(
            b"z: 1\n? a\n",
            lambda doc: doc.__delitem__("z"),
            b"? a\n",
            id="deleted-above",
        ),
        pytest.param(
            b"? a\nb: 1\n",
            lambda doc: doc.__setitem__("b", 2),
            b"? a\nb: 2\n",
            id="value-below",
        ),
        pytest.param(
            b"? a\n? b\n",
            lambda doc: doc.__setitem__("c", 1),
            b"? a\n? b\nc: 1\n",
            id="added-below",
        ),
        pytest.param(
            b"? |+\n  t",
            lambda doc: doc.__setitem__("c", 1),
            b"? |-\n  t\nc: 1",
            id="added-below-a-keep-block-scalar",
        ),
        pytest.param(
            b"? a\n? b\n",
            lambda doc: setattr(doc.node["b"], "comment_before", "n"),
            b"? a\n# n\n? b\n",
            id="comment-above-the-next",
        ),
        # A `:` with no key in front of it would be that of the key above it.
        pytest.param(
            b"? a\nb: 1\n: v\n",
            lambda doc: doc.__delitem__("b"),
            b"? a\n:\n: v\n",
            id="above-an-empty-key",
        ),
    ],
)
def test_an_edit_keeps_the_entry_or_gives_it_a_colon(
    source: bytes, edit: Callable[[Document], Any], expected: bytes
) -> None:
    """The `:` comes with a value, anchor, tag or comment that needs it, and only then."""
    doc = yamlrocks.loads(source, option=RT)

    edit(doc)

    assert reemit.emit_both_ways(doc) == expected
    assert yamlrocks.loads(expected) == doc.to_dict()


def test_a_copy_has_no_colon_either() -> None:
    """A mapping copied elsewhere in the document brings such entries along as they are."""
    doc = yamlrocks.loads(b"m:\n  ? a # c\n  ? b\nn: 1\n", option=RT)

    doc["n"] = doc.node["m"]

    expected = b"m:\n  ? a # c\n  ? b\nn:\n  ? a # c\n  ? b\n"
    assert reemit.emit_both_ways(doc) == expected
    assert doc.to_dict() == {"m": {"a": None, "b": None}, "n": {"a": None, "b": None}}


def test_an_alias_written_out_has_no_colon_either() -> None:
    """An alias copied to another document brings its entries there as they are."""
    source = yamlrocks.loads(b"m: &m\n  ? a # c\n  ? b\nn: *m\n", option=RT)
    doc = yamlrocks.loads(b"x: 1\n", option=RT)

    doc["y"] = source.node["n"]

    assert reemit.emit_both_ways(doc) == b"x: 1\ny:\n  ? a # c\n  ? b\n"


def test_the_value_of_such_an_entry_copied_elsewhere_is_a_plain_empty_value() -> None:
    """The value left out with its `:` is a `key:` without a value somewhere else."""
    doc = yamlrocks.loads(b"? a\n? b\n", option=RT)

    doc["c"] = doc.node["a"]

    assert reemit.emit_both_ways(doc) == b"? a\n? b\nc:\n"


def test_a_copy_in_a_flow_collection_gets_its_colon() -> None:
    """A block entry without a `:` has one when it is copied into a flow collection."""
    doc = yamlrocks.loads(b"m:\n  ? a\n  ? b\nf: [1]\n", option=RT)

    doc["f"].append(doc.node["m"])

    assert reemit.emit_both_ways(doc) == b"m:\n  ? a\n  ? b\nf: [1, {? a: , ? b: }]\n"
