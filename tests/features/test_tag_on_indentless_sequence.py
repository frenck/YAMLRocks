"""A tag on a block sequence written at its key's own column (indentless style).

`Name: !Sub` followed by `- a` at the column of `Name` is the compact spelling
CloudFormation templates use for `!Sub`, `!Join`, and `!If`. The tag belongs to
that sequence exactly as it does on the indented spelling, so every load path
must give the same result for both.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

import pytest

import yamlrocks

if TYPE_CHECKING:
    from collections.abc import Callable
    from pathlib import Path

# Each shape as (indentless, indented): the same document, with the tagged
# sequence written once at its key's column and once indented below it.
SHAPES = {
    "tag": ("k: !t\n- a\n- b\n", "k: !t\n  - a\n  - b\n"),
    "anchor": ("k: &x\n- a\nj: *x\n", "k: &x\n  - a\nj: *x\n"),
    "tag_then_anchor": ("k: !t &x\n- a\nj: *x\n", "k: !t &x\n  - a\nj: *x\n"),
    "anchor_then_tag": ("k: &x !t\n- a\nj: *x\n", "k: &x !t\n  - a\nj: *x\n"),
    "comment": ("k: !t # c\n- a\n", "k: !t # c\n  - a\n"),
    "blank_line": ("k: !t\n\n- a\n", "k: !t\n\n  - a\n"),
    "sibling_after": ("k: !t\n- a\nz: 1\n", "k: !t\n  - a\nz: 1\n"),
    "two_tagged": ("k: !t\n- a\nj: !u\n- b\n", "k: !t\n  - a\nj: !u\n  - b\n"),
    "tagged_items": ("k: !t\n- !u a\n- !u\n", "k: !t\n  - !u a\n  - !u\n"),
    "nested": ("o:\n  k: !t\n  - a\n  z: 1\n", "o:\n  k: !t\n    - a\n  z: 1\n"),
    "sequence_item_mapping": ("- k: !t\n  - a\n  z: 1\n", "- k: !t\n    - a\n  z: 1\n"),
    "explicit_key": ("? k\n: !t\n- a\n", "? k\n: !t\n  - a\n"),
    "verbatim": ("k: !<tag:x.com,2020:t>\n- a\n", "k: !<tag:x.com,2020:t>\n  - a\n"),
    "tag_directive": (
        "%TAG !e! tag:x.com,2020:\n---\nk: !e!t\n- a\n",
        "%TAG !e! tag:x.com,2020:\n---\nk: !e!t\n  - a\n",
    ),
    "cloudformation": (
        "R:\n  V: !Join\n  - ''\n  - - a\n    - !Ref B\n",
        "R:\n  V: !Join\n    - ''\n    - - a\n      - !Ref B\n",
    ),
    "core_seq": ("k: !!seq\n- a\n", "k: !!seq\n  - a\n"),
    "core_str": ("k: !!str\n- a\n", "k: !!str\n  - a\n"),
    "core_set": ("k: !!set\n- a\n", "k: !!set\n  - a\n"),
    "core_omap": ("k: !!omap\n- a: 1\n", "k: !!omap\n  - a: 1\n"),
    "core_binary": ("k: !!binary\n- a\n", "k: !!binary\n  - a\n"),
}

TAGS = ["!t", "!u", "!Join", "!Ref", "tag:x.com,2020:t"]


def _handler(tag: str, value: Any) -> Any:
    """Tag the value so a dropped tag shows up as a plain value."""
    return ("handled", tag, value)


def _registry() -> dict[str, Callable[[Any], Any]]:
    """Build a `tags=` registry that marks every value it constructs."""

    def constructor_for(tag: str) -> Callable[[Any], Any]:
        return lambda value: ("registered", tag, value)

    return {tag: constructor_for(tag) for tag in TAGS}


def _plain(value: Any) -> Any:
    """Turn passthrough tag objects into tuples so results compare by value."""
    if isinstance(value, yamlrocks.YAMLRocksTag):
        return ("passthrough", value.tag, _plain(value.value))
    if isinstance(value, dict):
        return {_plain(key): _plain(item) for key, item in value.items()}
    if isinstance(value, list):
        return [_plain(item) for item in value]
    if isinstance(value, tuple):
        return tuple(_plain(item) for item in value)
    return value


LOADERS: dict[str, Callable[[str, Path], Any]] = {
    "default": lambda src, _: yamlrocks.loads(src),
    "tag_handler": lambda src, _: yamlrocks.loads(src, tag_handler=_handler),
    "tags": lambda src, _: yamlrocks.loads(src, tags=_registry()),
    "passthrough": lambda src, _: yamlrocks.loads(
        src, option=yamlrocks.OPT_PASSTHROUGH_TAG
    ),
    "annotated": lambda src, _: yamlrocks.loads(
        src, option=yamlrocks.OPT_ANNOTATED, tag_handler=_handler
    ),
    "pyyaml_compat": lambda src, _: yamlrocks.loads(
        src, option=yamlrocks.OPT_PYYAML_COMPAT, tag_handler=_handler
    ),
    "yaml_1_1": lambda src, _: yamlrocks.loads(
        src, option=yamlrocks.OPT_YAML_1_1, tag_handler=_handler
    ),
    "loads_all": lambda src, _: yamlrocks.loads_all(src, tag_handler=_handler),
    "round_trip": lambda src, _: yamlrocks.loads(
        src, option=yamlrocks.OPT_ROUND_TRIP
    ).to_dict(),
    "includes": lambda src, include_dir: yamlrocks.loads(
        src,
        option=yamlrocks.OPT_INCLUDES,
        include_dir=include_dir,
        tag_handler=_handler,
    ),
}


def _outcome(loader: Callable[[str, Path], Any], src: str, include_dir: Path) -> Any:
    """Load `src`, reducing an error to its type and message so both compare."""
    try:
        return _plain(loader(src, include_dir))
    except yamlrocks.YAMLRocksError as err:
        return (type(err).__name__, str(err))


@pytest.mark.parametrize("loader_name", LOADERS)
@pytest.mark.parametrize("shape", SHAPES)
def test_indentless_tagged_sequence_matches_indented(
    shape: str, loader_name: str, tmp_path: Path
) -> None:
    """A tagged sequence at its key's column loads like the indented spelling."""
    indentless, indented = SHAPES[shape]
    loader = LOADERS[loader_name]

    assert _outcome(loader, indentless, tmp_path) == _outcome(
        loader, indented, tmp_path
    )


@pytest.mark.parametrize(
    "option", [None, yamlrocks.OPT_PYYAML_COMPAT, yamlrocks.OPT_YAML_1_1]
)
def test_tag_handler_sees_indentless_sequence(option: int | None) -> None:
    """The tag handler is called for a `!Sub` over a sequence at its key's column."""
    result = yamlrocks.loads(
        "Name: !Sub\n- a\n- b\n", option=option, tag_handler=_handler
    )

    assert result == {"Name": ("handled", "!Sub", ["a", "b"])}


def test_passthrough_keeps_tag_on_indentless_sequence() -> None:
    """OPT_PASSTHROUGH_TAG wraps a sequence at its key's column in a YAMLRocksTag."""
    node = yamlrocks.loads("Name: !Sub\n- a\n", option=yamlrocks.OPT_PASSTHROUGH_TAG)[
        "Name"
    ]

    assert isinstance(node, yamlrocks.YAMLRocksTag)
    assert (node.tag, node.value) == ("!Sub", ["a"])


def test_alias_of_tagged_indentless_sequence_keeps_the_tag() -> None:
    """An alias to an anchored, tagged indentless sequence repeats the tag."""
    result = yamlrocks.loads("k: !t &x\n- a\nj: *x\n", tag_handler=_handler)

    assert result == {"k": ("handled", "!t", ["a"]), "j": ("handled", "!t", ["a"])}


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        ("a: !t\nb: 1\n", {"a": ("handled", "!t", ""), "b": 1}),
        ("a: !t\n", {"a": ("handled", "!t", "")}),
        ("- k: !t\n- a\n", [{"k": ("handled", "!t", "")}, "a"]),
        ("k: !t\n- !u\n- a\n", {"k": ("handled", "!t", [("handled", "!u", ""), "a"])}),
    ],
)
def test_tag_on_empty_value_stays_on_that_value(src: str, expected: Any) -> None:
    """A tag on an empty value is not moved onto a following sequence."""
    assert yamlrocks.loads(src, tag_handler=_handler) == expected
