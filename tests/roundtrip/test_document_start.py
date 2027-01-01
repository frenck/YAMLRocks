"""Document-level presentation metadata."""

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP


@pytest.mark.parametrize("prefix", ["", "# header\n", "\ufeff", "%YAML 1.2\n"])
def test_explicit_start(prefix):
    """The parsed flag handles comments, BOMs, and YAML directives."""
    source = (prefix + "---\nkey: value\n").encode()
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    assert doc.explicit_start is True
    assert doc.to_yaml() == source
    doc["key"] = "changed"
    assert doc.explicit_start is True


def test_implicit_start():
    """An implicit document stays implicit, even if a scalar contains dashes."""
    doc = yamlrocks.loads(b"# header\nkey: '---'\n", option=yamlrocks.OPT_ROUND_TRIP)
    assert doc.explicit_start is False
    doc["key"] = "changed"
    assert doc.explicit_start is False


def test_empty_input_has_no_explicit_start():
    """A document wrapper with no root reports no start marker."""
    assert not yamlrocks.loads(b"", option=yamlrocks.OPT_ROUND_TRIP).explicit_start


#: Documents with something behind a `---`, on its line.
MARKER_LINES = [
    # Content.
    pytest.param(b"--- text\n", id="plain"),
    pytest.param(b"---  text\n", id="two-spaces"),
    pytest.param(b"---\ttext\n", id="tab"),
    pytest.param(b"--- text", id="no-final-line-break"),
    pytest.param(b"--- text  \n", id="blanks-at-the-end"),
    pytest.param(b"--- text  # c\n", id="comment-behind-the-content"),
    pytest.param(b"--- %x\n", id="percent-sign"),
    pytest.param(b"--- null\n", id="null"),
    pytest.param(b"--- 'q'\n", id="single-quoted"),
    pytest.param(b'--- "a\n  b"\n', id="double-quoted-lines"),
    pytest.param(b"--- a\nb\n", id="plain-lines"),
    pytest.param(b"--- [1, 2]\n", id="flow-list"),
    pytest.param(b"--- {a: 1,\n  b: 2}\n", id="flow-mapping-lines"),
    # A block scalar, whose header is on the line.
    pytest.param(b"--- |\n  t\n", id="literal"),
    pytest.param(b"--- >-\n  t\n  u\n", id="folded"),
    pytest.param(b"--- >\nt\nu\n", id="text-in-column-zero"),
    pytest.param(b"--- |+ # h\n  t\n\n", id="commented-header"),
    pytest.param(b"--- |1-", id="header-alone"),
    # An anchor and tag in front of the content.
    pytest.param(b"--- !t text\n", id="tag-and-content"),
    pytest.param(b"---  &x  !t  text  # c\n", id="spaced-properties-and-content"),
    pytest.param(b"--- &x |\n  t\n", id="anchor-and-literal"),
    pytest.param(b"--- !t\n", id="tag-alone"),
    pytest.param(b"--- !t &x  \n", id="properties-alone-and-blanks"),
    pytest.param(b"--- !t  # c\n", id="tag-alone-and-comment"),
    # An anchor and tag, with the content below.
    pytest.param(b"--- !t\na: 1\n", id="tag-above-a-mapping"),
    pytest.param(b"--- &x\n- a\n", id="anchor-above-a-list"),
    pytest.param(b"---  &x  !t  \n  a: 1\n", id="spaced-properties-above-a-mapping"),
    pytest.param(b"--- !!str\nd\ne\n", id="tag-above-a-text"),
    pytest.param(b"--- !t\n|\n  t\n", id="tag-above-a-literal"),
    pytest.param(b"--- !t\n\n  \na: 1\n", id="blank-lines-below-a-tag"),
    pytest.param(b"--- !t\n  # c\n- a\n", id="comment-line-below-a-tag"),
    pytest.param(b"--- !t\n\n# c\n\ntext\n", id="all-below-a-tag"),
    # A comment, with the document below.
    pytest.param(b"--- # c\na: 1\n", id="comment-above-a-mapping"),
    pytest.param(b"---\t#c  \ntext\n", id="comment-above-a-text"),
    pytest.param(b"--- # c\n\n# d\n!t\na: 1\n", id="comments-above-a-tag"),
    pytest.param(b"--- !t # c\na: 1\n", id="comment-behind-a-tag"),
    pytest.param(b"---  !t\t # c\n\n  # d\ntext\n", id="tab-in-front-of-the-comment"),
    # Around the document.
    pytest.param(b"\xef\xbb\xbf--- text\n", id="byte-order-mark"),
    pytest.param(b"# h\n\n--- text\n# f\n", id="comments-around"),
    pytest.param(b"%YAML 1.2\n--- text\n...\n", id="directive-and-end-marker"),
    pytest.param(
        b"a: 1\n--- text\n\n--- |\n  t\n--- !t # c\nb: 1\n...\n--- # d\n- 1\n",
        id="stream",
    ),
]


@pytest.mark.parametrize("source", MARKER_LINES)
@pytest.mark.parametrize(
    "line_break", [b"\n", b"\r\n", b"\r"], ids=["lf", "crlf", "cr"]
)
def test_a_rebuild_keeps_what_is_on_the_marker_line(source, line_break):
    """What stands behind a `---` is rebuilt there, with the blanks around it."""
    source = source.replace(b"\n", line_break)

    assert reemit.emit_from_tree(yamlrocks.loads(source, option=RT)) == source


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            b"--- !t\n&x\na: 1\n", b"--- !t &x\na: 1\n", id="properties-on-two-lines"
        ),
        pytest.param(
            b"--- # c\n!t\n# d\na: 1\n",
            b"--- # c\n# d\n!t\na: 1\n",
            id="comment-below-a-tag-below-a-comment",
        ),
        pytest.param(
            b"--- [ # c\n  1 ] # d\n",
            b"--- [\n    # c\n    1\n  ] # d\n",
            id="comment-behind-a-bracket",
        ),
        pytest.param(
            b"--- [ # c\n  ] # d\n",
            b"---\n# c\n[] # d\n",
            id="comment-in-empty-brackets",
        ),
    ],
)
def test_what_a_rebuild_moves_around_the_marker_line(source, expected):
    """A layout that has no record is written in one that holds the same data."""
    rebuilt = reemit.emit_from_tree(yamlrocks.loads(source, option=RT))

    assert rebuilt == expected
    assert reemit.data_of(rebuilt) == reemit.data_of(source)
    assert reemit.emit_from_tree(yamlrocks.loads(rebuilt, option=RT)) == rebuilt


def set_on_root(**attributes):
    """An edit that sets these attributes of the root, in order."""

    def edit(doc):
        for name, value in attributes.items():
            setattr(doc.node, name, value)

    return edit


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        # Another value in the place of content.
        pytest.param(
            b"---  text # c\n", set_on_root(value="new"), b"---  new # c\n", id="text"
        ),
        pytest.param(
            b"--- text\n", set_on_root(value="- a"), b'--- "- a"\n', id="text-to-quote"
        ),
        pytest.param(
            b"--- text # c\n",
            set_on_root(value="a\nb"),
            b"--- |- # c\n  a\n  b\n",
            id="text-to-lines",
        ),
        pytest.param(
            b"--- |\n  t\n",
            set_on_root(value=None),
            b"--- null\n",
            id="literal-to-null",
        ),
        pytest.param(
            b"--- text\n",
            set_on_root(value={"a": 1}),
            b"---\na: 1\n",
            id="to-a-mapping",
        ),
        pytest.param(
            b"--- [1]\n", set_on_root(value=[2]), b"---\n- 2\n", id="to-a-list"
        ),
        pytest.param(
            b"--- !t text\n",
            set_on_root(value={"a": 1}),
            b"--- !t\na: 1\n",
            id="tagged-to-a-mapping",
        ),
        pytest.param(
            b"--- text\n", set_on_root(value={}), b"--- {}\n", id="to-an-empty-mapping"
        ),
        # Another value below an anchor, a tag or a comment.
        pytest.param(
            b"--- !t # c\na: 1\n",
            set_on_root(value="new"),
            b"--- !t # c\nnew\n",
            id="below-a-commented-tag",
        ),
        pytest.param(
            b"--- !t\n\na: 1\n", set_on_root(value=None), b"--- !t\n", id="tag-to-null"
        ),
        pytest.param(
            b"--- !t # c\na: 1\n",
            set_on_root(value=None),
            b"--- # c\n!t\n",
            id="commented-tag-to-null",
        ),
        pytest.param(
            b"--- # c\na: 1\n",
            set_on_root(value=[1]),
            b"--- # c\n- 1\n",
            id="below-a-comment",
        ),
        pytest.param(
            b"--- !t\n", set_on_root(value="new"), b"--- !t new\n", id="behind-a-tag"
        ),
        # The anchor and tag.
        pytest.param(
            b"--- text\n", set_on_root(tag="!t"), b"--- !t text\n", id="add-tag"
        ),
        pytest.param(
            b"--- !t text\n", set_on_root(tag=None), b"--- text\n", id="remove-tag"
        ),
        pytest.param(
            b"--- !t\na: 1\n",
            set_on_root(anchor="x"),
            b"--- !t &x\na: 1\n",
            id="add-anchor-above-content",
        ),
        pytest.param(
            b"--- !t\na: 1\n",
            set_on_root(tag=None),
            b"---\na: 1\n",
            id="remove-tag-above",
        ),
        pytest.param(
            b"--- !t # c\na: 1\n",
            set_on_root(tag=None),
            b"--- # c\na: 1\n",
            id="remove-commented-tag",
        ),
        pytest.param(
            b"--- # c\na: 1\n",
            set_on_root(tag="!t"),
            b"--- # c\n!t\na: 1\n",
            id="add-tag-below-a-comment",
        ),
        pytest.param(
            b"---\na: 1\n", set_on_root(tag="!t"), b"---\n!t\na: 1\n", id="bare-marker"
        ),
        # Comments.
        pytest.param(
            b"--- text\n",
            set_on_root(comment_before="n"),
            b"---\n# n\ntext\n",
            id="comment-above-content",
        ),
        pytest.param(
            b"--- !t\na: 1\n",
            set_on_root(comment_before="n"),
            b"--- !t\n# n\na: 1\n",
            id="comment-below-a-tag",
        ),
        pytest.param(
            b"--- !t\n",
            set_on_root(comment_before="n"),
            b"---\n# n\n!t\n",
            id="comment-above-a-lone-tag",
        ),
        pytest.param(
            b"--- # c\na: 1\n",
            set_on_root(comment_before="n"),
            b"---\n# n\na: 1\n",
            id="other-comment",
        ),
        pytest.param(
            b"--- # c\n\na: 1\n",
            set_on_root(comment_before=None),
            b"---\na: 1\n",
            id="clear-comment",
        ),
        pytest.param(
            b"--- !t  # c\na: 1\n",
            set_on_root(comment_before=None),
            b"--- !t\na: 1\n",
            id="clear-comment-behind-a-tag",
        ),
        pytest.param(
            b"--- |\n  t\n",
            set_on_root(comment="n", comment_after="f"),
            b"--- | # n\n  t\n# f\n",
            id="comments-of-a-literal",
        ),
        pytest.param(
            b"--- text\n",
            set_on_root(comment=None),
            b"--- text\n",
            id="nothing-to-clear",
        ),
        # The style.
        pytest.param(
            b"--- text\n", set_on_root(style="double"), b'--- "text"\n', id="quotes"
        ),
        pytest.param(
            b"--- text\n",
            set_on_root(style="literal"),
            b"--- |-\n  text\n",
            id="literal",
        ),
        pytest.param(
            b"--- &x [1]\n", set_on_root(style="block"), b"--- &x\n- 1\n", id="block"
        ),
    ],
)
def test_an_edit_of_the_root_on_the_marker_line(source, edit, expected):
    """An edited root stays on the line of its `---` only where that is valid."""
    doc = yamlrocks.loads(source, option=RT)
    edit(doc)

    output = reemit.emit_both_ways(doc)
    assert output == expected

    again = yamlrocks.loads(output, option=RT)
    assert again.to_dict() == doc.to_dict()
    assert reemit.emit_from_tree(again) == output


@pytest.mark.parametrize("lines", ["d", None])
def test_a_comment_set_back_returns_to_the_marker_line(lines):
    """A comment behind a `---` that is set again as it was goes back there."""
    source = b"--- # c\n\n- 1\n"
    doc = yamlrocks.loads(source, option=RT)
    doc.node.comment_before = lines
    doc.node.comment_before = "c"

    assert reemit.emit_both_ways(doc) == source


def delete_first(doc):
    """Delete the first document."""
    del doc[0]


def replace_second(doc):
    """Put a text in the place of the second document."""
    doc[1] = "new"


def copy_first_over_second(doc):
    """Put a copy of the first root in the place of the second document."""
    doc[1] = doc[0].node


def copy_value_over_second(doc):
    """Put a copy of a value of the first document in the place of the second."""
    doc[1] = doc[0].node["a"]


def copy_second_into_first(doc):
    """Put a copy of the second root in the first document."""
    doc[0]["b"] = doc[1].node


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            b"a: 1\n--- text\n--- # c\n- 1\n",
            delete_first,
            b"--- text\n--- # c\n- 1\n",
            id="delete-above",
        ),
        pytest.param(
            b"--- text\n--- !t\na: 1\n",
            delete_first,
            b"--- !t\na: 1\n",
            id="delete-first",
        ),
        pytest.param(
            b"a: 1\n---  text\n", replace_second, b"a: 1\n---  new\n", id="replace"
        ),
        pytest.param(
            b"a: 1\n--- !t # c\n- 1\n",
            replace_second,
            b"a: 1\n---\nnew\n",
            id="replace-all",
        ),
        pytest.param(
            b"--- &x\na: 1\n--- text\n",
            copy_first_over_second,
            b"--- &x\na: 1\n---\na: 1\n",
            id="collection-over-content",
        ),
        pytest.param(
            b"--- # c\na: [1]\n--- text\n",
            copy_value_over_second,
            b"--- # c\na: [1]\n--- [1]\n",
            id="flow-list-over-content",
        ),
        pytest.param(
            b"a: 1\n--- !t\nc: 1\n",
            copy_second_into_first,
            b"a: 1\nb: !t\n  c: 1\n--- !t\nc: 1\n",
            id="root-into-a-mapping",
        ),
    ],
)
def test_an_edit_of_a_stream_around_marker_lines(source, edit, expected):
    """What is on the line of a `---` belongs to that document, not to its value."""
    doc = yamlrocks.loads(source, option=RT)
    edit(doc)

    output = reemit.emit_both_ways(doc)
    assert output == expected

    again = yamlrocks.loads(output, option=RT)
    assert again.to_dict() == doc.to_dict()
    assert reemit.emit_from_tree(again) == output


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(b"--- !include x.yaml\n", b"---\n!include x.yaml\n", id="content"),
        pytest.param(
            b"--- # c\n!include x.yaml\n", b"---\n# c\n!include x.yaml\n", id="comment"
        ),
    ],
)
def test_an_include_directive_goes_below_the_marker(tmp_path, source, expected):
    """A directive for a root is rebuilt below the `---`, and its file keeps its own line."""
    included = b"--- !t # d\na: 1\n"
    (tmp_path / "x.yaml").write_bytes(included)
    root = tmp_path / "root.yaml"
    root.write_bytes(source)

    doc = yamlrocks.load(root, option=RT | yamlrocks.OPT_INCLUDES)
    assert reemit.emit_from_tree(doc) == expected
    assert list(reemit.emit_includes_from_tree(doc).values()) == [included]
