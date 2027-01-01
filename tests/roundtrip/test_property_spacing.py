"""An anchor and a tag keep their order and the blanks around them on a rebuild."""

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
        pytest.param(b"key:  !t value\n", id="padding-before-a-tag"),
        pytest.param(b"key:   &a value\n", id="padding-before-an-anchor"),
        pytest.param(b"key: !t  value\n", id="blanks-behind-a-tag"),
        pytest.param(b"key: &a  value\n", id="blanks-behind-an-anchor"),
        pytest.param(b"key: !t\tvalue\n", id="tab-behind-a-tag"),
        pytest.param(b"key: &a !t value\n", id="anchor-first"),
        pytest.param(b"key: !t  &a value\n", id="blanks-between"),
        pytest.param(b"key:  &a  !t  value\n", id="blanks-everywhere"),
        pytest.param(b"-  !t value\n- !t  value\n", id="list-items"),
        pytest.param(b"key: !t  |\n  text\n", id="block-scalar"),
        pytest.param(b"key: !t  'quoted'\n", id="quoted"),
        pytest.param(b"key: !t  [1, 2]\nmap:  &a  {b: 1}\n", id="flow-collections"),
        pytest.param(b"key: [!t  a, &a  b]\n", id="flow-items"),
        pytest.param(b"key: {!t  a: &a !u  b}\n", id="flow-pair"),
        pytest.param(b"!t  key: 1\n&a  other: 2\n", id="keys"),
        pytest.param(b"? !t  key\n: &a !u  value\n", id="key-with-a-mark"),
        pytest.param(b"key: &a !t\n  inner: 1\n", id="above-a-mapping"),
        pytest.param(b"key: &a  !t\n  - 1\n", id="above-a-list"),
        pytest.param(b"key: &a !t # note\n  inner: 1\n", id="in-front-of-a-comment"),
        pytest.param(b"&a  !t\nkey: 1\n", id="on-a-line-above-the-root"),
        pytest.param(b"key:   &a !t\nother: 1\n", id="padded-without-a-value"),
        pytest.param(b"key:   &a\n  inner: 1\n", id="padded-above-a-mapping"),
        pytest.param(b"-   &a !t\n-  !t # note\n", id="padded-empty-items"),
        pytest.param(b"-   &a\n  inner: 1\n", id="padded-above-an-item"),
        pytest.param(b"!t  value\n", id="root-scalar"),
    ],
)
def test_a_rebuild_keeps_properties_as_written(source: bytes) -> None:
    """The order of an anchor and a tag and the blanks around them come back as written."""
    doc = yamlrocks.loads(source, option=RT)

    assert reemit.emit_from_tree(doc) == source


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda doc: doc.__setitem__("other", 2),
            b"key:  &a  !t  value\nother: 2\n",
            id="another-value-set",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["key"], "comment", "note"),
            b"key:  &a  !t  value # note\nother: 1\n",
            id="a-comment-set",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["key"], "anchor", "b"),
            b"key:  &b  !t  value\nother: 1\n",
            id="the-anchor-renamed",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["key"], "anchor", None),
            b"key:  !t  value\nother: 1\n",
            id="the-anchor-removed",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["key"], "tag", "!u"),
            b"key:  &a  !u  value\nother: 1\n",
            id="another-tag",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["key"], "tag", None),
            b"key:  &a  value\nother: 1\n",
            id="the-tag-removed",
        ),
        pytest.param(
            lambda doc: doc.__setitem__("key", "changed"),
            b"key:  &a  !t  changed\nother: 1\n",
            id="the-value-replaced",
        ),
    ],
)
def test_an_edit_and_the_properties(
    edit: Callable[[Any], None], expected: bytes
) -> None:
    """A renamed anchor or another tag stays in its place; a removed one goes with its blanks."""
    doc = yamlrocks.loads(b"key:  &a  !t  value\nother: 1\n", option=RT)

    edit(doc)

    assert reemit.emit_both_ways(doc) == expected
    assert yamlrocks.loads(expected) == doc.to_dict()


def test_a_copy_keeps_the_tag_spacing_without_the_anchor() -> None:
    """A copy has no anchor, so its tag is written the usual way."""
    doc = yamlrocks.loads(b"key: &a  !t  value\n", option=RT)

    doc["copy"] = doc.node["key"]

    output = reemit.emit_both_ways(doc)
    assert output == b"key: &a  !t  value\ncopy: !t value\n"


def test_an_added_property_is_written_the_usual_way() -> None:
    """An anchor the source has no place for is written behind the tag, a space apart."""
    doc = yamlrocks.loads(b"key: !t  value\n", option=RT)

    doc.node["key"].anchor = "a"

    output = reemit.emit_from_tree(doc)
    assert output == b"key: !t &a value\n"
    assert yamlrocks.loads(output) == doc.to_dict()


def test_properties_on_two_lines_are_written_once() -> None:
    """A tag and an anchor on two lines are not written back with the tag twice."""
    doc = yamlrocks.loads(b"!t \n&a value\n", option=RT)

    doc.node.anchor = None

    assert reemit.emit_from_tree(doc) == b"!t \nvalue\n"


def test_a_colon_in_the_comment_of_a_key_is_not_measured() -> None:
    """The padding in front of a tag is read behind the key's own colon only."""
    doc = yamlrocks.loads(b"? key # example:   &fake\n: !t\n  inner: 1\n", option=RT)

    assert b"\n: !t\n" in reemit.emit_from_tree(doc)


def test_a_value_assigned_twice_keeps_the_blanks_behind_the_tag() -> None:
    """A null assigned in between does not pass for a value the source left out."""
    doc = yamlrocks.loads(b"key: !t  value\nother: 1\n", option=RT)

    doc["key"] = None
    doc["key"] = "changed"

    assert reemit.emit_from_tree(doc) == b"key: !t  changed\nother: 1\n"


def test_a_comment_set_between_two_assignments_keeps_the_blanks() -> None:
    """A comment on the null assigned in between does not make it one the source left out."""
    doc = yamlrocks.loads(b"key: !t  value\nother: 1\n", option=RT)

    doc["key"] = None
    doc.node["key"].comment = "note"
    doc["key"] = "changed"

    assert reemit.emit_from_tree(doc) == b"key: !t  changed # note\nother: 1\n"


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"{!t   }\n", id="tag"),
        pytest.param(b"{&a   }\n", id="anchor"),
        pytest.param(b"{!t   , b}\n", id="in-front-of-a-comma"),
    ],
)
def test_a_flow_key_of_properties_alone_keeps_the_blanks_behind_it(
    source: bytes,
) -> None:
    """The blanks behind a key that is only an anchor or a tag survive every rebuild."""
    once = reemit.emit_from_tree(yamlrocks.loads(source, option=RT))
    twice = reemit.emit_from_tree(yamlrocks.loads(once, option=RT))

    assert once == source
    assert twice == source


@pytest.mark.parametrize(
    "source",
    [
        pytest.param(b"a: !t  # c\n  f: 1\n", id="tag-above-a-mapping"),
        pytest.param(b"a: !t   # c\n  - 1\n", id="tag-above-a-list"),
        pytest.param(b"a: &x  # c\n  f: 1\n", id="anchor"),
        pytest.param(b"a: !t &x   # c\n  f: 1\n", id="tag-and-anchor"),
        pytest.param(b"- !t  # c\n  f: 1\n", id="behind-a-dash"),
        pytest.param(b"a: !t  # c\n  text\n", id="above-a-text"),
        pytest.param(b"a: !t  # c\n  [1]\n", id="above-a-flow-list"),
        pytest.param(b"a: !t  # c\n", id="empty-value"),
        pytest.param(b"a: !t # c\n  f: 1\n", id="one-blank"),
    ],
)
def test_a_comment_behind_properties_on_the_key_line_keeps_its_blanks(
    source: bytes,
) -> None:
    """The blanks between an anchor or tag and the comment behind it are rebuilt."""
    assert reemit.emit_from_tree(yamlrocks.loads(source, option=RT)) == source


@pytest.mark.parametrize(
    ("edit", "expected"),
    [
        pytest.param(
            lambda node: setattr(node, "tag", None),
            b"a:   # c\n  f: 1\n",
            id="tag-removed",
        ),
        pytest.param(
            lambda node: setattr(node, "anchor", "x"),
            b"a: !t &x   # c\n  f: 1\n",
            id="anchor-set",
        ),
        pytest.param(
            lambda node: setattr(node, "comment", "new"),
            b"a: !t # new\n  f: 1\n",
            id="comment-set",
        ),
    ],
)
def test_an_edit_on_the_key_line_keeps_or_resets_the_blanks(
    edit: object, expected: bytes
) -> None:
    """The comment keeps its distance through a property edit; a new one gets one blank."""
    doc = yamlrocks.loads(b"a: !t   # c\n  f: 1\n", option=RT)

    edit(doc.node["a"])  # type: ignore[operator]

    assert reemit.emit_both_ways(doc) == expected
