"""Core loading behaviour: ``yamlrocks.loads`` and ``yamlrocks.loads_all``."""

from __future__ import annotations

import pytest

import reemit
import yamlrocks


def test_simple_mapping():
    """Parse a simple single-key mapping into a dict."""
    assert yamlrocks.loads(b"key: value") == {"key": "value"}


def test_multi_key_mapping():
    """Parse a mapping with multiple keys into a dict."""
    assert yamlrocks.loads(b"a: 1\nb: 2\nc: 3") == {"a": 1, "b": 2, "c": 3}


def test_nested_mapping():
    """Parse nested mappings into nested dicts."""
    assert yamlrocks.loads(b"a:\n  b:\n    c: 1") == {"a": {"b": {"c": 1}}}


def test_block_sequence():
    """Parse a block sequence into a list."""
    assert yamlrocks.loads(b"- 1\n- 2\n- 3") == [1, 2, 3]


def test_mapping_in_sequence():
    """Parse a sequence of mappings into a list of dicts."""
    src = b"- name: alice\n  age: 30\n- name: bob\n  age: 25"
    assert yamlrocks.loads(src) == [
        {"name": "alice", "age": 30},
        {"name": "bob", "age": 25},
    ]


def test_sequence_in_mapping():
    """Parse a mapping whose value is a block sequence."""
    assert yamlrocks.loads(b"items:\n  - 1\n  - 2\n") == {"items": [1, 2]}


def test_scalar_types():
    """Resolve int, float, bool, null, and string scalar types."""
    src = b"i: 42\nf: 3.14\nb: true\nn: null\ns: hello"
    assert yamlrocks.loads(src) == {
        "i": 42,
        "f": 3.14,
        "b": True,
        "n": None,
        "s": "hello",
    }


def test_flow_mapping():
    """Parse a flow-style mapping into a dict."""
    assert yamlrocks.loads(b"{a: 1, b: 2}") == {"a": 1, "b": 2}


def test_flow_mapping_bare_keys_are_null():
    """A flow-mapping entry with a key but no `:` has a null value, and must not
    absorb the next entry as its value (`{a, b}` is two null-valued keys)."""
    assert yamlrocks.loads(b"{a, b}") == {"a": None, "b": None}
    assert yamlrocks.loads(b"{a: 1, b, c: 3}") == {"a": 1, "b": None, "c": 3}
    # Same on the round-trip path.
    assert yamlrocks.loads(b"{a, b}", option=yamlrocks.OPT_ROUND_TRIP).to_dict() == {
        "a": None,
        "b": None,
    }


def test_flow_mapping_empty_key_is_null_not_swapped():
    """An empty flow-mapping key (`{: v}`, `{? : v}`) is `{null: v}`, not swapped."""
    assert yamlrocks.loads(b"{: 1}") == {None: 1}
    assert yamlrocks.loads(b"{? : 1}") == {None: 1}
    assert yamlrocks.loads(b"{a: 1, : 2}") == {"a": 1, None: 2}
    assert yamlrocks.loads(b"{:}") == {None: None}
    assert yamlrocks.loads(b"[{: 1}]") == [{None: 1}]
    assert yamlrocks.loads(b"[: v]") == [{None: "v"}]


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (b"{&x m\n  n: v}\n", {"m n": "v"}),
        (b"{!!str m\n  n: v}\n", {"m n": "v"}),
        (b"{&x !!str m\n  n\n  : v}\n", {"m n": "v"}),
        (b"{a: 1, &x m\n  n: v, b: *x}\n", {"a": 1, "m n": "v", "b": "m n"}),
        (b"k: [{&x m\n    n: v}]\n", {"k": [{"m n": "v"}]}),
    ],
    ids=["anchor", "tag", "both-and-colon-below", "later-entry", "nested"],
)
def test_flow_mapping_plain_key_behind_properties_spans_lines(source, expected):
    """A plain flow-mapping key may run over lines behind an anchor or tag as well."""
    assert yamlrocks.loads(source) == expected
    assert yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP).to_yaml() == source


@pytest.mark.parametrize(
    ("source", "message"),
    [
        (b"[&x m\n  n: v]\n", "flow sequence pair must be on one line"),
        (b"{a: &x b\n  c: d}\n", "missing ',' between flow collection entries"),
    ],
    ids=["pair-in-a-list", "value-running-into-a-key"],
)
def test_properties_do_not_make_other_multi_line_text_a_key(source, message):
    """Behind properties a pair key in a list and a value still follow their own rules."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match=message):
        yamlrocks.loads(source)


def test_block_mapping_empty_key_is_null():
    """A block-mapping entry with an empty key (`: 1`, `:`) is `{null: ...}`."""
    assert yamlrocks.loads(b": 1") == {None: 1}
    assert yamlrocks.loads(b":") == {None: None}
    assert yamlrocks.loads(b": 1", option=yamlrocks.OPT_ANNOTATED) == {None: 1}


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        pytest.param(b"k:\n&a c: 3\n", {"k": None, "c": 3}, id="anchored-key"),
        pytest.param(b"k:\n!!str c: 3\n", {"k": None, "c": 3}, id="tagged-key"),
        pytest.param(b'k:\n&a "c": 3\n', {"k": None, "c": 3}, id="anchored-quoted-key"),
        pytest.param(
            b"k:\n&a !!str c: 3\n", {"k": None, "c": 3}, id="anchored-tagged-key"
        ),
        pytest.param(b"k:\n&a : 3\n", {"k": None, None: 3}, id="anchored-empty-key"),
        pytest.param(
            b"foo: !!str\n!!str : bar\n", {"foo": "", "": "bar"}, id="WZ62-out"
        ),
        pytest.param(
            b"a: 1\nb:\n&anchor c: 3\n", {"a": 1, "b": None, "c": 3}, id="ZWK4-out"
        ),
        pytest.param(
            b"a: 1\n? b\n&anchor c: 3\n",
            {"a": 1, "b": None, "c": 3},
            id="ZWK4-explicit",
        ),
        pytest.param(
            b"a:\n  b:\n  &x c: 1\n", {"a": {"b": None, "c": 1}}, id="nested-key"
        ),
        pytest.param(
            b"a:\n  b:\n&x c: 1\n", {"a": {"b": None}, "c": 1}, id="dedented-key"
        ),
        pytest.param(
            b"- &d :\n  &c x: 1\n", [{None: None, "x": 1}], id="sequence-item"
        ),
    ],
)
def test_property_at_key_indent_starts_the_next_key(src, expected):
    """A property at a mapping's indent after an empty value starts the next key.

    It cannot belong to the empty value, whose properties must be indented past
    its key, so it is the next implicit key's. The YAML test suite writes this
    form itself, in the expected output of its cases WZ62 and ZWK4.
    """
    assert yamlrocks.loads(src) == expected
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED) == expected
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_yaml() == src


def test_flow_sequence_single_pair_empty_key_round_trips():
    """An empty-key flow single pair (`[: v]`) survives the round-trip path.

    The round-trip composer must mirror the fast path here: the element is a
    one-entry mapping `{null: v}`, not a dropped node, and re-emitting stays
    byte-for-byte.
    """
    assert yamlrocks.loads(b"[: v]", option=yamlrocks.OPT_ANNOTATED) == [{None: "v"}]
    doc = yamlrocks.loads(b"[: v]\n", option=yamlrocks.OPT_ROUND_TRIP)
    assert yamlrocks.dumps(doc) == b"[: v]\n"


def test_flow_sequence():
    """Parse a flow-style sequence into a list."""
    assert yamlrocks.loads(b"[1, 2, 3]") == [1, 2, 3]


def test_flow_nested():
    """Parse nested flow-style collections."""
    assert yamlrocks.loads(b"{a: [1, 2], b: {c: 3}}") == {"a": [1, 2], "b": {"c": 3}}


@pytest.mark.parametrize("src", [b"[a, b}", b"[}", b"[a}", b"{a: b]", b"[[[}]]", b"{]"])
def test_mismatched_flow_brackets_are_rejected(src):
    """A `]` must close a `[` and a `}` a `{`; a mismatch is invalid YAML.

    Previously the closing indicator was accepted without checking the opener,
    so `[a, b}` silently parsed as `['a', 'b']`.
    """
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="mismatched"):
        yamlrocks.loads(src)


def test_empty_document_is_none():
    """Parse an empty document as None."""
    assert yamlrocks.loads(b"") is None


def test_bare_scalar_document():
    """Parse a bare scalar document as a string."""
    assert yamlrocks.loads(b"hello") == "hello"


def test_empty_indentless_sequence_entry_before_a_sibling_key():
    """An empty indentless `-` entry keeps its null when a sibling key follows.

    The dash sits at the mapping key's column, so dedenting to the sibling key
    `q` emits a `Key` event with no `BlockEnd` (the sequence shares the mapping's
    block level). The empty-entry detection missed `Key` and dropped the null, so
    the sequence came back empty. Pins it to `[None]`, matching the indented form
    `9:\n  -\nq:`.
    """
    src = b"9:\n-\nq:\n"
    assert yamlrocks.loads(src) == {9: [None], "q": None}
    # The round-trip composer has the same empty-entry rule and must keep the
    # entry too, so an unmodified document still re-emits byte-for-byte.
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_yaml() == src


def round_trip_option(option: int) -> int:
    """``option`` for a round-trip load, without the annotated flag it cannot take."""
    return yamlrocks.OPT_ROUND_TRIP | (option & ~yamlrocks.OPT_ANNOTATED)


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        pytest.param(
            "k:\n- a\n-\n: v\n", {"k": ["a", None], None: "v"}, id="after-an-item"
        ),
        pytest.param("k:\n-\n: v\n", {"k": [None], None: "v"}, id="only-item"),
        pytest.param(
            "k:\n-\n-\n-\n: v\n", {"k": [None, None, None], None: "v"}, id="several"
        ),
        pytest.param(
            "k:\n- a\n-  # note\n: v\n",
            {"k": ["a", None], None: "v"},
            id="commented",
        ),
        pytest.param(
            "o:\n  k:\n  - a\n  -\n  : v\n",
            {"o": {"k": ["a", None], None: "v"}},
            id="nested-mapping",
        ),
        pytest.param(
            "- k:\n  - a\n  -\n  : v\n",
            [{"k": ["a", None], None: "v"}],
            id="inside-a-sequence-item",
        ),
        pytest.param(
            "? x\n:\n- a\n-\n: v\n",
            {"x": ["a", None], None: "v"},
            id="explicit-key-value",
        ),
        pytest.param(
            "k: !!seq\n- a\n-\n: v\n", {"k": ["a", None], None: "v"}, id="tagged"
        ),
        pytest.param(
            "k:\n  - a\n  -\n: v\n", {"k": ["a", None], None: "v"}, id="indented"
        ),
        pytest.param(
            "k:\n- a\n-\nj: v\n", {"k": ["a", None], "j": "v"}, id="sibling-key"
        ),
        pytest.param(
            "k:\n- a\n-\n? x\n: v\n",
            {"k": ["a", None], "x": "v"},
            id="explicit-sibling-key",
        ),
    ],
)
@pytest.mark.parametrize(
    "option",
    [
        pytest.param(0, id="fast"),
        pytest.param(yamlrocks.OPT_ANNOTATED, id="annotated"),
        pytest.param(yamlrocks.OPT_PYYAML_COMPAT, id="pyyaml-compat"),
    ],
)
def test_empty_indentless_sequence_entry_before_an_empty_key(
    src: str, expected: object, option: int
) -> None:
    """A bare `-` right before an empty key `: v` stays a null item of its own."""
    assert yamlrocks.loads(src, option=option) == expected

    # A round-trip load returns a document, never annotated values, so the
    # two cannot be combined: the annotated case reads it as the fast one does.
    doc = yamlrocks.loads(src, option=round_trip_option(option))
    assert doc.to_dict() == expected
    assert doc.to_yaml() == src.encode()


@pytest.mark.parametrize(
    "option",
    [
        pytest.param(0, id="fast"),
        pytest.param(yamlrocks.OPT_ANNOTATED, id="annotated"),
        pytest.param(yamlrocks.OPT_PYYAML_COMPAT, id="pyyaml-compat"),
    ],
)
def test_indentless_sequence_as_explicit_key(option: int) -> None:
    """Read an indentless sequence after `?` as the key (test-suite case 6PBE)."""
    # The suite ships no `in.json` for this case (the key is a sequence), so
    # the expected value is spelled out here, from its `test.event`.
    src = "---\n?\n- a\n- b\n:\n- c\n- d\n"
    expected = {("a", "b"): ["c", "d"]}

    assert yamlrocks.loads(src, option=option) == expected

    # A round-trip load returns a document, never annotated values, so the
    # two cannot be combined: the annotated case reads it as the fast one does.
    doc = yamlrocks.loads(src, option=round_trip_option(option))
    assert doc.to_dict() == expected
    assert doc.to_yaml() == src.encode()
    # `to_yaml()` answers an unmodified document from its source, so render
    # the tree too: the key's dashes stay at the `?`'s column.
    assert reemit.emit_from_tree(doc) == src.encode()


def test_str_input_accepted():
    """Accept a str input and parse it."""
    assert yamlrocks.loads("key: value") == {"key": "value"}


def test_bytearray_input_accepted():
    """Accept a bytearray input and parse it."""
    assert yamlrocks.loads(bytearray(b"key: value")) == {"key": "value"}


def test_invalid_type_raises():
    """Raise TypeError for an unsupported input type."""
    with pytest.raises(TypeError):
        yamlrocks.loads(123)


def test_loads_all_multiple_documents():
    """Parse a multi-document stream into a list of documents."""
    docs = yamlrocks.loads_all(b"---\na: 1\n---\nb: 2")
    assert docs == [{"a": 1}, {"b": 2}]


def test_loads_all_single_document():
    """Parse a single-document stream into a one-element list."""
    assert yamlrocks.loads_all(b"a: 1\nb: 2") == [{"a": 1, "b": 2}]


def test_deeply_nested_does_not_crash():
    """Parse a deeply nested structure without crashing."""
    # Regression guard: nested structures must not trigger unbounded allocation.
    src = "a:\n" + "".join(f"{' ' * (i * 2)}n{i}:\n" for i in range(1, 20))
    src += f"{' ' * 40}leaf: 1\n"
    result = yamlrocks.loads(src.encode())
    assert isinstance(result, dict)


# -- Block sequence at the same indent as its parent mapping key ---------------


def test_sequence_value_at_mapping_key_indent():
    """A block sequence value indented level with the mapping key parses, and a
    following sibling entry is not mistaken for a key (regression: the implicit
    sequence must leave the mapping's BlockEnd for the mapping to consume)."""
    src = (
        b"tasks:\n"
        b"  - name: files\n"
        b"    value:\n"
        b"    - a\n"
        b"    - b\n"
        b"  - name: expr\n"
        b"    value: x\n"
    )
    assert yamlrocks.loads(src) == {
        "tasks": [
            {"name": "files", "value": ["a", "b"]},
            {"name": "expr", "value": "x"},
        ]
    }


def test_nested_same_indent_sequence_round_trips():
    """The same structure round-trips byte-for-byte through OPT_ROUND_TRIP."""
    src = b"a:\n  k:\n  - 1\n  - 2\nb: 3\n"
    doc = yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP)
    assert doc.to_yaml() == src
    assert yamlrocks.loads(src) == {"a": {"k": [1, 2]}, "b": 3}


# -- Reserved indicators (@ and `) cannot start a plain scalar -----------------


@pytest.mark.parametrize("ch", ["@", "`"])
def test_reserved_indicator_cannot_start_plain_scalar(ch):
    """`@` and backtick are reserved; a leading one is a scan error (like PyYAML)."""
    with pytest.raises(yamlrocks.YAMLRocksParseError, match="reserved indicator"):
        yamlrocks.loads(f"{ch}: value\n".encode())


@pytest.mark.parametrize("ch", ["@", "`"])
def test_reserved_indicator_in_flow_context(ch):
    """The rejection applies in flow context too."""
    with pytest.raises(yamlrocks.YAMLRocksParseError, match="reserved indicator"):
        yamlrocks.loads(f"[{ch}foo]\n".encode())


@pytest.mark.parametrize("ch", ["|", ">"])
@pytest.mark.parametrize(
    "source",
    [
        pytest.param("[{ch}text]\n", id="in-a-flow-list"),
        pytest.param("[{ch}]\n", id="alone"),
        pytest.param("[a, {ch}text]\n", id="second-item"),
        pytest.param("{{key: {ch}text}}\n", id="flow-mapping-value"),
        pytest.param("{{{ch}key: 1}}\n", id="flow-mapping-key"),
        pytest.param("key: [{ch}\n    text, 5]\n", id="with-text-on-the-next-line"),
    ],
)
@pytest.mark.parametrize("option", [0, yamlrocks.OPT_ROUND_TRIP])
def test_block_scalar_indicator_cannot_start_a_text_in_a_flow_collection(
    ch, source, option
):
    """`|` and `>` open a block scalar, so unquoted they start no text in a flow collection."""
    with pytest.raises(
        yamlrocks.YAMLRocksParseError, match="cannot start a plain scalar in a flow"
    ):
        yamlrocks.loads(source.format(ch=ch).encode(), option=option)


def test_block_scalar_indicator_in_flow_is_fine_quoted_or_inside_a_text():
    """Quoted, or past the first character, `|` and `>` are text in a flow collection."""
    assert yamlrocks.loads(b"['|a', \">\", a|b, a>b, a |, ->]") == [
        "|a",
        ">",
        "a|b",
        "a>b",
        "a |",
        "->",
    ]


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param("{? , b: 1}", {None: None, "b": 1}, id="question-mark"),
        pytest.param("{: , b: 1}", {None: None, "b": 1}, id="colon"),
        pytest.param("{? : , b: 1}", {None: None, "b": 1}, id="both"),
        pytest.param("{a: 1, : ,}", {"a": 1, None: None}, id="trailing-comma"),
        pytest.param("{\n  : ,\n  # note\n}", {None: None}, id="over-lines"),
        pytest.param("[? , a]", [{None: None}, "a"], id="question-mark-in-list"),
        pytest.param("[: , a]", [{None: None}, "a"], id="colon-in-list"),
    ],
)
def test_a_comma_follows_a_flow_entry_without_key_and_value(source, expected):
    """A bare `?` or `:` in a flow collection is an entry, so a comma can follow it."""
    assert yamlrocks.loads(source) == expected

    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    assert doc.to_dict() == expected
    assert doc.to_yaml() == source.encode()


@pytest.mark.parametrize("source", ["[? , , a]", "{: , , a}", "[, ?]", "{? ,, }"])
def test_a_second_comma_behind_an_empty_flow_entry_is_refused(source):
    """A comma with no entry in front of it is still an error behind a bare `?` or `:`."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="empty flow entry"):
        yamlrocks.loads(source)


def test_an_empty_key_set_in_a_flow_mapping_reads_back():
    """A key without text set in front of another flow entry is written so it loads."""
    doc = yamlrocks.loads(
        b"k: {\n  # note\n  ? ,\n  b: 1\n  }\n", option=yamlrocks.OPT_ROUND_TRIP
    )
    doc["k"]["c"] = 2

    assert yamlrocks.loads(doc.to_yaml()) == {"k": {None: None, "b": 1, "c": 2}}


def test_a_copied_flow_text_reads_back_in_a_block_collection():
    """A text copied out of a flow list to a key stays that text, not a block scalar."""
    doc = yamlrocks.loads(b"z: ['|', a\n    b]\n", option=yamlrocks.OPT_ROUND_TRIP)

    doc["first"] = doc.node["z"][0]
    doc["second"] = doc.node["z"][1]

    assert yamlrocks.loads(doc.to_yaml()) == {
        "z": ["|", "a b"],
        "first": "|",
        "second": "a b",
    }


def test_reserved_indicator_allowed_mid_scalar_and_quoted():
    """`@`/backtick are fine inside a scalar or when quoted."""
    assert yamlrocks.loads(b"email: foo@bar.com") == {"email": "foo@bar.com"}
    assert yamlrocks.loads(b'k: "@v"') == {"k": "@v"}
    assert yamlrocks.loads(b"k: a`b") == {"k": "a`b"}


# -- Collection (complex) mapping keys convert to a hashable Python key --------

# A mapping or sequence used as a mapping key cannot be a Python dict key as-is.
# Rather than rejecting such valid YAML, YAMLRocks renders the key as its hashable
# counterpart: a sequence becomes a tuple, a mapping a tuple of (key, value)
# pairs (order-preserving, so it survives a dumps/loads round-trip). Annotated
# mode does the same, so the two paths agree.


@pytest.mark.parametrize(
    "option",
    [None, yamlrocks.OPT_ANNOTATED],
    ids=["fast", "annotated"],
)
def test_sequence_key_becomes_a_tuple(option):
    """A sequence used as a mapping key resolves to a tuple key on both paths."""
    data = yamlrocks.loads(b"[1, 2]: value\n", option=option)
    assert data == {(1, 2): "value"}


@pytest.mark.parametrize(
    "option",
    [None, yamlrocks.OPT_ANNOTATED],
    ids=["fast", "annotated"],
)
def test_mapping_key_becomes_a_tuple(option):
    """A mapping used as a mapping key resolves to a tuple-of-pairs key on both
    paths (a tuple, not a frozenset, so it round-trips through dumps)."""
    data = yamlrocks.loads(b"? {a: 1}\n: value\n", option=option)
    assert data == {(("a", 1),): "value"}


def test_collection_key_agrees_between_fast_and_annotated():
    """The hashable key is identical whether or not OPT_ANNOTATED is set."""
    src = b"[1, 2]: x\n? {a: 1}\n: y\n"
    assert yamlrocks.loads(src) == yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED)


@pytest.mark.parametrize(
    "src",
    [
        b"{a: 1}: v\n",  # mapping key
        b"[1, 2]: v\n",  # sequence key
        b"{a: 1, b: 2}: v\n",  # multi-entry mapping key
        b"? {x: {y: 1}}\n: v\n",  # nested mapping key
    ],
)
def test_complex_key_survives_a_dumps_loads_round_trip(src):
    """A collection mapping key round-trips through dumps: the tuple-of-pairs
    representation re-serializes and reloads to an equal value (a frozenset would
    re-serialize as a sequence and reload as a different type)."""
    data = yamlrocks.loads(src)
    assert yamlrocks.loads(yamlrocks.dumps(data)) == data


# -- OPT_REJECT_COMPLEX_KEYS: opt into rejecting a complex key -----------------
# Off by default (accept-and-convert is the spec-compliant default). With the
# flag, a collection used as a mapping key raises YAMLRocksComplexKeyError with a
# location, so a scalar-keyed consumer can catch the common unquoted-template typo
# early. Scope A: both sequence and mapping keys are rejected.

REJECT = yamlrocks.OPT_REJECT_COMPLEX_KEYS


@pytest.mark.parametrize(
    "src",
    [
        b"{a: 1}: b\n",  # flow mapping key
        b"[1, 2]: b\n",  # flow sequence key (scope A: rejected too)
        b"? {a: 1}\n: v\n",  # explicit mapping key
        b"? [1, 2]\n: v\n",  # explicit sequence key
        b"[{a: 1}: v]\n",  # single-pair flow entry
        b"v: {{ x }}\n",  # the unquoted-template typo (a mapping key)
    ],
)
def test_complex_key_rejected_with_the_flag(src):
    """A complex key raises YAMLRocksComplexKeyError under the flag."""
    with pytest.raises(yamlrocks.YAMLRocksComplexKeyError):
        yamlrocks.loads(src, option=REJECT)


def test_complex_key_error_is_located_and_a_decode_error():
    """The error carries line/column and is a YAMLRocksDecodeError/ValueError."""
    with pytest.raises(yamlrocks.YAMLRocksComplexKeyError) as err:
        yamlrocks.loads(b"a: 1\n{x: 1}: 2\n", option=REJECT)
    assert isinstance(err.value, yamlrocks.YAMLRocksDecodeError)
    assert isinstance(err.value, ValueError)
    assert err.value.line == 2 and err.value.column == 1


def test_reject_flag_works_on_annotated_and_tag_paths():
    """The rejection fires on the annotated and tag-resolving paths too."""
    for option in (
        REJECT | yamlrocks.OPT_ANNOTATED,
        REJECT | yamlrocks.OPT_PASSTHROUGH_TAG,
    ):
        with pytest.raises(yamlrocks.YAMLRocksComplexKeyError):
            yamlrocks.loads(b"{a: 1}: b\n", option=option)


@pytest.mark.parametrize(
    ("src", "line", "column"),
    [
        (b"a: &a [1]\n? *a\n: v\n", 2, 1),  # an alias to a sequence
        (b"a: &a [1]\n? *a\n: &a 1\n", 2, 1),  # the anchor redefined after it
        (b"[&x {a: 1}: v]\n", 1, 2),  # reported at the key's anchor
        (b"!!map {a: 1}: v\n", 1, 1),  # a core tag keeps it a mapping
        (b"!t {a: 1}: v\n", 1, 1),  # so does a custom tag
        (b"a: &a !t [1]\n? *a\n: v\n", 2, 1),  # and an alias to a tagged one
        (b"ok: 1\n---\n{a: 1}: v\n", 3, 1),  # in a later document
    ],
)
def test_reject_flag_on_annotated_path_matches_loads(src, line, column, tmp_path):
    """The annotated path rejects the complex keys loads rejects, at the same place."""
    for option in (
        REJECT,
        REJECT | yamlrocks.OPT_ANNOTATED,
        REJECT | yamlrocks.OPT_SECRETS,
    ):
        include_dir = tmp_path if option & yamlrocks.OPT_SECRETS else None
        with pytest.raises(yamlrocks.YAMLRocksComplexKeyError) as err:
            yamlrocks.loads(src, option=option, include_dir=include_dir)
        assert (err.value.line, err.value.column, err.value.file) == (
            line,
            column,
            None,
        )


@pytest.mark.parametrize(
    "src",
    [
        b"!t k: v\n",  # a custom tag on a scalar keeps it a scalar
        b"a: &a !t 1\n? *a\n: v\n",  # so does an alias to one
        b"a: &a 1\n? *a\n: &a [1]\n",  # the alias read a scalar
    ],
)
def test_reject_flag_on_annotated_path_lets_through_what_loads_does(src):
    """Keys loads lets through under the flag are not rejected on the annotated path."""

    def name_the_tag(tag, value):
        return tag

    for option in (REJECT, REJECT | yamlrocks.OPT_ANNOTATED):
        assert yamlrocks.loads(src, option=option, tag_handler=name_the_tag)


def test_reject_flag_on_a_tag_path_reports_a_root_error_like_loads(tmp_path):
    """A malformed root on a tag-resolving load with the flag carries no file, as with loads."""
    option = REJECT | yamlrocks.OPT_SECRETS
    with pytest.raises(yamlrocks.YAMLRocksParseError) as err:
        yamlrocks.loads(b"a: *missing\n", option=option, include_dir=tmp_path)
    assert str(err.value) == "unknown alias: *missing at line 1, column 4"
    assert err.value.file is None


def test_reject_flag_leaves_scalar_keys_alone():
    """Scalar keys (incl. an embedded template) are unaffected by the flag."""
    assert yamlrocks.loads(b"k: v\n", option=REJECT) == {"k": "v"}
    # An embedded template starts with a normal char, so it is a plain scalar key.
    assert yamlrocks.loads(b"a_{{ x }}_b: v\n", option=REJECT) == {"a_{{ x }}_b": "v"}


def test_complex_key_converts_without_the_flag():
    """Without the flag the default convert-to-hashable behavior is unchanged."""
    assert yamlrocks.loads(b"{a: 1}: b\n") == {(("a", 1),): "b"}
    assert yamlrocks.loads(b"v: {{ x }}\n") == {"v": {(("x", None),): None}}


# -- loads_all: trailing/empty documents and annotated multi-doc ---------------


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        (b"only: x\n---\n", [{"only": "x"}, None]),
        (b"---\n", [None]),
        (b"a: 1\n---\nb: 2\n", [{"a": 1}, {"b": 2}]),
        (b"---\na: 1\n---\n", [{"a": 1}, None]),
        (b"---\n---\n", [None, None]),
        (b"", []),
        (b"a: 1\n", [{"a": 1}]),
    ],
)
def test_loads_all_document_count_matches_pyyaml(src, expected):
    """An explicit `---` yields a document even when empty (PyYAML semantics),
    so a trailing `---` is a distinct null document, not dropped."""
    assert list(yamlrocks.loads_all(src)) == expected


def test_loads_all_honors_annotated():
    """loads_all annotates each document when OPT_ANNOTATED is set."""
    docs = yamlrocks.loads_all(b"a: 1\n---\nb: 2\n", option=yamlrocks.OPT_ANNOTATED)
    assert [dict(d) for d in docs] == [{"a": 1}, {"b": 2}]
    assert all(isinstance(d, yamlrocks.YAMLRocksAnnotatedDict) for d in docs)
    assert docs[0].__line__ == 1
    assert docs[1].__line__ == 3


def test_loads_all_annotated_keeps_trailing_empty_doc():
    """The trailing empty document survives as None in annotated mode too."""
    docs = yamlrocks.loads_all(b"only: x\n---\n", option=yamlrocks.OPT_ANNOTATED)
    assert len(docs) == 2
    assert isinstance(docs[0], yamlrocks.YAMLRocksAnnotatedDict)
    assert docs[1] is None


@pytest.mark.parametrize(
    "option",
    [
        yamlrocks.OPT_INCLUDES,
        yamlrocks.OPT_SECRETS,
        yamlrocks.OPT_ENV_VAR,
    ],
)
def test_loads_all_rejects_unsupported_options(option):
    """loads_all rejects options it cannot honor rather than silently ignoring.

    It has no include_dir parameter and returns a list, so include/secret/env-var
    resolution are errors, not no-ops.
    """
    with pytest.raises(ValueError, match="loads_all"):
        yamlrocks.loads_all(b"a: 1\n", option=option)


# -- `---`/`...` are document markers only at column 0 -------------------------
# An indented `---`/`...` is ordinary plain-scalar content (a mapping value or a
# sequence item), not a document marker. Treating it as a marker silently turned
# the value into None and could swallow following keys; the spec and PyYAML both
# read it as the literal string. Regression test for that fast-path bug.


@pytest.mark.parametrize("marker", ["...", "---"])
def test_indented_marker_is_a_plain_scalar_value(marker):
    """An indented `---`/`...` as a mapping value is the literal string.

    The scanner is shared with the round-trip path, so pin both: the fast path
    decodes the string, and round-trip re-emits byte-for-byte.
    """
    src = f"top: {marker}\n".encode()
    assert yamlrocks.loads(src) == {"top": marker}
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_yaml() == src


@pytest.mark.parametrize("marker", ["...", "---"])
def test_indented_marker_does_not_swallow_following_keys(marker):
    """A `...`/`---` value must not end the document and drop later keys."""
    src = f"m:\n  n: {marker}\n  o: 2\n".encode()
    assert yamlrocks.loads(src) == {"m": {"n": marker, "o": 2}}
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_yaml() == src


@pytest.mark.parametrize("marker", ["...", "---"])
def test_indented_marker_as_sequence_item(marker):
    """An indented `---`/`...` sequence item is the literal string, not a marker."""
    src = f"a:\n  - {marker}\n  - b\n".encode()
    assert yamlrocks.loads(src) == {"a": [marker, "b"]}
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_yaml() == src


def test_column_zero_markers_still_delimit_documents():
    """The fix must not stop real column-0 markers from delimiting documents."""
    assert yamlrocks.loads_all(b"---\nx\n...\n---\ny\n") == ["x", "y"]


# -- Non-printable input is rejected (YAML 1.2 c-printable, like PyYAML) --------
# Raw C0/C1 control characters, DEL, and the U+FFFE/U+FFFF non-characters are
# ill-formed input; a conformant parser must refuse them, PyYAML does too. This
# is distinct from an *escaped* control in a double-quoted scalar, which is
# produced from an escape sequence and stays valid (see below).


@pytest.mark.parametrize(
    "cp",
    [
        0x00,
        0x01,
        0x08,
        0x0B,
        0x0C,
        0x0E,
        0x1F,
        0x7F,
        0x80,
        0x84,
        0x86,
        0x9F,
        0xFFFE,
        0xFFFF,
    ],
)
def test_raw_control_character_is_rejected(cp):
    """A raw non-printable character anywhere in the stream is rejected."""
    src = f"a: x{chr(cp)}y\n".encode()
    with pytest.raises(
        yamlrocks.YAMLRocksParseError, match="disallowed control character"
    ):
        yamlrocks.loads(src)
    # Every load path shares the scanner, so round-trip must refuse it too.
    with pytest.raises(yamlrocks.YAMLRocksParseError):
        yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP)


@pytest.mark.parametrize("cp", [0x09, 0x85, 0xA0, 0x263A])
def test_printable_character_is_accepted(cp):
    """Tab, NEL, NBSP, and ordinary Unicode stay valid content: the printable
    set must not be over-tightened. (LF/CR are line breaks, exercised
    throughout the suite.)"""
    yamlrocks.loads(f'a: "x{chr(cp)}y"\n'.encode())


def test_escaped_control_in_double_quotes_stays_valid():
    """An escaped control (not a raw byte) is legal and yields the control char;
    the raw-byte rejection must not touch escape handling."""
    assert yamlrocks.loads(rb'a: "\0\t\x1b"')["a"] == "\x00\t\x1b"


def test_control_character_error_points_at_the_character():
    """The rejection reports the offending character's line and column."""
    with pytest.raises(yamlrocks.YAMLRocksParseError) as exc:
        yamlrocks.loads(b"a: b\nc: x\x01y\n")
    assert (exc.value.line, exc.value.column) == (2, 5)


# -- A tag on an empty block-sequence entry is an empty node, not a nest --------
# `- !!str` followed by a sibling `-` is an empty (tagged) scalar entry, and the
# next `-` is a sibling of the same sequence, not a nested sequence the tag
# absorbs. The scanner emits one BlockSequenceStart; there is no nested one, so
# nesting the siblings was wrong. Distinct from an indentless sequence in a
# mapping-value position (`k:\n- a`), which must still nest under the key.


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        (b"- !!str\n- x\n", ["", "x"]),
        (b"- !!str\n- a\n- b\n", ["", "a", "b"]),
        (b"- !!null\n- x\n", [None, "x"]),
        (b"-\n- y\n", [None, "y"]),  # the untagged form was always correct
        # YAML test suite FH7J, which ships only an event stream (no in.json), so
        # its value went unchecked by the compliance harness.
        (
            b"- !!str\n-\n  !!null : a\n  b: !!str\n- !!str : !!null\n",
            ["", {None: "a", "b": ""}, {"": None}],
        ),
    ],
)
def test_tagged_empty_sequence_entry_is_a_sibling_not_a_nest(src, expected):
    """A tag on an empty `-` entry yields an empty node; the next `-` is a
    sibling, on the fast path."""
    assert yamlrocks.loads(src) == expected


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        (b"k:\n- a\n- b\n", {"k": ["a", "b"]}),
        (b"k: !!seq\n- a\n- b\n", {"k": ["a", "b"]}),
    ],
)
def test_indentless_sequence_as_mapping_value_still_nests(src, expected):
    """A block sequence at the key's own indent is still the key's value: the
    fix must not turn an indentless value sequence into siblings."""
    assert yamlrocks.loads(src) == expected


def test_tagged_empty_sequence_entry_round_trips_and_keeps_structure():
    """The round-trip and annotated paths share the composer, so pin the
    structure there too: re-emit byte-for-byte, and the sequence has the empty
    entry plus its sibling rather than a spurious nested sequence."""
    src = b"- !!str\n- x\n"
    assert yamlrocks.loads(src, option=yamlrocks.OPT_ROUND_TRIP).to_yaml() == src
    annotated = yamlrocks.loads(src, option=yamlrocks.OPT_ANNOTATED)
    assert len(annotated) == 2
    assert annotated[1] == "x"


@pytest.mark.parametrize(
    "option", [0, yamlrocks.OPT_ROUND_TRIP, yamlrocks.OPT_ANNOTATED]
)
def test_a_flow_collection_reads_the_same_after_an_earlier_one(option):
    """A `:y` in a flow sequence stays a string when a flow collection came before."""
    alone = yamlrocks.loads("b: [:y]\n", option=option)
    after = yamlrocks.loads("a: [x]\nb: [:y]\n", option=option)

    if option == yamlrocks.OPT_ROUND_TRIP:
        alone, after = alone.to_dict(), after.to_dict()

    assert alone == {"b": [":y"]}
    assert after == {"a": ["x"], "b": [":y"]}
