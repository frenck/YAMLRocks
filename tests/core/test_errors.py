"""Error reporting quality."""

from __future__ import annotations

import pytest

import yamlrocks


def test_unterminated_double_quote():
    """Raise YAMLRocksDecodeError for an unterminated double-quoted scalar."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError):
        yamlrocks.loads(b'key: "unterminated')


def test_unterminated_single_quote():
    """Raise YAMLRocksDecodeError for an unterminated single-quoted scalar."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError):
        yamlrocks.loads(b"key: 'unterminated")


def test_invalid_utf8_raises_value_error():
    """Raise ValueError for input that is not valid UTF-8.

    The bytes start with ASCII (so they are not a UTF-16/32 BOM) but contain an
    invalid UTF-8 sequence, exercising the UTF-8 decode error path.
    """
    with pytest.raises(ValueError):
        yamlrocks.loads(b"key: \xc3\x28")


def test_error_message_includes_line_and_column():
    """Include line and column information in the error message."""
    try:
        yamlrocks.loads(b'key: "unterminated')
    except yamlrocks.YAMLRocksDecodeError as exc:
        message = str(exc)
        assert "line" in message
        assert "column" in message
    else:  # pragma: no cover - the call must raise
        pytest.fail("expected YAMLRocksDecodeError")


def test_decode_error_subclasses_value_error():
    """Verify YAMLRocksDecodeError is a subclass of ValueError."""
    with pytest.raises(ValueError):
        yamlrocks.loads(b'x: "open')


# -- Tabs and indentation --
#
# A tab is never indentation (YAML indents with spaces) but is valid separation
# before a plain or flow scalar. So a tab is rejected only when it would indent a
# block collection node, and accepted when it merely separates a scalar.


@pytest.mark.parametrize(
    "src",
    [
        pytest.param(b"-\t-\n", id="dash-tab-dash"),
        pytest.param(b"- \t-\n", id="dash-space-tab-dash"),
        pytest.param(b"?\t-\n", id="explicit-key-tab-dash"),
        pytest.param(b"?\tkey:\n", id="explicit-key-tab-mapping"),
        pytest.param(b"a:\n\tb: c\n", id="tab-before-mapping-key"),
        pytest.param(b'a:\n\t"b": c\n', id="tab-before-double-quoted-key"),
        pytest.param(b"a:\n\t'b': c\n", id="tab-before-single-quoted-key"),
        pytest.param(b"a:\n\t&x b: c\n", id="tab-before-anchored-key"),
        pytest.param(b"- [\n\tfoo,\n foo\n ]\n", id="tab-indent-in-flow"),
    ],
)
def test_tab_cannot_indent_a_block_collection(src):
    """Reject a tab that indents a block sequence entry or mapping key."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="tab"):
        yamlrocks.loads(src)


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        pytest.param(b"key:\tvalue\n", {"key": "value"}, id="tab-after-colon"),
        pytest.param(b"-\tvalue\n", ["value"], id="tab-after-dash"),
        pytest.param(b"foo:\n \tbar\n", {"foo": "bar"}, id="tab-before-plain-value"),
        pytest.param(b"[ a,\tb ]\n", ["a", "b"], id="tab-as-flow-separation"),
        pytest.param(b"key\t: value\n", {"key": "value"}, id="tab-before-colon"),
        pytest.param(
            b'"key"\t: value\n', {"key": "value"}, id="tab-behind-a-double-quoted-key"
        ),
        pytest.param(
            b"'key' \t : value\n",
            {"key": "value"},
            id="blanks-behind-a-single-quoted-key",
        ),
        pytest.param(
            b'- "key"\t:\n', [{"key": None}], id="tab-behind-a-quoted-key-without-value"
        ),
    ],
)
def test_tab_is_valid_separation_before_a_scalar(src, expected):
    """Accept a tab that separates a scalar rather than indenting a collection."""
    assert yamlrocks.loads(src) == expected


def test_tab_cannot_indent_a_quoted_continuation_line():
    """Reject a tab faking indentation on a quoted scalar's continuation line.

    The continuation must be indented past the block with spaces; a tab does not
    count, so `k: "a\\n\\tb"` is under-indented and invalid.
    """
    with pytest.raises(yamlrocks.YAMLRocksDecodeError):
        yamlrocks.loads(b'k: "a\n\tb"\n')


def test_tab_in_document_level_quoted_continuation_is_separation():
    """A document-level quoted scalar has no block to out-indent, so a leading
    tab on its continuation line is just folded separation (spec example 7.6)."""
    assert yamlrocks.loads(b'"a\n\tb"\n') == "a b"


def test_directive_after_open_document_is_rejected():
    """A directive must start the stream or follow a `...` document-end marker.

    The second `%YAML` here belongs to a new document, but the first was started
    by `---` and never closed with `...`, so it is invalid (suite case MUS6/01).
    """
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="directive"):
        yamlrocks.loads_all(b"%YAML 1.2\n---\n%YAML 1.2\n---\n")


def test_directive_after_document_end_is_allowed():
    """A directive may introduce a new document once the previous one ended."""
    assert yamlrocks.loads_all(b"%YAML 1.2\n---\nfoo\n...\n%YAML 1.2\n---\nbar\n") == [
        "foo",
        "bar",
    ]


def test_unterminated_verbatim_tag_is_rejected():
    """An unterminated `!<...` is rejected, not swallowed through the rest.

    Stopping only at `>`/EOF let `!<foo` consume the following lines, silently
    dropping them; the missing `>` must be reported instead.
    """
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="verbatim tag"):
        yamlrocks.loads(b"x: !<foo\nbar: 1\n")


def test_empty_verbatim_tag_is_rejected():
    """A `!<>` verbatim tag has no tag text and is invalid."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="verbatim tag"):
        yamlrocks.loads(b"x: !<> v\n")


def test_verbatim_tag_with_whitespace_is_rejected():
    """A verbatim tag body holds URI text only; whitespace ends it unterminated."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="verbatim tag"):
        yamlrocks.loads(b"x: !<a b> v\n")


def test_valid_verbatim_tag_still_parses():
    """A well-formed `!<...>` is unaffected by the stricter scan."""
    assert yamlrocks.loads(b"x: !<tag:example.com,2024:foo> v\n") == {"x": "v"}


@pytest.mark.parametrize(
    "src",
    [
        b"x: |+-\n  a\n",  # two chomping indicators
        b"x: |-+\n  a\n",  # two chomping indicators, other order
        b"x: |12\n  a\n",  # two indentation digits
        b"x: | 2\n  a\n",  # whitespace before the indentation indicator
        b"x: |2 3\n  a\n",  # a second indicator after whitespace
    ],
)
def test_invalid_block_scalar_header_is_rejected(src):
    """A block scalar header allows at most one chomping and one indent indicator.

    No whitespace may precede or separate them; the lenient scan accepted these
    malformed headers and silently kept whichever indicator came last.
    """
    with pytest.raises(yamlrocks.YAMLRocksDecodeError):
        yamlrocks.loads(src)


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        (b"x: |-\n  a\n", "a"),
        (b"x: |+\n  a\n", "a\n"),
        (b"x: |2\n   a\n", " a\n"),
        (b"x: |2-\n   a\n", " a"),
        (b"x: |-2\n   a\n", " a"),
        (b"x: | # c\n  a\n", "a\n"),
    ],
)
def test_valid_block_scalar_header_still_parses(src, expected):
    """Every well-formed chomping/indent header combination still loads."""
    assert yamlrocks.loads(src) == {"x": expected}


# The readers that build different things from one document.
ENTRY_PATHS = [
    pytest.param(0, id="fast"),
    pytest.param(yamlrocks.OPT_ROUND_TRIP, id="round-trip"),
    pytest.param(yamlrocks.OPT_ANNOTATED, id="annotated"),
]

COMPAT_PATHS = [pytest.param(yamlrocks.OPT_PYYAML_COMPAT, id="pyyaml-compat")]


# -- Node properties at a mapping's own indent --
#
# A mapping value's anchor or tag must be indented past its key. A property at
# the key's own column therefore belongs to the next implicit key on its line
# (`key:\n&a next: 1`, valid, see test_loads), or to nothing at all.


@pytest.mark.parametrize(
    "src",
    [
        pytest.param(b"seq:\n&anchor\n- a\n- b\n", id="G9HC-anchor-before-sequence"),
        pytest.param(b"key: &x\n!!map\n  a: b\n", id="H7J7-tag-before-mapping"),
        pytest.param(b"k:\n&a\n", id="anchor-alone-at-end"),
        pytest.param(b"k:\n&a\nc: 3\n", id="anchor-alone-on-its-line"),
        pytest.param(b"k:\n!!str\n", id="tag-alone-at-end"),
        pytest.param(b"k:\n&a c\n", id="anchored-scalar-without-colon"),
        pytest.param(b"k:\n&a |\n x\n", id="anchored-block-scalar"),
        pytest.param(b"a:\n  b:\n  &x\n  - c\n", id="nested-anchor-before-sequence"),
        pytest.param(b"?\n&x a\n: 1\n", id="anchored-explicit-key"),
        pytest.param(b"?\n!!seq\n- a\n: 1\n", id="tag-before-explicit-sequence-key"),
        pytest.param(b"k:\n-\n!t a\n", id="tagged-entry-of-a-sequence"),
    ],
)
def test_property_that_starts_no_key_is_rejected(src):
    """Reject a property at a mapping's indent that does not start the next key."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="node property"):
        yamlrocks.loads(src)

    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="node property"):
        yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP)


# -- A value in the column of its key --
#
# A value on the line below its key must be indented past that key (YAML 1.2.2,
# section 8.2.3). In the key's own column it is most often a key with a forgotten
# colon (`host:\napi\nlogger:`). PyYAML and ruamel.yaml reject it too.


@pytest.mark.parametrize("mode", [*ENTRY_PATHS, *COMPAT_PATHS])
@pytest.mark.parametrize(
    ("src", "line", "column"),
    [
        pytest.param(b"host:\napi\nlogger:\n  level: INFO\n", 2, 1, id="plain"),
        pytest.param(b"k:\nv", 2, 1, id="plain-at-end"),
        pytest.param(b"k:\r\nv\r\n", 2, 1, id="windows-line-breaks"),
        pytest.param(b"k:\na\n  b\nz: 1\n", 2, 1, id="multi-line-plain"),
        pytest.param(b'k:\n"v"\nz: 1\n', 2, 1, id="double-quoted"),
        pytest.param(b"k:\n'v'\nz: 1\n", 2, 1, id="single-quoted"),
        pytest.param(b'k:\n"a\n  b"\nz: 1\n', 2, 1, id="multi-line-quoted"),
        pytest.param(b"k:\n[a, b]\nz: 1\n", 2, 1, id="flow-sequence"),
        pytest.param(b"k:\n{a: b}\nz: 1\n", 2, 1, id="flow-mapping"),
        pytest.param(b"k:\n[a,\n  b]\nz: 1\n", 2, 1, id="multi-line-flow"),
        pytest.param(b"k:\n{{ include }}\nz: 1\n", 2, 1, id="helm-directive"),
        pytest.param(b"a: &x 1\nk:\n*x\nz: 1\n", 3, 1, id="alias"),
        pytest.param(b"a: &x 1\nk:\n*x", 3, 1, id="alias-at-end"),
        pytest.param(b'"k":\nv\n', 2, 1, id="below-a-quoted-key"),
        pytest.param(b"k: &x\nv\n", 2, 1, id="anchor-on-the-key-line"),
        pytest.param(b"k: !include\nf.yaml\n", 2, 1, id="directive-on-the-key-line"),
        pytest.param(b"k: # note\n# more\n\nv\n", 4, 1, id="below-comments"),
        pytest.param(b"o:\n  k:\n  v\n  z: 1\n", 3, 3, id="nested"),
        pytest.param(b"o:\n  k:\nv\n", 3, 1, id="left-of-the-key"),
        pytest.param(b"- k:\n  v\n  z: 1\n", 2, 3, id="in-a-sequence"),
        pytest.param(b'?\n"v"\n: 1\n', 2, 1, id="explicit-key"),
        pytest.param(b"? k\n:\nv\n", 3, 1, id="explicit-value"),
        pytest.param(b"k:\n-\nv\nz: 1\n", 3, 1, id="entry-of-a-sequence"),
        pytest.param(b"k:\n- &x\n[v]\n", 3, 1, id="anchored-entry-of-a-sequence"),
    ],
)
def test_value_in_the_column_of_its_key_is_rejected(src, line, column, mode):
    """Reject a value that is not indented past its key, at the value itself."""
    with pytest.raises(
        yamlrocks.YAMLRocksParseError,
        match=r"^a value must be indented past its mapping key "
        r"\(a key needs a ':' on the same line\)",
    ) as caught:
        yamlrocks.loads(src, option=mode)

    assert (caught.value.line, caught.value.column) == (line, column)


@pytest.mark.parametrize("mode", [*ENTRY_PATHS, *COMPAT_PATHS])
@pytest.mark.parametrize(
    ("src", "expected"),
    [
        pytest.param(b"k:\n- 1\nz: 2\n", {"k": [1], "z": 2}, id="sequence"),
        pytest.param(b"? k\n:\n- 1\n", {"k": [1]}, id="sequence-as-explicit-value"),
        pytest.param(b"k:\nz: 1\n", {"k": None, "z": 1}, id="next-key"),
        pytest.param(b'k:\n"z": 1\n', {"k": None, "z": 1}, id="next-key-quoted"),
        pytest.param(b"k:\n[z]: 1\n", {"k": None, ("z",): 1}, id="next-key-flow"),
        pytest.param(
            b"a: &x z\nk:\n*x : 1\n", {"a": "z", "k": None, "z": 1}, id="next-key-alias"
        ),
        pytest.param(b"k:\n? z\n: 1\n", {"k": None, "z": 1}, id="next-key-explicit"),
        pytest.param(b"k:\n-\nz: 1\n", {"k": [None], "z": 1}, id="empty-entry"),
        pytest.param(b"k:\n-\n- a\n", {"k": [None, "a"]}, id="entry-after-empty"),
        pytest.param(b"k:\n v\n", {"k": "v"}, id="one-space"),
        pytest.param(b"k:\n\n# note\n [v]\n", {"k": ["v"]}, id="one-space-flow"),
        pytest.param(b"---\nv\n", "v", id="top-level-scalar"),
        pytest.param(b"---\n[v]\n", ["v"], id="top-level-flow"),
        pytest.param(b"k:\n...\n", {"k": None}, id="end-of-document"),
        # Against the spec, but PyYAML, libyaml and ruamel.yaml read it too, and a
        # `|` is no key with a forgotten colon.
        pytest.param(b"k:\n|\n  v\n", {"k": "v\n"}, id="literal-block"),
        pytest.param(b"k:\n-\n>\n  v\n", {"k": ["v\n"]}, id="folded-block-entry"),
    ],
)
def test_what_may_stand_in_the_column_of_a_key(src, expected, mode):
    """Keep what may follow a key in its column, and a value one space further."""
    loaded = yamlrocks.loads(src, option=mode)
    if mode == yamlrocks.OPT_ROUND_TRIP:
        assert yamlrocks.dumps(loaded) == src
        loaded = loaded.to_dict()
    assert loaded == expected


# -- A block mapping entry without `:` --
#
# Every entry of a block mapping is `key: value`, `? key` (with an optional
# `: value`), or an empty key `: value`. A node standing alone at a key position
# has no `:`, so it is no entry at all: a Helm or Jinja directive, a bare flow
# collection, a block scalar. PyYAML rejects each of these too. The error points
# at the start of that node, where PyYAML starts the key it could not finish.


@pytest.mark.parametrize(
    ("src", "line", "column"),
    [
        pytest.param(b"a: 1\n{{ if .X }}\nb: 2\n", 2, 1, id="helm-directive"),
        pytest.param(b"a: 1\n[x, y]\nb: 2\n", 2, 1, id="bare-flow-sequence"),
        pytest.param(b"a: 1\n{x: y}\nb: 2\n", 2, 1, id="bare-flow-mapping"),
        pytest.param(b"a: 1\n[x]", 2, 1, id="bare-flow-sequence-at-end"),
        pytest.param(b"x:\n  a: 1\n  [b]\n", 3, 3, id="nested-bare-flow-sequence"),
        pytest.param(b"a: 1\n!!keep: |+\n x\n", 2, 1, id="tagged-block-scalar"),
        pytest.param(b"a: 1\n|\n x\n: v\n", 2, 1, id="block-scalar-then-empty-key"),
        pytest.param(b"a: 1\n!t foo\nb: 2\n", 2, 1, id="tagged-plain-scalar"),
        pytest.param(b"a: 1\n&x [y]\nb: 2\n", 2, 1, id="anchored-flow-sequence"),
        pytest.param(b"a: &x 1\n*x\nb: 2\n", 2, 1, id="alias"),
        pytest.param(b"a: 1\n&x\nb: 2\n", 2, 1, id="anchor-alone"),
        pytest.param(b"a: 1\n!!str\n: v\n", 2, 1, id="tag-then-empty-key"),
        pytest.param(b"? a\nb\n", 2, 1, id="node-after-explicit-key"),
    ],
)
@pytest.mark.parametrize("option", ENTRY_PATHS)
def test_block_mapping_entry_without_colon_is_rejected(src, line, column, option):
    """Reject a node in a block mapping's key position that has no `:` of its own."""
    with pytest.raises(yamlrocks.YAMLRocksParseError) as error:
        yamlrocks.loads(src, option=option)

    assert str(error.value) == (
        f"expected ':' after mapping key at line {line}, column {column}"
    )
    assert (error.value.line, error.value.column) == (line, column)


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        pytest.param(b"a: 1\n: v\n", {"a": 1, None: "v"}, id="empty-key"),
        pytest.param(b"a: 1\n&x : v\n", {"a": 1, None: "v"}, id="anchored-empty-key"),
        pytest.param(b"a: 1\n[x]: y\n", {"a": 1, ("x",): "y"}, id="flow-key"),
        pytest.param(b"a: 1\n!t foo: y\n", {"a": 1, "foo": "y"}, id="tagged-key"),
        pytest.param(b"? a\n? b\n", {"a": None, "b": None}, id="explicit-keys"),
        pytest.param(b"? a\n: b\n", {"a": "b"}, id="explicit-key-and-value"),
        pytest.param(b"{a, [x]}\n", {"a": None, ("x",): None}, id="flow-mapping"),
    ],
)
@pytest.mark.parametrize("option", ENTRY_PATHS)
def test_block_mapping_entry_neighbours_still_load(src, expected, option):
    """Keep loading the valid entries that sit next to a missing `:`."""
    result = yamlrocks.loads(src, option=option)

    if option == yamlrocks.OPT_ROUND_TRIP:
        assert result.to_yaml() == src
        return
    assert result == expected


# -- Constructs `loads` used to read past --
#
# Each of these is invalid YAML, and PyYAML rejects every one. The old decoder
# read past them and built data nobody wrote (`{a: b c: d}` loaded as
# `{"a": "b c", None: "d"}`). The parser stops at the construct itself, and
# every path reads it: `loads`, the round-trip and annotated paths, and a file
# pulled in by `!include`.

MISSING_DASH = "a block sequence entry must start with '-'"
MISSING_COMMA = "expected ',' or the end of the flow collection"
MISPLACED_KEY = "a mapping key is not allowed here"

READ_PAST = [
    pytest.param(b'- "a"\n  "b"\n', MISSING_DASH, 2, 3, id="entry-without-dash"),
    pytest.param(b"-  e\n ::\n", MISSING_DASH, 2, 3, id="folded-entry-then-colons"),
    pytest.param(b"[&a ? b : c]\n", MISSING_COMMA, 1, 5, id="flow-entry-no-comma"),
    pytest.param(b"{a: [] ? b: c}\n", MISSING_COMMA, 1, 8, id="explicit-key-no-comma"),
    pytest.param(b"{&a ? b : c}\n", MISSING_COMMA, 1, 5, id="anchor-then-explicit-key"),
    pytest.param(b"{a: b c: d}\n", MISSING_COMMA, 1, 8, id="flow-mapping-no-comma"),
    pytest.param(b"&a ? b: c: d\n", MISPLACED_KEY, 1, 1, id="key-without-mapping"),
]


@pytest.mark.parametrize(("src", "message", "line", "column"), READ_PAST)
@pytest.mark.parametrize(
    "option",
    [
        pytest.param(0, id="default"),
        pytest.param(yamlrocks.OPT_PYYAML_COMPAT, id="pyyaml-compat"),
        pytest.param(yamlrocks.OPT_ROUND_TRIP, id="round-trip"),
        pytest.param(yamlrocks.OPT_ANNOTATED, id="annotated"),
        pytest.param(
            yamlrocks.OPT_ANNOTATED | yamlrocks.OPT_PYYAML_COMPAT,
            id="annotated-pyyaml-compat",
        ),
    ],
)
def test_construct_loads_read_past_is_rejected(src, message, line, column, option):
    """Reject an entry missing its `-` or `,`, or a key with no mapping, where it sits."""
    with pytest.raises(yamlrocks.YAMLRocksParseError) as error:
        yamlrocks.loads(src, option=option)

    assert str(error.value) == f"{message} at line {line}, column {column}"
    assert (error.value.line, error.value.column) == (line, column)


@pytest.mark.parametrize(("src", "message", "line", "column"), READ_PAST)
def test_construct_loads_all_read_past_is_rejected(src, message, line, column):
    """Reject the same constructs in `loads_all`, with the same error."""
    with pytest.raises(yamlrocks.YAMLRocksParseError) as error:
        yamlrocks.loads_all(src)

    assert str(error.value) == f"{message} at line {line}, column {column}"


@pytest.mark.parametrize(("src", "message", "line", "column"), READ_PAST)
@pytest.mark.parametrize(
    "option",
    [
        pytest.param(yamlrocks.OPT_ROUND_TRIP, id="round-trip"),
        pytest.param(yamlrocks.OPT_ANNOTATED, id="annotated"),
    ],
)
def test_construct_read_past_in_an_included_file_is_rejected(
    tmp_path, src, message, line, column, option
):
    """Reject the same constructs in a file pulled in by `!include`, at that file."""
    (tmp_path / "included.yaml").write_bytes(src)
    (tmp_path / "root.yaml").write_text("k: !include included.yaml\n")

    with pytest.raises(yamlrocks.YAMLRocksParseError) as error:
        yamlrocks.load(
            str(tmp_path / "root.yaml"), option=option | yamlrocks.OPT_INCLUDES
        )

    assert error.value.file.endswith("included.yaml")
    assert (error.value.line, error.value.column) == (line, column)
    assert message in str(error.value)


@pytest.mark.parametrize(
    ("src", "column"),
    [
        pytest.param(b"a: 1\na: {b: c d: e}\n", 11, id="flow-mapping-no-comma"),
        pytest.param(b"a: 1\na: [&x ? b : c]\n", 8, id="flow-entry-no-comma"),
    ],
)
def test_missing_comma_wins_over_the_duplicate_key_it_sits_under(src, column):
    """Report a missing `,` in a value, not the duplicate key found after reading past it."""
    with pytest.raises(yamlrocks.YAMLRocksParseError) as error:
        yamlrocks.loads(src, option=yamlrocks.OPT_DUPLICATE_KEYS_ERROR)

    assert str(error.value) == f"{MISSING_COMMA} at line 2, column {column}"


def test_missing_dash_hides_no_second_document():
    """Report the scan error, not a second document found by reading past a missing `-`."""
    src = b'- "a"\n  "b"\n---\nc: "open\n'

    with pytest.raises(yamlrocks.YAMLRocksParseError) as error:
        yamlrocks.loads(src, option=yamlrocks.OPT_PYYAML_COMPAT)

    assert str(error.value) == "unterminated double-quoted scalar at line 4, column 4"
