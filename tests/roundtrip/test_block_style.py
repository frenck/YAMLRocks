"""Setting `node.style = "block"` on a mapping or a sequence."""

import textwrap
import threading

import pytest

import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP


def load(text, option=0):
    """`text`, dedented, as a round-trip document."""
    return yamlrocks.loads(textwrap.dedent(text), option=RT | option)


def at(doc, path):
    """The cursor at `path` of `doc`."""
    node = doc.node
    for step in path:
        node = node[step]
    return node


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(
            """\
            x:   1  # x
            a: [1, 'b', 0x1F]
            z:   1  # z
            """,
            ("a",),
            """\
            x:   1  # x
            a:
            - 1
            - 'b'
            - 0x1F
            z:   1  # z
            """,
            id="sequence",
        ),
        pytest.param(
            "a: {b: 1, 'c' : \"d\"}\n",
            ("a",),
            """\
            a:
              b: 1
              'c': "d"
            """,
            id="mapping",
        ),
        pytest.param(
            "a: {b: [1, {c: 2}], d: {e: [3]}}\n",
            ("a",),
            """\
            a:
              b:
              - 1
              - c: 2
              d:
                e:
                - 3
            """,
            id="everything-inside",
        ),
        pytest.param(
            """\
            x:
                - 1
            y:
                z: 1
            a: {b: [1], c: {d: 1}}
            """,
            ("a",),
            """\
            x:
                - 1
            y:
                z: 1
            a:
                b:
                    - 1
                c:
                    d: 1
            """,
            id="indented-as-the-document",
        ),
        pytest.param(
            """\
            - {a: 1, b: 2}
            - [[1, 2], [3]]
            """,
            (),
            """\
            - a: 1
              b: 2
            - - - 1
                - 2
              - - 3
            """,
            id="items-on-the-dash",
        ),
        pytest.param(
            "a: [b: 1, ? c : 2, ? d]\n",
            ("a",),
            """\
            a:
            - b: 1
            - ? c
              : 2
            - ? d
              :
            """,
            id="pairs-without-braces",
        ),
        pytest.param(
            "a: {b, c: , : 1}\n",
            ("a",),
            """\
            a:
              b:
              c:
              : 1
            """,
            id="left-out-colon-value-and-key",
        ),
        pytest.param(
            """\
            a: &x !t [&y {b: 1}, !u 'v', *y]
            c: *x
            """,
            ("a",),
            """\
            a: !t &x
            - &y
              b: 1
            - !u 'v'
            - *y
            c: *x
            """,
            id="tags-anchors-aliases",
        ),
        pytest.param(
            """\
            a:
              &x
              [1]
            """,
            ("a",),
            """\
            a:
              &x
            - 1
            """,
            id="below-its-key",
        ),
        pytest.param('{"a": [1, null]}\n', (), '"a":\n- 1\n- null\n', id="json"),
        pytest.param("--- !t &x [1]\n", (), "---\n!t &x\n- 1\n", id="root-properties"),
    ],
)
def test_a_flow_collection_is_written_in_block_style(source, path, expected):
    """Only the layout changes, and only of the collection and what is in it."""
    doc = load(source)
    before = doc.to_dict()
    at(doc, path).style = "block"

    assert at(doc, path).style == "block"
    assert doc.to_yaml().decode() == textwrap.dedent(expected)
    assert doc.to_dict() == before
    assert yamlrocks.loads(doc.to_yaml(), option=RT).to_dict() == before


@pytest.mark.parametrize(
    ("source", "path", "expected"),
    [
        pytest.param(
            """\
            a: [ # head
              1, # one
              # above
              2 # two
              # foot
              ] # tail
            # next
            b: 1
            """,
            ("a",),
            """\
            a: # tail
            # head
            - 1 # one
            # above
            - 2 # two
            # foot
            # next
            b: 1
            """,
            id="sequence",
        ),
        pytest.param(
            """\
            x:
              - 1
            a: {b: 1, # one
              # above
              c: 2, # two
              # foot
              } # tail
            """,
            ("a",),
            """\
            x:
              - 1
            a: # tail
              b: 1 # one
              # above
              c: 2 # two
              # foot
            """,
            id="mapping",
        ),
        pytest.param(
            """\
            - {a: 1, b: 2}  # tail
            - [ # head
              1]
            - [2]  # tail
            """,
            (),
            """\
            -  # tail
              a: 1
              b: 2
            -
              # head
              - 1
            -  # tail
              - 2
            """,
            id="items",
        ),
        pytest.param(
            """\
            # top
            [ # head
             1,
             # foot
             ] # tail
            # after
            """,
            (),
            """\
            # top
            # tail
            # head
            - 1
            # foot
            # after
            """,
            id="root",
        ),
        pytest.param(
            """\
            a: {b: # behind the colon
                1, c: # another
                [2]}
            """,
            ("a",),
            """\
            a:
              b:
                # behind the colon
                1
              c:
              # another
              - 2
            """,
            id="behind-a-colon",
        ),
        pytest.param(
            """\
            a: [
              one,

              # note
              two,
              ]
            """,
            ("a",),
            """\
            a:
            - one

            # note
            - two
            """,
            id="blank-lines",
        ),
    ],
)
def test_the_comments_come_along(source, path, expected):
    """Comments in and behind the brackets stay with what they are about."""
    doc = load(source)
    before = doc.to_dict()
    at(doc, path).style = "block"

    assert doc.to_yaml().decode() == textwrap.dedent(expected)
    assert yamlrocks.loads(doc.to_yaml(), option=RT).to_dict() == before


def test_a_text_over_more_lines_keeps_its_quotes():
    """Lines that would stand too far left move in, instead of being folded."""
    doc = load("a: {b: ['one\n two\n\n three', \"x\n\n  y\", p\n q]}\n")
    before = doc.to_dict()
    doc.node["a"].style = "block"

    assert doc.to_yaml().decode() == (
        "a:\n  b:\n  - 'one\n   two\n\n   three'\n  - \"x\n\n   y\"\n  - p\n   q\n"
    )
    assert yamlrocks.loads(doc.to_yaml()) == before


@pytest.mark.parametrize("quote", ["", "'", '"'], ids=["plain", "single", "double"])
def test_a_blank_line_with_a_tab_does_not_move_a_text(quote):
    """The lines of a text stay where they are when the ones with text on them fit."""
    text = f"{quote}x\n\t\n    y{quote}"
    doc = yamlrocks.loads(f"a: [{text}]\n", option=RT)
    before = doc.to_dict()
    doc.node["a"].style = "block"

    assert doc.to_yaml().decode() == f"a:\n- {text}\n"
    assert yamlrocks.loads(doc.to_yaml()) == before


@pytest.mark.parametrize(
    "value",
    [
        pytest.param("[]", id="sequence"),
        pytest.param("{ }", id="mapping"),
        pytest.param("{{ name }}", id="placeholder"),
        pytest.param("{{ join(a, b) | upper }}", id="placeholder-call"),
    ],
)
def test_what_keeps_its_brackets(value):
    """An empty collection and a template placeholder stay as they are."""
    doc = load(f"a:   {value}\nb: [{value}, 1]\n")
    doc.node["a"].style = "block"
    assert doc.node["a"].style == "flow"
    assert doc.to_yaml().decode() == f"a:   {value}\nb: [{value}, 1]\n"

    doc.node["b"].style = "block"
    assert doc.to_yaml().decode() == f"a:   {value}\nb:\n- {value}\n- 1\n"


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        pytest.param("{{a: 1}: 2}", "{a: 1}: 2", id="value"),
        pytest.param("{ {a: 1} }", "{a: 1}:", id="blanks"),
        pytest.param("{&x {a: 1}}", "&x {a: 1}:", id="anchor"),
        pytest.param("{{a: 1}, b}", "{a: 1}:\n  b:", id="more-entries"),
        pytest.param("{[a]}", "[a]:", id="sequence"),
    ],
)
def test_a_flow_collection_as_key_stays_one(value, expected):
    """A key stays on its line. What only looks like a placeholder is none."""
    doc = load(f"m: {value}\n")
    before = doc.to_dict()
    doc.node["m"].style = "block"

    assert doc.to_yaml().decode() == f"m:\n  {expected}\n"
    assert yamlrocks.loads(doc.to_yaml(), option=RT).to_dict() == before


def test_block_on_a_block_collection_converts_what_is_inside():
    """The block parts around the flow collections inside stay byte for byte."""
    doc = load("""\
        top:   1    # top
        m:
            odd:   [1, 2]   # odd
            keep:  'x'
            n: {a: 1}


        l:
          -   [3]
          -   last
        """)
    doc.node.style = "block"
    assert doc.to_yaml().decode() == textwrap.dedent("""\
        top:   1    # top
        m:
            odd:   # odd
              - 1
              - 2
            keep:  'x'
            n:
                a: 1


        l:
          - - 3
          -   last
        """)

    written = doc.to_yaml()
    doc.node.style = "block"
    assert doc.to_yaml() == written


def test_a_style_it_has_already_changes_nothing():
    """`block` without a flow collection inside, and `flow` on one, are no edits."""
    source = b"a:   [1,2]\nb:\n    -   x\n"
    doc = yamlrocks.loads(source, option=RT)
    doc.node["a"].style = "flow"
    doc.node["b"].style = "block"
    assert doc.to_yaml() == source


@pytest.mark.parametrize(
    ("path", "style", "error", "message"),
    [
        pytest.param(("a", 0), "block", ValueError, "inside a flow", id="inner"),
        pytest.param(("b",), "flow", ValueError, "in flow style", id="flow"),
        pytest.param(("b",), "double", TypeError, "not on a sequence", id="scalar"),
        pytest.param(("b", 0), "block", ValueError, "invalid scalar", id="on-scalar"),
        pytest.param(("c",), "block", ValueError, "invalid scalar", id="on-alias"),
    ],
)
def test_a_refused_style_leaves_the_document_as_it_was(path, style, error, message):
    """`block` in a flow collection, and `flow` on a block one, raise."""
    source = "a: [[1]]\nb: &b\n  - 1\nc: *b\n"
    doc = load(source)
    with pytest.raises(error, match=message):
        at(doc, path).style = style
    assert doc.to_yaml().decode() == source


@pytest.mark.parametrize("value", [{"k": 1}, [1]], ids=["mapping", "sequence"])
def test_an_assigned_collection_inside_a_flow_one_is_in_flow_style(value):
    """It is written with brackets, so `block` raises there and `flow` is no edit."""
    doc = load("a: [1, 2]\n")
    doc["a"][0] = value
    written = doc.to_yaml()

    doc.node["a"][0].style = "flow"
    with pytest.raises(ValueError, match="inside a flow collection"):
        doc.node["a"][0].style = "block"
    assert doc.to_yaml() == written


def test_a_merged_collection_is_refused():
    """A collection a merge key brings in is written elsewhere, so it raises."""
    source = "a: &a {b: [1]}\nc:\n  <<: *a\n"
    doc = load(source)
    with pytest.raises(ValueError, match="merge key"):
        doc.node["c"]["b"].style = "block"
    assert doc.to_yaml().decode() == source


def test_cursors_and_edits_go_on():
    """A cursor inside keeps its node, and later edits are written in block style."""
    doc = load("a: [x, [1, 2], {b: 1}]  # note\n")
    inner = doc.node["a"][1]
    number = inner[0]
    doc.node["a"].style = "block"
    assert (inner.style, inner.value, number.value) == ("block", [1, 2], 1)

    number.value = 9
    doc["a"].append({"c": [3]})
    del doc["a"][0]
    doc["a"][1]["d"] = "new"
    assert doc.to_yaml().decode() == textwrap.dedent("""\
        a:  # note
        - - 9
          - 2
        - b: 1
          d: new
        - c:
          - 3
        """)


def test_an_edited_collection_takes_block_style():
    """Entries an edit put in or took out, and a new comment, come along."""
    doc = load("a: [1, 2]\nz: 1\n")
    doc["a"].append({"b": [3]})
    del doc["a"][0]
    doc.node["a"].comment = "note"
    doc["copy"] = doc["a"]
    doc.node.style = "block"

    text = doc.to_yaml().decode()
    entries = "- 2\n- b:\n  - 3\n"
    assert text == f"a: # note\n{entries}z: 1\ncopy: # note\n{entries}"


def test_only_the_file_it_is_written_in_changes(tmp_path):
    """The directives stay, and the files they read are not written."""
    main = tmp_path / "main.yaml"
    part = tmp_path / "part.yaml"
    main.write_bytes(b"a: [!include part.yaml, !secret pw]\nb: !include part.yaml\n")
    part.write_bytes(b"[1, {x: 2}]\n")
    (tmp_path / "secrets.yaml").write_bytes(b"pw: hidden\n")
    doc = yamlrocks.load(
        main, option=RT | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS
    )

    doc.node.style = "block"
    with pytest.raises(ValueError, match="'!include' directive"):
        doc.node["b"].style = "block"
    doc.save()
    assert main.read_bytes() == (
        b"a:\n- !include part.yaml\n- !secret pw\nb: !include part.yaml\n"
    )
    assert part.read_bytes() == b"[1, {x: 2}]\n"


def test_a_collection_in_an_included_file_takes_block_style(tmp_path):
    """The flow collections around the directive are not around it."""
    main = tmp_path / "main.yaml"
    part = tmp_path / "part.yaml"
    main.write_bytes(b"a: [!include part.yaml]\n")
    part.write_bytes(b"x: [1]\n")
    doc = yamlrocks.load(main, option=RT | yamlrocks.OPT_INCLUDES)

    doc.node["a"][0]["x"].style = "block"
    doc.save()
    assert main.read_bytes() == b"a: [!include part.yaml]\n"
    assert part.read_bytes() == b"x:\n- 1\n"


@pytest.mark.parametrize(
    ("directive", "entry"),
    [
        pytest.param("!include_dir_list", 0, id="list"),
        pytest.param("!include_dir_named", "part", id="named"),
    ],
)
def test_the_root_of_a_file_in_an_included_directory(tmp_path, directive, entry):
    """It is a document root in its file, so the comment behind it goes above it."""
    main = tmp_path / "main.yaml"
    part = tmp_path / "parts" / "part.yaml"
    part.parent.mkdir()
    main.write_bytes(f"a: {directive} parts\n".encode())
    part.write_bytes(b"# top\n[1, {x: 2}]  # tail\n# after\n")
    doc = yamlrocks.load(main, option=RT | yamlrocks.OPT_INCLUDES)

    doc.node["a"][entry].style = "block"
    doc.save()
    assert part.read_bytes() == b"# top\n# tail\n- 1\n- x: 2\n# after\n"
    assert main.read_bytes() == f"a: {directive} parts\n".encode()


def test_one_document_of_a_stream():
    """The other documents of a stream stay as they are."""
    doc = yamlrocks.loads(b"[1]\n---\n[2,3]\n", option=RT)
    doc[0].node.style = "block"
    assert doc.to_yaml() == b"- 1\n---\n[2,3]\n"


def test_windows_line_breaks_stay():
    """The new lines end as the lines of the document do."""
    doc = yamlrocks.loads(b"a: {b: 1, c: 2}\r\nd: 1\r\n", option=RT)
    doc.node["a"].style = "block"
    assert doc.to_yaml() == b"a:\r\n  b: 1\r\n  c: 2\r\nd: 1\r\n"


def test_deep_nesting_on_a_small_stack():
    """A document nested as deep as a load allows does not overflow the stack."""
    depth = 400
    doc = yamlrocks.loads("a: " + "[" * depth + "1" + "]" * depth + "\n", option=RT)
    written = []

    def convert():
        doc.node.style = "block"
        written.append(doc.to_yaml())

    outer = threading.stack_size(256 * 1024)
    try:
        thread = threading.Thread(target=convert)
        thread.start()
        thread.join()
    finally:
        threading.stack_size(outer)
    assert written == [b"a:\n" + b"- " * depth + b"1\n"]
