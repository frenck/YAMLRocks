"""Assigning a parsed node (a view, a cursor or a document) writes a copy of it."""

import subprocess
import sys
import textwrap

import pytest

import reemit
import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP


def load(text, option=0):
    """`text`, dedented, as a round-trip document."""
    return yamlrocks.loads(textwrap.dedent(text), option=RT | option)


def text_of(doc):
    """What `doc` writes, once it is sure to read back as what `doc` holds."""
    text = doc.to_yaml().decode()
    assert yamlrocks.loads(text) == doc.to_dict()
    return text


def assert_text(doc, expected):
    """`doc` writes `expected`, dedented, and holds the data of that."""
    assert text_of(doc) == textwrap.dedent(expected)


SCRIPT = """\
# Header of the file

# About the script
script: # note
  # First step
  - alias: 'Lights'  # quoted
    entity: 0x1F
    data: !tag [a, "b"]
    text: |
      one
        two
  # Closing
# About mode
mode: single # last
"""
COPIED = """\
# About the script
{key}: # note
  # First step
  - alias: 'Lights'  # quoted
    entity: 0x1F
    data: !tag [a, "b"]
    text: |
      one
        two
  # Closing
"""


# The copy itself.


@pytest.mark.parametrize("how", ["view", "cursor"])
def test_a_copy_keeps_how_the_node_is_written(how):
    """Comments, tags, quotes, number text and block scalars are those of the original."""
    doc = load(SCRIPT)
    doc["new"] = doc["script"] if how == "view" else doc.node["script"]

    assert_text(doc, SCRIPT + COPIED.format(key="new"))


def test_a_copy_and_a_delete_moves_a_node():
    """With the original deleted, the node stands at its new key with every comment, once."""
    doc = load("first: 1\n" + SCRIPT.split("\n\n")[1])
    doc["new"] = doc["script"]
    del doc["script"]

    assert_text(
        doc, "first: 1\n# About mode\nmode: single # last\n" + COPIED.format(key="new")
    )


def test_a_scalar_is_copied_through_its_cursor():
    """A scalar read as an item is plain data; its cursor copies text, quotes and comments."""
    doc = load("# up\na: 0x1F # behind\nb: 'x'\n")
    doc["c"] = doc.node["a"]
    doc["d"] = doc.node["b"]
    doc["e"] = doc["b"]

    assert_text(
        doc, "# up\na: 0x1F # behind\nb: 'x'\n# up\nc: 0x1F # behind\nd: 'x'\ne: x\n"
    )


def test_a_copy_and_its_original_are_independent():
    """An edit to one of the two never shows in the other, whichever is edited."""
    doc = load("a:\n  b: 1\n  c: [1]\n")
    doc["copy"] = doc["a"]
    doc["copy"]["b"] = 2
    doc["a"]["c"].append(2)
    doc.node["copy"]["c"].comment = "mine"

    assert_text(doc, "a:\n  b: 1\n  c: [1, 2]\ncopy:\n  b: 2\n  c: [1] # mine\n")


def test_a_handle_taken_before_the_copy_stays_on_the_original():
    """The view that was assigned goes on reading and editing the node it was taken of."""
    doc = load("a: {b: 1}\n")
    view = doc["a"]
    doc["copy"] = view
    view["b"] = 2

    assert_text(doc, "a: {b: 2}\ncopy: {b: 1}\n")


def test_repeated_copies_in_a_loop():
    """The same node can be assigned any number of times, and edited in between."""
    doc = load("steps: []\nstep:\n  n: 0 # count\n")
    for number in range(3):
        doc["steps"].append(doc["step"])
        doc["step"]["n"] = number + 1

    assert doc.to_dict() == {"steps": [{"n": 0}, {"n": 1}, {"n": 2}], "step": {"n": 3}}
    assert text_of(doc).count("# count") == 4


# Every way to assign.


def test_every_way_to_assign_takes_a_parsed_node():
    """A new key, an existing key, an item, `value`, `append`, `insert` and `extend` all copy."""
    source = "src:\n  q: 'x' # c\n"

    def result(target, edit):
        """What `edit` makes of `target`, without the source below it."""
        doc = load(target + source)
        edit(doc, doc["src"])
        text = text_of(doc)
        assert source in text
        return text.replace(source, "", 1)

    copied = "  q: 'x' # c\n"
    assert result("a: 1\n", lambda d, src: d.__setitem__("a", src)) == "a:\n" + copied
    assert (
        result("a: 1\n", lambda d, src: setattr(d.node["a"], "value", src))
        == "a:\n" + copied
    )
    assert result("a: 1\n", lambda d, src: d.insert("n", src, before="a")) == (
        "n:\n" + copied + "a: 1\n"
    )
    assert result("a:\n  - 1\n", lambda d, src: d["a"].__setitem__(0, src)) == (
        "a:\n  - q: 'x' # c\n"
    )
    assert result("a:\n  - 1\n", lambda d, src: d["a"].append(src)) == (
        "a:\n  - 1\n  - q: 'x' # c\n"
    )
    assert result("a:\n  - 1\n", lambda d, src: d["a"].insert(0, src)) == (
        "a:\n  - q: 'x' # c\n  - 1\n"
    )
    assert result("a:\n  - 1\n", lambda d, src: d["a"].extend([src, 2, src])) == (
        "a:\n  - 1\n  - q: 'x' # c\n  - 2\n  - q: 'x' # c\n"
    )


def test_a_parsed_node_inside_plain_data_is_copied():
    """Lists and dicts can hold parsed nodes at any depth, next to plain values."""
    doc = load("src: # note\n  q: 'x' # c\nn: 0x10 # hex\n")
    doc["new"] = {"plain": 1, "deep": [doc["src"], doc.node["n"]]}

    assert_text(
        doc,
        """\
        src: # note
          q: 'x' # c
        n: 0x10 # hex
        new:
          plain: 1
          deep:
          - # note
            q: 'x' # c
          - 0x10 # hex
        """,
    )


@pytest.mark.parametrize("taken", ["view", "cursor", "list"])
def test_extend_copies_the_items_of_a_parsed_sequence(taken):
    """`extend` with a sequence view, its cursor or a list of cursors copies items as they are."""
    doc = load("src:\n  # up\n  - 'x' # c\n  - 0x1F\nto:\n  - 1\n")
    values = {
        "view": lambda: doc["src"],
        "cursor": lambda: doc.node["src"],
        "list": lambda: [doc.node["src"][0], doc.node["src"][1]],
    }[taken]()
    doc["to"].extend(values)

    assert_text(
        doc,
        """\
        src:
          # up
          - 'x' # c
          - 0x1F
        to:
          - 1
          # up
          - 'x' # c
          - 0x1F
        """,
    )


def test_extend_with_the_sequence_itself_doubles_it():
    """A sequence can be extended with itself, as a list can."""
    doc = load("- 'a' # c\n- 2\n")
    doc.extend(doc)

    assert_text(doc, "- 'a' # c\n- 2\n- 'a' # c\n- 2\n")


def test_extend_with_a_mapping_view_adds_its_keys():
    """A mapping iterates over its keys, as a dict does."""
    doc = load("m: {a: 1, b: 2}\nl: [0]\n")
    doc["l"].extend(doc["m"])

    assert doc["l"].to_dict() == [0, "a", "b"]


# Comments.


def test_an_existing_key_keeps_its_own_comments():
    """Over an existing key, the comments around the source stay behind and the key keeps its own."""
    doc = load(
        """\
        # source above
        src: # source behind
          # source inside
          a: 1 # source value
          # source closing
        # target above
        to: 5 # target behind
        """
    )
    doc["to"] = doc["src"]

    assert_text(
        doc,
        """\
        # source above
        src: # source behind
          # source inside
          a: 1 # source value
          # source closing
        # target above
        to: # target behind
          # source inside
          a: 1 # source value
          # source closing
        """,
    )


OLD_VALUES = {
    "scalar": " 0\n",
    "mapping": "\n    k: 0\n",
    "list": "\n    - 0\n",
    "commented mapping": "\n    # own\n    k: 0\n    # own closing\n",
    "commented flow list": "\n    # own\n    [0]\n",
    "mapping below a note": " # note\n    k: 0\n",
    "commented text below a note": " # note\n    # own\n    text\n",
    "block scalar": " |\n    text\n",
}


@pytest.mark.parametrize("value", ["k: 1", "- 1", "[1]", "text", "!t [1]"])
@pytest.mark.parametrize("old", OLD_VALUES.values(), ids=OLD_VALUES)
@pytest.mark.parametrize("prefixes", [("to:", "src:"), ("-", "-")], ids=["key", "item"])
def test_the_lines_above_the_first_entry_come_along(prefixes, old, value):
    """Comment lines above what a copy starts with are written over any old value, below its own."""
    to, src = prefixes
    source = f"{src}\n    # first\n    # second\n    {value}\n"
    doc = load(f"{to}{old}{source}")
    if to == "-":
        doc[0] = doc.node[1]
    else:
        doc["to"] = doc.node["src"]

    text = text_of(doc)
    assert text.endswith(source)
    copied = text.removesuffix(source)
    comments = [
        line.strip().replace("!t ", "") for line in copied.splitlines() if "#" in line
    ]
    own = ["# own"] if "# own\n" in old else []
    closing = ["# own closing"] if "# own closing" in old else []
    note = [f"{to} # note"] if "# note" in old else []
    assert comments == [*note, *own, "# first", "# second", *closing]

    # The same node again does not write them twice.
    if to != "-":
        doc["to"] = doc.node["src"]
        assert text_of(doc) == text


def test_a_copy_under_another_tag_is_still_a_copy():
    """A tag around a parsed node adds that tag and changes nothing else."""
    doc = load("""\
        src:
          # First
          a: 1  # one
          # Last
        old: 1  # old
        same: {x: 1}  # same
        """)
    doc["old"] = yamlrocks.YAMLRocksTag("!t", doc["src"])
    doc["same"] = yamlrocks.YAMLRocksTag("!t", doc["same"])

    assert_text(
        doc,
        """\
        src:
          # First
          a: 1  # one
          # Last
        old: !t  # old
          # First
          a: 1  # one
          # Last
        same: !t {x: 1}  # same
        """,
    )


def test_an_alias_under_a_tag_is_written_out_at_an_anchored_place():
    """An anchored place keeps its anchor, which an alias cannot carry, tagged or not."""
    doc = load("base: &b [1]\nto: &t 1\nsrc: *b\nuse: *t\n")
    doc["to"] = yamlrocks.YAMLRocksTag("!t", doc.node["src"])

    assert_text(doc, "base: &b [1]\nto: !t &t [1]\nsrc: *b\nuse: *t\n")


def test_assigning_twice_does_not_repeat_the_comments():
    """The comments inside a copy are not written again by a second assignment of the same node."""
    doc = load("src:\n  # in\n  a: 1\n  # end\nto: 5\n")
    doc["to"] = doc["src"]
    once = text_of(doc)
    doc["to"] = doc["src"]

    assert text_of(doc) == once


def test_the_comment_above_the_first_key_comes_along_without_the_header():
    """Of the lines above the first key, the ones up to the last blank line are the file's."""
    doc = load("# Header\n\n# mine\na: 1\nb: 2\n")
    doc["c"] = doc.node["a"]
    doc["d"] = doc.node["b"]

    assert_text(doc, "# Header\n\n# mine\na: 1\nb: 2\n# mine\nc: 1\nd: 2\n")


def test_a_comment_above_an_item_moves_above_a_key_and_back():
    """What stands above a dash goes above the key the item is copied to, and the other way."""
    doc = load("l:\n  - 0\n  # item\n  - 1 # one\n# key\nk: 2 # two\n")
    doc["n"] = doc.node["l"][1]
    doc["l"].append(doc.node["k"])

    assert_text(
        doc,
        """\
        l:
          - 0
          # item
          - 1 # one
          # key
          - 2 # two
        # key
        k: 2 # two
        # item
        n: 1 # one
        """,
    )


def test_an_indented_comment_above_the_key_stays_out_of_a_block_scalar():
    """The comment lands in the column of the new key, not in the text above it."""
    doc = load("""\
        a: 1
          # About the config
        config:
          b: 1
        extra: |
        """)
    doc["new"] = doc.node["config"]
    assert text_of(doc).endswith("extra: |\n# About the config\nnew:\n  b: 1\n")


@pytest.mark.parametrize(
    "value", ["value", "[1, 2]", "- 1", "!tag value", "| # header\n  text"]
)
def test_every_comment_line_between_a_key_and_its_value_comes_along(value):
    """A comment behind the key that runs on below it is copied in full."""
    entry = f"{{key}}: # First line\n  # Second line\n  {value}\n"
    doc = load(entry.format(key="old") + "last: 1\n")
    doc["new"] = doc.node["old"]
    assert text_of(doc) == entry.format(key="old") + "last: 1\n" + entry.format(
        key="new"
    )


# Aliases and anchors.


@pytest.mark.parametrize("count", [3, 100])
def test_items_reached_through_an_alias_keep_their_comments(count):
    """However many are copied, each comes with the comments around it where it is written."""
    items = "".join(f"  # above {i}\n  - k: {i} # behind {i}\n" for i in range(count))
    origin = load(f"base: &b\n  - 0\n{items}use: *b\n")
    views = origin["use"]
    doc = load("l:\n  - 0\n")
    for position in range(1, count + 1):
        doc["l"].append(views[position])

    assert text_of(doc) == f"l:\n  - 0\n{items}"


def test_an_alias_stays_where_its_anchor_is_valid():
    """Below its anchor, a copied alias is still the alias."""
    doc = load("base: &b [1]\nsrc: {use: *b}\n")
    doc["new"] = doc["src"]

    assert_text(doc, "base: &b [1]\nsrc: {use: *b}\nnew: {use: *b}\n")


def test_an_alias_above_its_anchor_is_written_out():
    """Above the anchor the name means nothing yet, so the value is written there."""
    doc = load("to: 1\nbase: &b [1] # base\nsrc: *b # use\n")
    doc["to"] = doc.node["src"]

    assert_text(doc, "to: [1]\nbase: &b [1] # base\nsrc: *b # use\n")


def test_an_alias_is_written_out_where_its_name_means_something_else():
    """A name defined again would make the alias read as another value."""
    doc = load("one: &b 1\nsrc: [*b]\ntwo: &b 2\nlast: *b\n")
    doc["new"] = doc["src"]

    assert_text(doc, "one: &b 1\nsrc: [*b]\ntwo: &b 2\nlast: *b\nnew: [1]\n")


def test_an_alias_to_another_document_is_written_out():
    """Another document has no such anchor, also when it has one of that name."""
    origin = load("base: &b {k: 'v'}\nsrc: [*b]\n")
    doc = load("a: &b 1\n")
    doc["new"] = origin["src"]

    assert_text(doc, "a: &b 1\nnew: [{k: 'v'}]\n")


def test_an_alias_of_another_document_in_the_stream_is_written_out():
    """An anchor counts for its own document of a stream only."""
    docs = load("base: &b 1\nsrc: [*b]\n---\nx: 1\n")
    docs[1]["new"] = docs[0]["src"]

    assert docs.to_yaml() == b"base: &b 1\nsrc: [*b]\n---\nx: 1\nnew: [1]\n"


def test_an_anchor_inside_the_copy_is_dropped():
    """The copy has no anchors, and the aliases to them inside it are written out."""
    doc = load("src: &s\n  a: &x [1]\n  b: *x\nuse: *x\n")
    doc["new"] = doc["src"]

    assert_text(
        doc,
        "src: &s\n  a: &x [1]\n  b: *x\nuse: *x\nnew:\n  a: [1]\n  b: [1]\n",
    )


def test_a_nested_alias_is_written_out_in_full():
    """What an alias is written out as can hold aliases, which follow the same rule."""
    origin = load("a: &a 1\nb: &b [*a]\nsrc: {c: *b, <<: {d: *a}}\n")
    doc = load("x: 1\n")
    doc["new"] = origin["src"]

    assert_text(doc, "x: 1\nnew: {c: [1], <<: {d: 1}}\n")


def test_the_place_keeps_its_anchor():
    """An anchored key that gets a copy keeps its anchor, and its aliases read the copy."""
    doc = load("to: &t 1\nsrc: [2]\nuse: *t\n")
    doc["to"] = doc["src"]

    assert_text(doc, "to: &t [2]\nsrc: [2]\nuse: *t\n")


def test_an_alias_copied_to_an_anchored_place_is_written_out():
    """An alias cannot carry an anchor, so its value goes behind the one there."""
    doc = load("a: &a 1\nto: &t 2\nsrc: *a\nuse: *t\n")
    doc["to"] = doc.node["src"]

    assert_text(doc, "a: &a 1\nto: &t 1\nsrc: *a\nuse: *t\n")


# A node over itself.


@pytest.mark.parametrize(
    "value", ["{b: [1,2]}  # c", "\n    # in\n    b:   1\n    # end"]
)
def test_assigning_a_node_to_its_own_place_changes_nothing(value):
    """`doc["a"] = doc["a"]` leaves every byte, whichever way it is spelled."""
    source = f"x: 1\na: {value}\nl:\n -   'q' # c\nz:   3\n"
    doc = yamlrocks.loads(source, option=RT)
    doc["a"] = doc["a"]
    doc["a"] = doc.node["a"]
    doc.node["a"].value = doc["a"]
    doc["l"][0] = doc.node["l"][0]
    doc["l"][-1] = doc.node["l"][0]

    assert doc.to_yaml().decode() == source


def test_a_node_assigned_into_itself_gives_a_finite_copy():
    """The copy is made before the old value goes, so it holds that value and not itself."""
    doc = load("a:\n  b: 1 # b\n  c: 2\n")
    doc["a"]["b"] = doc["a"]
    doc["a"]["new"] = doc["a"]

    assert doc.to_dict() == {
        "a": {
            "b": {"b": 1, "c": 2},
            "c": 2,
            "new": {"b": {"b": 1, "c": 2}, "c": 2},
        }
    }
    text_of(doc)


def test_a_node_wrapped_in_plain_data_keeps_the_comments_of_its_key():
    """`doc["a"] = [doc["a"]]` leaves the comments around the key, and moves the ones inside."""
    doc = load("# above\na: # behind\n  # in\n  k: 1 # k\n  # end\nb: 2\n")
    doc["a"] = [{"then": doc["a"]}]

    text = text_of(doc)
    assert doc.to_dict() == {"a": [{"then": {"k": 1}}], "b": 2}
    assert text.startswith("# above\na: # behind\n")
    for comment in ("above", "behind", "in", "k", "end"):
        assert text.count(f"# {comment}\n") == 1


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            "k:\n  # note\n  - 1\n  - 2\n",
            lambda doc: doc.__setitem__("k", [doc.node["k"]]),
            "k:\n-\n  # note\n  - 1\n  - 2\n",
            id="list-in-a-list",
        ),
        pytest.param(
            "k:\n  # note\n  a: 1\n",
            lambda doc: doc.__setitem__("k", {"w": doc.node["k"]}),
            "k:\n  w:\n    # note\n    a: 1\n",
            id="mapping-under-a-key",
        ),
        pytest.param(
            "- 0\n- # dash\n  # note\n  a: 1\n",
            lambda doc: doc.__setitem__(1, [doc.node[1]]),
            "- 0\n- # dash\n  -\n    # note\n    a: 1\n",
            id="item-below-a-commented-dash",
        ),
    ],
)
def test_the_comment_above_the_first_entry_goes_along_with_a_wrapped_value(
    source, edit, expected
):
    """A value put inside what replaces it takes the comment above its first entry along."""
    doc = load(source)

    edit(doc)

    assert reemit.emit_both_ways(doc).decode() == expected


@pytest.mark.parametrize(
    ("source", "edit", "data"),
    [
        pytest.param(
            "k:\n  # note\n  - 1\n  - 2\n",
            lambda doc: doc.__setitem__("k", [0, doc.node["k"][0]]),
            {"k": [0, 1]},
            id="first-item",
        ),
        pytest.param(
            "k:\n  # note\n  a: 1\n  b: 2\n",
            lambda doc: doc.__setitem__("k", {"w": doc.node["k"]["a"]}),
            {"k": {"w": 1}},
            id="first-value",
        ),
        pytest.param(
            "- 0\n# note\n- a: 1\n  b: 2\n",
            lambda doc: doc.__setitem__(1, [doc.node[1]["a"]]),
            [0, [1]],
            id="first-value-of-an-item",
        ),
        pytest.param(
            "k: [\n    # note\n    a: 1, # behind\n    2,\n  ]\n",
            lambda doc: doc["k"].__setitem__(0, [doc.node["k"][0]["a"]]),
            {"k": [[1], 2]},
            id="value-of-a-pair-without-braces",
        ),
    ],
)
def test_the_comment_of_a_replaced_value_stays_once_with_a_copy_of_its_first_entry(
    source, edit, data
):
    """The place keeps the comment above its old first entry, and a copy of that entry brings no second one."""
    doc = load(source)

    edit(doc)

    assert doc.to_dict() == data
    for output in (doc.to_yaml(), reemit.emit_from_tree(doc)):
        assert output.count(b"# note") == 1
        assert yamlrocks.loads(output) == data


@pytest.mark.parametrize(
    ("source", "edit", "expected"),
    [
        pytest.param(
            "k:\n  # note\n  [1, 2]\nz: []\n",
            lambda doc: doc["z"].append(doc.node["k"][0]),
            "k:\n  # note\n  [1, 2]\nz: [1]\n",
            id="list-below-a-key",
        ),
        pytest.param(
            "k:\n  # note\n  {a: 1, b: 2}\n",
            lambda doc: doc.__setitem__("new", doc.node["k"]["a"]),
            "k:\n  # note\n  {a: 1, b: 2}\nnew: 1\n",
            id="mapping-below-a-key",
        ),
        pytest.param(
            "- 0\n# note\n- [1, 2]\n",
            lambda doc: doc.append(doc.node[1][0]),
            "- 0\n# note\n- [1, 2]\n- 1\n",
            id="list-item",
        ),
        pytest.param(
            "# note\n[1, 2]\n",
            lambda doc: doc.append(doc.node[0]),
            "# note\n[1, 2, 1]\n",
            id="root",
        ),
    ],
)
def test_the_first_entry_of_a_flow_collection_leaves_the_comment_above_it_behind(
    source, edit, expected
):
    """The comment above a collection in brackets is not one of its first entry."""
    doc = load(source)

    edit(doc)

    assert reemit.emit_both_ways(doc).decode() == expected


def test_the_value_of_a_pair_without_braces_brings_the_comment_above_the_pair():
    """A pair without braces has no bracket of its own, so the comment above it goes along with its value."""
    doc = load("k: [\n  # note\n  a: 1, 2]\n")

    doc["new"] = doc.node["k"][0]["a"]

    assert doc.node["new"].comment_before == "note"
    assert doc.to_yaml() == b"k: [\n  # note\n  a: 1, 2]\n# note\nnew: 1\n"
    assert reemit.emit_from_tree(doc).endswith(b"]\n# note\nnew: 1\n")


# Where the copy goes.


@pytest.mark.parametrize("ending", ["\r\n", "\r"])
def test_a_copy_takes_over_the_line_endings(ending):
    """Every line of the copy ends as the lines of the document it goes in do."""
    origin = load('src:\n  # c\n  a: |\n    x\n    y\n  b: "p\n    q"\n')
    doc = yamlrocks.loads(f"a: 1{ending}b: 2{ending}", option=RT)
    doc["b"] = origin["src"]

    written = 'a: 1\nb:\n  # c\n  a: |\n    x\n    y\n  b: "p\n    q"\n'
    assert doc.to_yaml().decode() == written.replace("\n", ending)


def test_a_copy_is_indented_as_its_new_place():
    """The copy is laid out with the indentation of the document it goes in."""
    origin = load("src:\n- a:\n  - 1\n  b:\n    c: 2\n")
    doc = load("x:\n    y:\n        - 1\n")
    doc["x"]["new"] = origin["src"]

    assert_text(
        doc,
        """\
        x:
            y:
                - 1
            new:
                - a:
                      - 1
                  b:
                      c: 2
        """,
    )


def test_a_block_collection_goes_into_a_flow_one_as_flow():
    """Block style cannot stand inside brackets, so the copy is written in flow style there."""
    doc = load("f: {a: 1}\nsrc:\n  b: |\n    x\n  c:\n    - 'y'\n")
    doc["f"]["new"] = doc["src"]

    assert_text(
        doc,
        "f: {a: 1, new: {b: \"x\\n\", c: ['y']}}\nsrc:\n  b: |\n    x\n  c:\n    - 'y'\n",
    )


def test_a_comment_in_a_copy_inside_brackets_does_not_hide_what_follows():
    """A comment ends its line, so a flow collection that gets one is spread over lines."""
    doc = load("f: [1, 2]\nsrc: # s\n  a: 1 # a\n  b: 2\n")
    doc["f"][0] = doc["src"]

    assert doc["f"].to_dict() == [{"a": 1, "b": 2}, 2]
    assert "# a\n" in text_of(doc)


def test_only_the_lines_of_the_copy_change():
    """A copy with comments of its own over an old value leaves every other line as it was."""
    source = "a:   1\nto: 5\nother: [\n    x, # x\n    y,\n  ]\nsrc:\n  # in\n  k:   1\n  # end\n"
    doc = yamlrocks.loads(source, option=RT)
    doc["to"] = doc["src"]
    assert doc.to_yaml().decode() == source.replace(
        "to: 5\n", "to:\n  # in\n  k:   1\n  # end\n"
    )

    doc = yamlrocks.loads(source, option=RT)
    doc["to"] = doc["other"]
    assert doc.to_yaml().decode() == source.replace(
        "to: 5\n", "to: [\n    x, # x\n    y\n  ]\n"
    )


# Other documents.


def test_a_whole_document_is_copied_as_a_value():
    """A document assigned to a key is written there with its comments."""
    doc = load("a: 1\n")
    doc["new"] = load("# head\nb: 'x' # c\n")

    assert_text(doc, "a: 1\nnew:\n  # head\n  b: 'x' # c\n")


def test_a_document_that_holds_several_is_refused():
    """A stream is no one node; its documents are."""
    doc = load("a: 1\n")
    stream = load("b: 1\n---\nc: 1\n")
    with pytest.raises(TypeError, match="holds 2 documents"):
        doc["new"] = stream
    doc["new"] = stream[1]

    assert_text(doc, "a: 1\nnew:\n  c: 1\n")


def test_a_document_of_a_stream_cannot_nest_too_deep():
    """What replaces a whole document counts the levels around a copy and those in it."""
    doc = load("a: 1\n---\nb: 1\n")
    value = load("[" * 600 + "]" * 600 + "\n")
    for _ in range(600):
        value = [value]
    with pytest.raises(ValueError, match="too deeply nested"):
        doc[1] = value

    assert doc.to_yaml() == b"a: 1\n---\nb: 1\n"


def test_a_document_of_a_stream_can_be_replaced_by_a_copy():
    """An item of a stream is a document, which a parsed node can take the place of."""
    stream = load("a: 1\n---\n# mine\nb: 1\n")
    stream[1] = stream[0]

    assert stream.to_dict() == [{"a": 1}, {"a": 1}]
    assert yamlrocks.loads_all(stream.to_yaml()) == [{"a": 1}, {"a": 1}]


def test_a_copy_reads_the_same_under_another_yaml_version():
    """A scalar the other version reads as another value is written so that it does not."""
    old = load("src: [yes, 010, 'no', 1:30, on]\n", yamlrocks.OPT_YAML_1_1)
    assert old["src"].to_dict() == [True, 8, "no", 90, True]
    doc = load("a: 1\n")
    doc["new"] = old["src"]
    assert_text(doc, "a: 1\nnew: [true, 8, 'no', 90, true]\n")

    new = load("src: [yes, 010, 0o17, 1:30, true]\n")
    doc = load("a: 1\n", yamlrocks.OPT_YAML_1_1)
    doc["new"] = new["src"]
    assert doc["new"].to_dict() == ["yes", "010", 15, "1:30", True]
    assert (
        yamlrocks.loads(doc.to_yaml(), option=yamlrocks.OPT_YAML_1_1) == doc.to_dict()
    )


def test_a_date_goes_only_where_dates_are_read():
    """As for an assigned `date`, a document that would read a string refuses it."""
    dated = load(
        "src: {on: 2024-02-01, text: '2024-02-01'}\n", yamlrocks.OPT_TIMESTAMPS
    )
    doc = load("a: 1\n")
    with pytest.raises(TypeError, match="OPT_TIMESTAMPS"):
        doc["new"] = dated["src"]
    doc["new"] = dated.node["src"]["text"]
    assert doc.to_yaml() == b"a: 1\nnew: '2024-02-01'\n"

    dated["back"] = load("d: 2024-02-01\n").node["d"]
    assert dated["back"] == "2024-02-01"
    assert dated.to_yaml().endswith(b'back: "2024-02-01"\n')


def test_a_tag_names_the_same_in_the_other_document():
    """A tag handle the other document does not define is written out, or through one it has."""
    origin = load("%TAG !e! tag:example.com,2000:\n---\nsrc: !e!x 1\n")
    doc = load("a: 1\n")
    doc["new"] = origin.node["src"]
    assert doc.to_yaml() == b"a: 1\nnew: !<tag:example.com,2000:x> 1\n"

    doc = load("%TAG !o! tag:example.com,2000:\n---\na: 1\n")
    doc["new"] = origin.node["src"]
    assert doc.to_yaml() == b"%TAG !o! tag:example.com,2000:\n---\na: 1\nnew: !o!x 1\n"


@pytest.mark.parametrize("target", ["a: 1\n", "a: {b: 1}\n"])
@pytest.mark.parametrize(
    ("source", "prefix"),
    [
        ("tag:x,2000:", "tag:x"),
        ("tag:x[2]", "tag:x"),
        ("tag:x{2}", "tag:x"),
        ("!x,y", "!x"),
    ],
)
def test_a_tag_is_not_cut_short_by_a_handle_of_the_other_document(
    source, prefix, target
):
    """What follows a handle cannot hold a `,` or a bracket, so such a tag is written in full."""
    origin = load(f"%TAG !s! {source}\n---\nsrc: !s!name hi\n")
    doc = load(f"%TAG !d! {prefix}\n---\n{target}")
    into = doc["a"] if "{" in target else doc
    into["new"] = origin.node["src"]

    assert f"new: !<{source}name> hi" in text_of(doc)


@pytest.mark.parametrize("prefix", ["!other!", "!o!x", "!a!b!", "!s!"])
@pytest.mark.parametrize("target", ["", "%TAG !d! tag:example.com,2000:\n---\n"])
def test_a_tag_that_looks_like_it_has_a_handle_is_written_in_full(prefix, target):
    """What a prefix expands to can start like a handle, which the other document does not have."""
    origin = load(f"%TAG !s! {prefix}\n---\nsrc: !s!name hi\n")
    doc = load(f"{target}a: 1\n")
    doc["a"] = origin.node["src"]

    assert text_of(doc) == f"{target}a: !<{prefix}name> hi\n"


@pytest.mark.parametrize("target", ["a: 1\n", "a: {b: 1}\n"])
def test_a_tag_nothing_can_write_is_refused(target):
    """A tag that ends early in every spelling is refused, and nothing is written."""
    origin = load("%TAG !s! !<x>,\n---\nsrc: !s!name hi\n")
    doc = load(target)
    into = doc["a"] if "{" in target else doc
    with pytest.raises(ValueError, match="no way to write its tag"):
        into["new"] = origin.node["src"]

    assert doc.to_yaml() == target.encode()


def test_a_copy_leaves_its_document_alone():
    """The document the copy was taken from is not changed, nor by edits to the copy."""
    origin = load("src: {a: 1}\n")
    doc = load("b: 1\n")
    doc["new"] = origin["src"]
    doc["new"]["a"] = 2

    assert origin.to_yaml() == b"src: {a: 1}\n"
    assert_text(doc, "b: 1\nnew: {a: 2}\n")


# What is refused.


@pytest.mark.parametrize("how", ["view", "cursor"])
def test_a_parsed_node_as_a_mapping_key_is_refused(how):
    """A key is plain data; the error says so."""
    doc = load("k: [1]\n")
    key = doc["k"] if how == "view" else doc.node["k"]
    with pytest.raises(TypeError, match="as a mapping key"):
        doc["new"] = {key: 1}

    assert doc.to_yaml() == b"k: [1]\n"


@pytest.mark.parametrize("how", ["view", "cursor"])
def test_a_stale_handle_is_refused(how):
    """A node that is gone cannot be copied, and the document stays as it was."""
    doc = load("a: {b: 1}\nc: 1\n")
    handle = doc["a"] if how == "view" else doc.node["a"]
    del doc["a"]
    with pytest.raises(KeyError):
        doc["new"] = handle

    assert doc.to_yaml() == b"c: 1\n"


def test_a_refused_assignment_changes_nothing():
    """When one of several values cannot be written, none of them is."""
    doc = load("a: # c\n  b: 1\nl:\n  - 1\n")
    before = doc.to_yaml()
    with pytest.raises(TypeError):
        doc["l"].extend([doc["a"], object()])
    with pytest.raises(TypeError):
        doc["a"] = {"x": doc["a"], "y": object()}
    with pytest.raises(TypeError):
        doc["new"] = [doc["a"], object()]

    assert doc.to_yaml() == before
    assert doc["a"].to_dict() == {"b": 1}


def run_alone(script):
    """Run `script` in a process of its own.

    It fills a document up to a limit of a million nodes. The suite itself runs
    close to its memory cap, so in the same process that would end it.
    """
    setup = "import yamlrocks\nRT = yamlrocks.OPT_ROUND_TRIP\n"
    result = subprocess.run(
        [sys.executable, "-c", setup + textwrap.dedent(script)],
        capture_output=True,
        check=False,
        timeout=600,
    )
    assert result.returncode == 0, result.stderr.decode()[-800:]


def test_copies_that_double_each_time_stop_at_a_limit():
    """Repeating `doc["a"]["b"] = doc["a"]` ends in an error, not in all the memory there is."""
    run_alone("""
        items = ", ".join(["1"] * 250)
        doc = yamlrocks.loads(f"a: {{l: [{items}]}}\\n", option=RT)
        for number in range(60):
            try:
                doc["a"][f"k{number}"] = doc["a"]
            except ValueError as error:
                assert "too many nodes" in str(error), error
                break
        assert 5 < number < 25, number
        assert f"k{number}" not in doc["a"]
        """)


def test_written_out_aliases_count_against_the_limit():
    """A small part that expands to millions of nodes is refused when copied to another document."""
    run_alone("""
        levels = "".join(
            f"a{n}: &a{n} [{', '.join([f'*a{n - 1}'] * 10)}]\\n" for n in range(1, 9)
        )
        origin = yamlrocks.loads("a0: &a0 1\\n" + levels, option=RT)
        doc = yamlrocks.loads("b: 1\\n", option=RT)
        try:
            doc["new"] = origin["a8"]
        except yamlrocks.YAMLRocksParseError as error:
            assert "too many nodes" in str(error), error
        else:
            raise AssertionError("not refused")
        assert doc.to_yaml() == b"b: 1\\n"
        """)


def test_a_copy_nested_too_deep_is_refused():
    """A copy that would nest deeper than a load accepts raises, and nothing is written."""
    doc = load("a: " + "[" * 600 + "]" * 600 + "\n")
    node = doc["a"]
    for _ in range(599):
        node = node[0]
    with pytest.raises(ValueError, match="nest"):
        node.append(doc["a"])
    assert doc.to_yaml().decode() == "a: " + "[" * 600 + "]" * 600 + "\n"


FOLDED = [
    b">-\n  one\n  two\n",
    b">- # why\n  one\n  two\n",
    b"!t >\n  one\n  two\n\n  three\n",
    b"one\n  two\n",
    b'"one\n  two" # why\n',
    b"'one\n\n  two'\n",
]


@pytest.mark.parametrize("text", FOLDED)
def test_a_copied_text_keeps_its_lines(text):
    """A text over more lines is copied line for line, also as the value of a key."""
    doc = yamlrocks.loads(b"src: " + text + b"old: 1\n", option=RT)
    doc["new"] = doc.node["src"]
    doc["old"] = doc.node["src"]
    # The key that was there keeps its own comment, which is none.
    plain = text.replace(b" # why", b"")
    assert doc.to_yaml() == b"src: " + text + b"old: " + plain + b"new: " + text
    assert yamlrocks.loads(doc.to_yaml(), option=RT).to_dict() == doc.to_dict()


def test_an_edited_copy_of_a_text_is_written_anew():
    """The lines a text was copied with are not those of what an edit makes of it."""
    doc = yamlrocks.loads(b"src: >- # why\n  one\n  two\n", option=RT)
    for key in ("value", "style", "comment"):
        doc[key] = doc.node["src"]
    doc["value"] = "three"
    doc.node["style"].style = "double"
    doc.node["comment"].comment = "because"

    written = doc.to_yaml().decode()
    assert "value: >- # why\n  three\n" in written
    assert 'style: "one two"' in written
    assert "comment: >- # because\n" in written
    assert yamlrocks.loads(written) == doc.to_dict()


def test_an_alias_inside_a_written_out_definition_is_written_out():
    """The copy of an alias holds no alias to a part of what it was written out from."""
    source = b"base: &b {a: &x [1], ref: *x, far: *y}\nto: &t 0\nsrc: *b\n"
    doc = yamlrocks.loads(b"y: &y 2\n" + source, option=RT)
    doc["to"] = doc.node["src"]
    assert b"to: &t {a: [1], ref: [1], far: *y}\n" in doc.to_yaml()

    doc["base"]["a"].append(9)
    assert doc["to"].to_dict() == {"a": [1], "ref": [1], "far": 2}


def test_only_the_written_out_part_drops_its_anchors():
    """An alias next to a written out definition can still name a part of the original."""
    origin = b"x: &t [0]\nin: {base: &b {a: &x [1], ref: *x}}\n"
    doc = yamlrocks.loads(origin + b"src: [*b, *x]\nto: &b 5\n", option=RT)
    doc["last"] = doc.node["src"]
    assert doc.to_yaml().endswith(b"last: [{a: [1], ref: [1]}, *x]\n")


@pytest.mark.parametrize("holder", ["[*b]", "{k: *b}", "\n- *b", "*b"])
@pytest.mark.parametrize("style", ["double", "folded"])
def test_a_restyled_text_is_copied_in_its_new_style(holder, style):
    """The lines a text had before it got another style do not come back in a copy."""
    source = f"base: &b |\n  one\n  two\nsrc: {holder}\n"
    origin = yamlrocks.loads(source, option=RT)
    origin.node["base"].style = style
    doc = yamlrocks.loads(b"z: 1\n", option=RT)
    doc["n"] = origin.node["src"]

    assert b"|" not in doc.to_yaml()
    assert yamlrocks.loads(doc.to_yaml()) == {"z": 1, "n": origin.to_dict()["src"]}


@pytest.mark.parametrize("text", [">- # old\n  one\n  two", "'one\n\n  two' # old"])
def test_a_text_with_another_comment_is_copied_with_its_lines(text):
    """A new comment leaves the text as it was, so the copy has its lines and that comment."""
    doc = yamlrocks.loads(f"src: {text}\n", option=RT)
    doc.node["src"].comment = "new"
    doc["n"] = doc.node["src"]
    doc["l"] = [doc.node["src"]]

    text = text.replace("old", "new")
    assert doc.to_yaml().decode().endswith(f"\nn: {text}\nl:\n- {text}\n")


@pytest.mark.parametrize(("own", "kept"), [(" # own", " # own"), ("", "")])
def test_a_written_out_block_text_has_the_comment_of_the_alias(own, kept):
    """The comment behind the header is around the definition, so it stays there."""
    origin = yamlrocks.loads(
        f"base: &b >- # base\n  one\n  two\nsrc:\n- *b{own}\n", option=RT
    )
    doc = yamlrocks.loads(b"z: 1\n", option=RT)
    doc["n"] = origin.node["src"]
    assert doc.to_yaml().decode() == f"z: 1\nn:\n- >-{kept}\n  one\n  two\n"


def test_a_text_that_becomes_a_document_keeps_its_lines():
    """The document of a stream takes a copied text line for line, like any other place."""
    origin = yamlrocks.loads(b"src: >-\n  one\n  two\n", option=RT)
    stream = yamlrocks.loads(b"--- 1\n--- 2\n", option=RT)
    stream[0] = origin.node["src"]
    assert stream.to_yaml() == b"--- >-\n  one\n  two\n--- 2\n"


def test_lists_that_hold_each_other_twice_are_looked_into_once():
    """A value that is refused is refused at once, however often its parts are shared."""
    doc = yamlrocks.loads(b"a: 1\n", option=RT)
    shared = [None]
    for _ in range(60):
        shared = [shared, {"k": shared}]
    with pytest.raises(TypeError, match="cannot convert"):
        doc["x"] = [object(), shared]
    with pytest.raises(TypeError, match="cannot convert"):
        doc["x"] = [object(), shared, doc.node["a"]]
    assert doc.to_yaml() == b"a: 1\n"


def test_a_list_that_holds_itself_is_refused():
    """A cycle has no end to copy, with a parsed node in it or without one."""
    doc = yamlrocks.loads(b"a: 1\n", option=RT)
    for items in ([], [doc.node["a"]]):
        items.append(items)
        with pytest.raises(ValueError, match="too deeply nested"):
            doc["x"] = items
    assert doc.to_yaml() == b"a: 1\n"


def test_a_flow_collection_over_lines_keeps_them():
    """A copied flow collection keeps its lines and last comma, indented for its new place."""
    text = "deep:\n  er:\n    src: [\n        a,\n\n        b,\n      ]\nlist:\n  - 1\n"
    doc = yamlrocks.loads(text, option=RT)
    node = doc.node["deep"]["er"]["src"]

    doc["top"] = node
    doc["list"].append(node)

    assert doc.to_yaml().decode() == (
        text
        + "  - [\n      a,\n\n      b,\n    ]\n"
        + "top: [\n    a,\n\n    b,\n  ]\n"
    )
