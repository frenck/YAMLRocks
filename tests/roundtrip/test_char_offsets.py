"""Offsets in characters, which index the source as a Python ``str``."""

import pytest

import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP

# One, two, three and four bytes a character, and a value on several lines.
WIDE = "é: 'ü'\n日本: [ä, \"🎉\", x] # ñ\n🎉b: |\n  ö\n  text\nlast: &å end\n"


def tree_nodes(node):
    """`node` of a `to_tree()` snapshot and every node below it."""
    yield node
    if node.kind == "mapping":
        for key, value in node.value:
            yield from tree_nodes(key)
            yield from tree_nodes(value)
    elif node.kind == "sequence":
        for item in node.value:
            yield from tree_nodes(item)


def assert_slices_alike(nodes, text):
    """Both kinds of offsets of every node cut the same out of `text`."""
    encoded = text.encode()
    for node in nodes:
        in_bytes = encoded[node.offset : node.end_offset].decode()
        assert text[node.char_offset : node.end_char_offset] == in_bytes
        assert len(encoded[: node.offset].decode()) == node.char_offset


def test_offsets_index_the_string():
    """A cursor on a value and on a key slice the source as a `str`."""
    doc = yamlrocks.loads(WIDE, option=RT)

    emoji = doc.node["日本"][1]
    assert WIDE[emoji.char_offset : emoji.end_char_offset] == '"🎉"'
    assert emoji.char_offset < emoji.offset

    key = doc.node["🎉b"].key
    assert WIDE[key.char_offset : key.end_char_offset] == "🎉b"


@pytest.mark.parametrize("prefix", ["", "\ufeff", "# é" + "ü" * 300 + "\n"])
@pytest.mark.parametrize("line_break", ["\n", "\r\n"])
def test_tree_nodes_have_them(prefix, line_break):
    """Every node of a snapshot slices the source, wherever its text starts."""
    text = (prefix + WIDE).replace("\n", line_break)
    tree = yamlrocks.loads(text, option=RT).to_tree()
    nodes = list(tree_nodes(tree))
    assert len(nodes) == 12
    assert_slices_alike(nodes, text)


def test_ascii_offsets_are_equal():
    """A character of an ASCII source is a byte."""
    doc = yamlrocks.loads("a: [1, 'two']\n", option=RT)
    node = doc.node["a"][1]
    assert (node.char_offset, node.end_char_offset) == (7, 12)
    assert (node.offset, node.end_offset) == (7, 12)


@pytest.mark.parametrize("encoding", ["utf-16", "utf-16-le", "utf-32"])
def test_another_encoding_counts_the_decoded_text(encoding):
    """A UTF-16 or UTF-32 source is indexed as the text it holds."""
    text = "\ufeff" + WIDE if encoding == "utf-16-le" else WIDE
    raw = text.encode(encoding)
    decoded = raw.decode(encoding if encoding == "utf-16-le" else encoding + "-le")
    node = yamlrocks.loads(raw, option=RT).node["日本"][1]
    assert decoded[node.char_offset : node.end_char_offset] == '"🎉"'


def test_documents_of_a_stream_count_from_its_start():
    """A later document of `loads_all` counts the characters before it."""
    stream = "é: ü\n---\nö: [ä, 'ß']\n--- # ñ\n日: 本\n"
    documents = yamlrocks.loads_all(stream, option=RT)
    assert len(documents) == 3
    for document in documents:
        assert_slices_alike(tree_nodes(document.to_tree()), stream)

    last = documents[2].node["日"]
    assert stream[last.char_offset : last.end_char_offset] == "本"
    # The text of the stream is shared, and each still writes only its own.
    assert documents[1].to_yaml().decode() == "---\nö: [ä, 'ß']\n"


def test_offsets_survive_a_deleted_document():
    """The other documents keep their place once one is deleted."""
    stream = "é: ü\n---\nö: ä\n"
    doc = yamlrocks.loads(stream, option=RT)
    del doc[0]
    node = doc.node["ö"]
    assert stream[node.char_offset : node.end_char_offset] == "ä"
    assert doc.to_yaml().decode().count("ü") == 0


def test_offsets_count_in_the_included_file(tmp_path):
    """A node of an included file is indexed in the text of that file."""
    sub = "ü: 'ö'\nz: ß\n"
    main = "ä: 日本\né: !include sub.yaml\ns: !secret pw\n"
    (tmp_path / "sub.yaml").write_bytes(sub.encode())
    (tmp_path / "secrets.yaml").write_bytes("ñ: 1\npw: x\n".encode())
    (tmp_path / "main.yaml").write_bytes(main.encode())
    options = RT | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS
    doc = yamlrocks.load(tmp_path / "main.yaml", option=options)

    included = doc.node["é"]["z"]
    assert sub[included.char_offset : included.end_char_offset] == "ß"
    assert sub[included.key.char_offset : included.key.end_char_offset] == "z"

    # A secret stands where its directive names it.
    secret = doc.node["s"]
    assert secret.value == "x"
    assert main[secret.char_offset : secret.end_char_offset] == "pw"

    texts = {"main.yaml": main, "sub.yaml": sub}
    nodes = list(tree_nodes(doc.to_tree()))
    for name, text in texts.items():
        in_file = [node for node in nodes if node.file.endswith(name)]
        assert len(in_file) > 4
        assert_slices_alike(in_file, text)


def test_a_copy_keeps_counting_in_its_own_file(tmp_path):
    """An include copied into another document brings its text along."""
    sub = "ü: 'ö'\nz: ß\n"
    (tmp_path / "sub.yaml").write_bytes(sub.encode())
    options = {"option": RT | yamlrocks.OPT_INCLUDES, "include_dir": tmp_path}
    source = yamlrocks.loads("a: !include sub.yaml\n", **options)
    target = yamlrocks.loads("日本: 1\n", **options)
    target["日本"] = source["a"]
    node = target.node["日本"]["z"]
    assert node.file == source.node["a"]["z"].file
    assert (node.char_offset, node.end_char_offset) == (
        source.node["a"]["z"].char_offset,
        source.node["a"]["z"].end_char_offset,
    )


def test_an_edit_does_not_move_them():
    """Offsets stay those of the loaded text, and an edited value has none."""
    doc = yamlrocks.loads("é: ü\nö: ä\n", option=RT)
    doc["é"] = "something longer"
    edited, other = doc.node["é"], doc.node["ö"]
    assert (edited.char_offset, edited.end_char_offset) == (0, 0)
    assert (other.char_offset, other.end_char_offset) == (8, 9)


def test_a_snapshot_outlives_its_document():
    """Offsets are counted when asked for, also without the document."""
    doc = yamlrocks.loads(WIDE, option=RT)
    tree = doc.to_tree()
    doc["é"] = 1
    del doc
    assert_slices_alike(tree_nodes(tree), WIDE)


def test_a_stale_cursor_raises():
    """A cursor whose entry is gone has no offsets."""
    doc = yamlrocks.loads("é: ü\nb: 1\n", option=RT)
    node = doc.node["é"]
    del doc["é"]
    with pytest.raises(KeyError):
        _ = node.char_offset
    with pytest.raises(KeyError):
        _ = node.end_char_offset


DIRECTIVES = """\
é: 1
s: !secret pw
l: !secret 'lïst'
e: !env_var YAMLROCKS_TEXT
d: !env_var YAMLROCKS_UNSET äö b
m: !env_var YAMLROCKS_UNSET
n: !secret nïks
i: !include_dir_named dïr
z: end
"""


@pytest.fixture
def directives(tmp_path, monkeypatch):
    """Load a text with `DIRECTIVES` resolved, the missing ones as null."""
    secrets = "# ñ\nother: longer than its name\npw: 'hallo, wörld'\nlïst: [ä, ö]\n"
    (tmp_path / "secrets.yaml").write_bytes(secrets.encode())
    (tmp_path / "dïr").mkdir()
    (tmp_path / "dïr" / "a.yaml").write_bytes("ü: ö\n".encode())
    (tmp_path / "dïr" / "empty.yaml").write_bytes(b"")
    monkeypatch.setenv("YAMLROCKS_TEXT", "a longer text than the name")
    monkeypatch.delenv("YAMLROCKS_UNSET", raising=False)
    option = (
        RT
        | yamlrocks.OPT_INCLUDES
        | yamlrocks.OPT_SECRETS
        | yamlrocks.OPT_ENV_VAR
        | yamlrocks.OPT_SECRET_NOT_FOUND_WARN
        | yamlrocks.OPT_ENV_VAR_NOT_FOUND_WARN
    )

    def load(text):
        return yamlrocks.loads(text, option=option, include_dir=tmp_path)

    return load


@pytest.mark.filterwarnings("ignore")
def test_a_resolved_directive_stands_where_it_is_written(directives):
    """Its position covers what is behind the tag, not what it resolved to."""
    doc = directives(DIRECTIVES)
    assert doc.node["s"].value == "hallo, wörld"
    written = {
        "s": "pw",
        "l": "'lïst'",
        "e": "YAMLROCKS_TEXT",
        "d": "YAMLROCKS_UNSET äö b",
        "m": "YAMLROCKS_UNSET",
        "n": "nïks",
        "i": "dïr",
        "z": "end",
    }
    in_tree = {key.value: value for key, value in doc.to_tree().value}
    lines = DIRECTIVES.splitlines()
    for key, text in written.items():
        for node in (doc.node[key], in_tree[key]):
            assert DIRECTIVES[node.char_offset : node.end_char_offset] == text
            cut = DIRECTIVES.encode()[node.offset : node.end_offset]
            assert cut.decode() == text
            line, column, end_line, end_column = node.range()
            assert line == end_line
            assert lines[line - 1][column - 1 : end_column - 1] == text


@pytest.mark.filterwarnings("ignore")
@pytest.mark.parametrize("key", ["s", "l", "e", "d", "i"])
def test_a_copied_directive_has_no_position(directives, key):
    """A copy is not in the loaded text, in this document or another one."""
    source = directives(DIRECTIVES)
    target = directives("é: 1\nx: 0\n")
    for doc, place in ((source, "z"), (target, "x")):
        doc[place] = source.node[key]
        copy = doc.node[place]
        assert copy.source_tag == source.node[key].source_tag
        assert (copy.char_offset, copy.end_char_offset) == (0, 0)
        assert (copy.offset, copy.end_offset) == (0, 0)
        assert copy.range() == (1, 1, 1, 1)


def test_a_detached_alias_has_no_position():
    """The copy an alias becomes is not where its anchor is defined."""
    doc = yamlrocks.loads("é: &a [ü, ö]\nb: *a\n", option=RT)
    copy = doc.node["b"].detach()
    for node in (copy, copy[1]):
        assert (node.offset, node.end_offset) == (0, 0)
        assert (node.char_offset, node.end_char_offset) == (0, 0)


@pytest.mark.filterwarnings("ignore")
@pytest.mark.parametrize("extra", [{}, {"new": 1}])
def test_what_an_edit_leaves_in_place_keeps_its_position(directives, extra):
    """Assigning a mapping back keeps its directives, their keys and cursors."""
    text = "é: 1\nm:\n  ä: !secret pw\n  b: !secret other\n  c: !env_var ö x\n"
    doc = directives(text)
    doc["m"] = doc["m"].to_dict() | extra
    cursors = {key: doc.node["m"][key] for key in ("ä", "b", "c")}
    values = {key: cursor.value for key, cursor in cursors.items()}

    for key, written in (("ä", "pw"), ("b", "other"), ("c", "ö x")):
        cursor = cursors[key]
        assert text[cursor.char_offset : cursor.end_char_offset] == written
        name = cursor.key
        assert text[name.char_offset : name.end_char_offset] == key

    # The entries behind a deleted one move up, and a cursor follows its own.
    del doc["m"]["ä"]
    assert cursors["b"].value == values["b"]
    assert cursors["c"].value == values["c"]


@pytest.mark.filterwarnings("ignore")
@pytest.mark.parametrize("key", ["s", "l", "e", "d", "i"])
def test_a_directive_copied_to_the_root_has_no_position(directives, key):
    """The root of a document is a place like any other for a copy."""
    source = directives(DIRECTIVES)
    target = directives("é: 1\n")
    target.node.value = source.node[key]
    root = target.node
    assert root.source_tag == source.node[key].source_tag
    assert (root.offset, root.end_offset) == (0, 0)
    assert (root.char_offset, root.end_char_offset) == (0, 0)

    target = directives("é: 1\n")
    target.node.value = {"k": source.node[key]}
    assert target.node["k"].range() == (1, 1, 1, 1)


@pytest.mark.filterwarnings("ignore")
def test_what_a_copied_directory_holds(directives):
    """Its files keep their positions, and an empty one stands nowhere."""
    source = directives(DIRECTIVES)
    empty = source.node["i"]["empty"]
    assert DIRECTIVES[empty.char_offset : empty.end_char_offset] == "dïr"

    target = directives("é: 1\nx: 0\n")
    target["x"] = source.node["i"]
    copy = target.node["x"]
    assert copy["empty"].range() == (1, 1, 1, 1)
    assert (copy["empty"].offset, copy["empty"].end_offset) == (0, 0)
    assert copy["a"]["ü"].range() == source.node["i"]["a"]["ü"].range() == (1, 4, 1, 5)
