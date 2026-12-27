"""Saving an edit inside the content of a ``!secret``.

A ``!secret`` that names a mapping or a list can be edited inside. The edit goes
to the ``secrets.yaml`` the value was read from, and the document keeps the
directive. The rest of ``secrets.yaml`` stays as it is, byte for byte.

See ``test_directive_assignment`` for assigning over the directive itself.
"""

from __future__ import annotations

import os
import stat
import sys

import pytest

import yamlrocks

BEFORE = "# Top\nodd: {a: 1,   b: [x,  y]}   # odd\n\n\n"
AFTER = "\n# Below\nlist:   [ 1,2 ,3 ]\ntext: |\n   keep\n     this\nlast:    'q'\n"

BLOCK = "login: # The router\n  user: guest  # name\n  # The port\n  port: 1\n"
FLOW = "login: {user: guest, port: 1}  # router\n"
LIST = "login:\n- user\n\n- guest # two\n- port\n"

OPTIONS = (
    yamlrocks.OPT_ROUND_TRIP
    | yamlrocks.OPT_INCLUDES
    | yamlrocks.OPT_SECRETS
    | yamlrocks.OPT_ENV_VAR
)

MAIN = b"# Main\nkey:   !secret login  # keep\n"


@pytest.fixture
def load(tmp_path):
    """Load a source as ``config.yaml``, next to the given secrets."""

    def load_source(secrets, source=MAIN, option=0):
        (tmp_path / "secrets.yaml").write_bytes(secrets.encode())
        path = tmp_path / "config.yaml"
        path.write_bytes(source)
        return yamlrocks.load(path, option=OPTIONS | option)

    return load_source


@pytest.fixture
def secrets_file(tmp_path):
    """The ``secrets.yaml`` that ``load`` writes."""
    return tmp_path / "secrets.yaml"


def assert_saves(doc, secrets_file, written, source=MAIN):
    """Saving writes just ``secrets.yaml``, and it reads back as edited."""
    edited = doc.to_dict()
    assert doc.to_yaml() == source
    assert doc.save() == [str(secrets_file)]
    assert secrets_file.read_bytes().decode() == written
    assert doc.to_yaml() == source
    assert yamlrocks.load(doc.origin, option=OPTIONS).to_dict() == edited


def assert_refused(doc, secrets_file, match):
    """Every way to write raises, names the file, and leaves it alone."""
    before = secrets_file.read_bytes()
    for write in (
        doc.save,
        lambda: yamlrocks.dump_includes(doc, include_dir=secrets_file.parent),
        lambda: yamlrocks.dump_includes_map(doc),
    ):
        with pytest.raises(yamlrocks.YAMLRocksIncludeError, match=match) as raised:
            write()
        assert "secrets.yaml" in str(raised.value)
    assert secrets_file.read_bytes() == before


# -- What an edit writes ------------------------------------------------------


def set_port(content):
    """Give an existing key another value."""
    content["port"] = 2


def add_host(content):
    """Add a key."""
    content["host"] = "example"


def remove_user(content):
    """Remove the first key."""
    del content["user"]


def remove_port(content):
    """Remove the last key."""
    del content["port"]


def empty(content):
    """Remove every key."""
    del content["user"]
    del content["port"]


@pytest.mark.parametrize(
    ("secret", "edit", "written"),
    [
        (BLOCK, set_port, BLOCK.replace("1", "2")),
        (BLOCK, add_host, BLOCK + "  host: example\n"),
        (BLOCK, remove_user, "login: # The router\n  # The port\n  port: 1\n"),
        (BLOCK, remove_port, "login: # The router\n  user: guest  # name\n"),
        (FLOW, set_port, FLOW.replace("1", "2")),
        (FLOW, add_host, "login: {user: guest, port: 1, host: example}  # router\n"),
        (FLOW, remove_user, "login: {port: 1}  # router\n"),
        (FLOW, remove_port, "login: {user: guest}  # router\n"),
        (FLOW, empty, "login: {}  # router\n"),
        (LIST, lambda items: items.pop(), LIST.replace("- port\n", "")),
        (LIST, lambda items: items.append("new"), LIST + "- new\n"),
        (
            LIST,
            lambda items: items.insert(0, "new"),
            LIST.replace("\n", "\n- new\n", 1),
        ),
    ],
)
def test_an_edit_changes_only_its_own_entry(load, secrets_file, secret, edit, written):
    """The other entries keep their text, odd spacing in flow style included."""
    doc = load(BEFORE + secret + AFTER)
    edit(doc["key"])
    assert_saves(doc, secrets_file, BEFORE + written + AFTER)


@pytest.mark.parametrize(
    ("secret", "written"),
    [
        (BLOCK, BLOCK.replace("  # name", " # note")),
        (FLOW, "login: {\n    user: guest, # note\n    port: 1\n  }  # router\n"),
    ],
)
def test_a_comment_inside_a_secret_is_saved(load, secrets_file, secret, written):
    """A comment set through the cursor goes to the file as a value does."""
    doc = load(BEFORE + secret + AFTER)
    doc.node["key"]["user"].comment = "note"
    assert_saves(doc, secrets_file, BEFORE + written + AFTER)


def test_an_edit_deep_inside_a_secret_is_saved(load, secrets_file):
    """Any depth of the content is covered, through a view as well."""
    doc = load("hosts:\n- name: a\n  up: true\n", b"key: !secret hosts\n")
    first = doc["key"][0]
    first["up"] = False
    assert_saves(
        doc, secrets_file, "hosts:\n- name: a\n  up: false\n", b"key: !secret hosts\n"
    )


def test_a_secrets_file_in_flow_style(load, secrets_file):
    """In a file that is one flow mapping, a removed key goes and the rest stays."""
    doc = load("{other: x, login: {user: guest, port: 1}, last: [1, 2]}  # all\n")
    del doc["key"]["port"]
    assert_saves(
        doc, secrets_file, "{other: x, login: {user: guest}, last: [1, 2]}  # all\n"
    )


@pytest.mark.parametrize(
    ("edit", "written"),
    [
        (set_port, "odd: [ 1 ]\nlogin:\n  user: guest\n  port: 2"),
        (add_host, "odd: [ 1 ]\nlogin:\n  user: guest\n  port: 1\n  host: example"),
        (remove_port, "odd: [ 1 ]\nlogin:\n  user: guest"),
        (empty, "odd: [ 1 ]\nlogin: {}"),
    ],
)
def test_a_missing_final_line_break_stays_missing(load, secrets_file, edit, written):
    """A file that does not end in a line break does not get one."""
    doc = load("odd: [ 1 ]\nlogin:\n  user: guest\n  port: 1")
    edit(doc["key"])
    assert_saves(doc, secrets_file, written)


@pytest.mark.parametrize("secret", [BLOCK, FLOW])
@pytest.mark.parametrize("edit", [set_port, remove_port])
def test_blank_lines_at_the_end_stay(load, secrets_file, secret, edit):
    """Blank lines below the last entry are kept, also when that is edited."""
    doc = load("odd: [ 1 ]\n" + secret + "\n\n")
    edit(doc["key"])
    doc.save()
    text = secrets_file.read_text()
    assert text.startswith("odd: [ 1 ]\nlogin:")
    assert text.endswith("\n\n\n") and not text.endswith("\n\n\n\n")
    assert yamlrocks.load(doc.origin, option=OPTIONS).to_dict() == doc.to_dict()


@pytest.mark.parametrize("edit", [set_port, add_host, remove_user])
@pytest.mark.parametrize("line_break", ["\r\n", "\r"])
@pytest.mark.parametrize("mark", ["", "\ufeff"])
def test_line_breaks_and_byte_order_mark_stay(
    load, secrets_file, edit, line_break, mark
):
    """The file keeps the line break it uses, and a byte order mark."""
    doc = load(mark + (BEFORE + FLOW + AFTER).replace("\n", line_break))
    edit(doc["key"])
    doc.save()
    text = secrets_file.read_bytes().decode()
    before = mark + BEFORE.replace("\n", line_break)
    assert text.startswith(before + "login: {")
    assert text.endswith(AFTER.replace("\n", line_break))
    assert "\n" not in text.replace(line_break, "")
    assert yamlrocks.load(doc.origin, option=OPTIONS).to_dict() == doc.to_dict()


@pytest.mark.parametrize(
    "end", ["...\n", "# End\n...", "...  # end\n---\nmore:   [ 1 ]\n", "---\nx"]
)
def test_the_markers_and_directives_of_the_file_stay(load, secrets_file, end):
    """A version, the document markers and a document behind are part of the rest."""
    text = "%YAML 1.2\n---\nodd: [ 1 ]\nlogin: {user: guest, port: 1}\n" + end
    doc = load(text)
    del doc["key"]["port"]
    assert_saves(doc, secrets_file, text.replace(", port: 1", ""))


def test_two_secrets_of_one_file_are_saved_together(load, secrets_file):
    """Edits to two entries of a file end up in one write."""
    source = b"a: !secret first\nb: !secret second\n"
    doc = load("first: {n: 1}\nodd: [ 1 ]\nsecond: {n: 1}\n", source)
    doc["a"]["m"] = 2
    doc["b"]["n"] = 3
    assert_saves(
        doc, secrets_file, "first: {n: 1, m: 2}\nodd: [ 1 ]\nsecond: {n: 3}\n", source
    )


def test_marker_like_text_in_an_edited_entry_is_text(load, secrets_file):
    """An indented `---` in a block scalar does not end the document."""
    text = "odd: [ 1 ]\nlogin:\n  note: |\n    ---\n    a\n  l: {a: 1, b: 2}\n...\n"
    doc = load(text)
    del doc["key"]["l"]["b"]
    assert_saves(doc, secrets_file, text.replace(", b: 2", ""))


def test_the_document_never_shows_the_content(load):
    """After an inner edit, the document still writes the directive alone."""
    source = b"key: !secret login\n"
    doc = load(BEFORE + BLOCK + AFTER, source)
    doc["key"]["user"] = "other"
    doc["new"] = 1
    written = source + b"new: 1\n"
    assert doc.to_yaml() == written
    doc.save()
    assert doc.to_yaml() == written


# -- Assigning the content back -----------------------------------------------


def test_assigning_the_edited_content_back_keeps_the_directive(load, secrets_file):
    """The value is the one the directive holds, so only the inner edit counts."""
    doc = load(BLOCK)
    doc["key"]["port"] = 2
    doc["key"] = doc["key"].to_dict()
    assert_saves(doc, secrets_file, BLOCK.replace("1", "2"))


def test_assigning_a_container_back_keeps_the_directive(load, secrets_file):
    """The same goes for a mapping that has the edited secret inside it."""
    source = b"wifi:\n  key: !secret login\n  ssid: home\n"
    doc = load(BLOCK, source)
    doc["wifi"]["key"]["port"] = 2
    doc["wifi"] = doc["wifi"].to_dict()
    assert doc.to_yaml() == source
    assert str(secrets_file) in doc.save()
    assert secrets_file.read_text() == BLOCK.replace("1", "2")


def test_a_replaced_secret_is_not_saved(load, secrets_file):
    """An edit goes along with the directive another value takes the place of."""
    doc = load(BLOCK)
    doc["key"]["port"] = 2
    doc["key"] = "other"
    assert doc.save() == [doc.origin]
    assert secrets_file.read_text() == BLOCK


# -- Saving more than once ----------------------------------------------------


def test_a_second_save_writes_nothing(load, secrets_file):
    """The file is written once for an edit, and again only for another one."""
    doc = load(BLOCK)
    doc["key"]["port"] = 2
    assert doc.save() == [str(secrets_file)]

    secrets_file.write_text("sentinel")
    assert doc.save() == []
    assert secrets_file.read_text() == "sentinel"

    # In bytes, as Windows would write other line breaks than the save did.
    secrets_file.write_bytes(BLOCK.replace("1", "2").encode())
    doc["key"]["user"] = "other"
    assert doc.save() == [str(secrets_file)]
    assert secrets_file.read_text() == BLOCK.replace("1", "2").replace("guest", "other")


def test_an_edit_set_back_after_a_save_is_saved(load, secrets_file):
    """The value from the load is an edit once the file holds another one."""
    doc = load(BLOCK)
    doc["key"]["port"] = 2
    doc.save()
    doc["key"]["port"] = 1
    assert doc.save() == [str(secrets_file)]
    assert secrets_file.read_text() == BLOCK


def test_a_saved_edit_survives_replacing_the_directive(load, secrets_file):
    """What a save wrote stays when a later one edits another secret."""
    doc = load(
        "first: {n: 1}\nsecond: {n: 1}\n", b"a: !secret first\nb: !secret second\n"
    )
    doc["a"]["n"] = 2
    doc.save()
    doc["a"] = "plain"
    doc["b"]["n"] = 3
    doc.save()
    assert secrets_file.read_text() == "first: {n: 2}\nsecond: {n: 3}\n"


# -- A file another program changed ---------------------------------------------


@pytest.fixture
def load_with_include(load, tmp_path):
    """A document with an edit in its root, in an include and in a secret."""

    def load_edited(secrets=BLOCK):
        (tmp_path / "part.yaml").write_bytes(b"a: 1\n")
        doc = load(secrets, MAIN + b"part: !include part.yaml\nroot: 1\n")
        doc["key"]["port"] = 2
        doc["part"]["a"] = 2
        doc["root"] = 2
        return doc

    return load_edited


def assert_stale(doc, tmp_path):
    """Both ways to write raise, and no file is written or changed."""
    files = {path: path.read_bytes() for path in tmp_path.iterdir()}
    emitted = doc.to_yaml()
    for write in (
        doc.save,
        lambda: yamlrocks.dump_includes(doc, include_dir=tmp_path),
    ):
        with pytest.raises(
            yamlrocks.YAMLRocksIncludeError, match=r"changed since .* load the document"
        ) as raised:
            write()
        assert "secrets.yaml" in str(raised.value)
    assert {path: path.read_bytes() for path in tmp_path.iterdir()} == files
    assert doc.to_yaml() == emitted
    assert doc["key"]["port"] == 2


@pytest.mark.parametrize(
    "changed",
    [
        BLOCK + "added: 1\n",
        BLOCK.replace("guest", "other"),
        "\ufeff" + BLOCK,
        BLOCK.replace("\n", "\r\n"),
        BLOCK.rstrip("\n"),
        "",
    ],
)
def test_a_changed_file_is_not_written_over(
    load_with_include, secrets_file, tmp_path, changed
):
    """Another program's change would be lost, however small it is."""
    doc = load_with_include()
    secrets_file.write_bytes(changed.encode())
    assert_stale(doc, tmp_path)


def test_a_file_that_is_no_longer_text_is_not_written_over(
    load_with_include, secrets_file, tmp_path
):
    """Content the load would refuse to read is a change as well."""
    doc = load_with_include()
    secrets_file.write_bytes(b"\xff\xfe")
    assert_stale(doc, tmp_path)


def test_a_deleted_file_is_not_written_again(load_with_include, secrets_file, tmp_path):
    """A file that is gone does not come back."""
    doc = load_with_include()
    secrets_file.unlink()
    assert_stale(doc, tmp_path)
    assert not secrets_file.exists()


@pytest.mark.skipif(sys.platform == "win32", reason="needs symlinks")
def test_a_symlink_to_another_file_is_not_written_over(
    load_with_include, secrets_file, tmp_path, tmp_path_factory
):
    """A link counts by what it leads to, and never when that is outside."""
    doc = load_with_include()
    outside = tmp_path_factory.mktemp("outside") / "secrets.yaml"
    outside.write_text(BLOCK)
    secrets_file.unlink()
    secrets_file.symlink_to(outside)
    assert_stale(doc, tmp_path)
    assert outside.read_text() == BLOCK

    secrets_file.unlink()
    (tmp_path / "other.yaml").write_text("login: {port: 5}\n")
    secrets_file.symlink_to(tmp_path / "other.yaml")
    assert_stale(doc, tmp_path)


def test_a_file_written_again_with_the_same_text_is_no_change(
    load_with_include, secrets_file, tmp_path
):
    """The text counts, so a new file with the same one is written over."""
    doc = load_with_include("\ufeff" + BLOCK)
    secrets_file.unlink()
    secrets_file.write_bytes(("\ufeff" + BLOCK).encode())
    assert len(doc.save()) == 3
    assert secrets_file.read_bytes().decode() == "\ufeff" + BLOCK.replace("1", "2")
    assert (tmp_path / "part.yaml").read_bytes() == b"a: 2\n"


def test_a_change_to_a_file_without_an_edit_does_not_matter(load, secrets_file):
    """Only a file about to be written is checked."""
    doc = load(BLOCK, MAIN + b"root: 1\n")
    doc["root"] = 2
    secrets_file.write_text("added: 1\n")
    assert doc.save() == [doc.origin]
    assert yamlrocks.dump_includes_map(doc) == {}
    assert secrets_file.read_text() == "added: 1\n"


def test_previews_do_not_look_at_the_disk(load, secrets_file):
    """What would be written is told from the load, whatever is there now."""
    doc = load(BLOCK)
    doc["key"]["port"] = 2
    secrets_file.unlink()
    assert doc.to_yaml() == MAIN
    assert yamlrocks.dump_includes_map(doc) == {
        str(secrets_file): BLOCK.replace("1", "2").encode()
    }


def dump(doc):
    """Write with the function that takes the document."""
    yamlrocks.dump_includes(doc)


@pytest.mark.parametrize("first", [yamlrocks.YAMLRocksDocument.save, dump])
@pytest.mark.parametrize("second", [yamlrocks.YAMLRocksDocument.save, dump])
def test_the_check_goes_by_what_was_written_last(load, secrets_file, first, second):
    """The document's own write is no change, and one on top of it is."""
    doc = load(BLOCK)
    doc["key"]["port"] = 2
    first(doc)
    doc["key"]["port"] = 3
    second(doc)
    written = BLOCK.replace("1", "3")
    assert secrets_file.read_text() == written

    for text in (BLOCK, written + "added: 1\n"):
        secrets_file.write_text(text)
        doc["key"]["port"] = 4
        for write in (first, second):
            with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="changed since"):
                write(doc)
        assert secrets_file.read_text() == text


def test_dumping_twice_writes_once(load, secrets_file):
    """Like `save()`, `dump_includes()` leaves a file it already wrote alone."""
    doc = load(BLOCK)
    doc["key"]["port"] = 2
    dump(doc)
    secrets_file.write_text("sentinel")
    dump(doc)
    assert doc.save() == []
    assert secrets_file.read_text() == "sentinel"


# -- One secret in several places ---------------------------------------------

TWICE = b"a: !secret login\nb: !secret login\n"


def test_an_unedited_copy_does_not_matter(load, secrets_file):
    """The edited one is written; the other reads the old value until a reload."""
    doc = load(BLOCK, TWICE)
    doc["a"]["port"] = 2
    assert doc.save() == [str(secrets_file)]
    assert secrets_file.read_text() == BLOCK.replace("1", "2")
    assert doc["b"]["port"] == 1
    assert yamlrocks.load(doc.origin, option=OPTIONS)["b"]["port"] == 2


def test_equal_edits_are_saved(load, secrets_file):
    """Two copies with the same edit agree on what to write."""
    doc = load(BLOCK, TWICE)
    doc["a"]["port"] = 2
    doc["b"]["port"] = 2
    assert_saves(doc, secrets_file, BLOCK.replace("1", "2"), TWICE)


def test_conflicting_edits_are_refused(load, secrets_file):
    """One entry cannot hold two different versions."""
    doc = load(BLOCK, TWICE)
    doc["a"]["port"] = 2
    doc["b"]["port"] = 3
    assert_refused(doc, secrets_file, "'login' .* conflicting edits")


# -- What cannot be written ---------------------------------------------------

LINKED = "base: &base {x: 1}\nlogin: {y: *base, port: 1}\n"
MERGED = "base: &base {x: 1}\nlogin: {<<: *base, port: 1}\n"


@pytest.mark.parametrize("secrets", [LINKED, MERGED])
def test_a_secret_with_an_alias_is_refused(load, secrets_file, secrets):
    """The resolved content does not tell an edit to the anchor from one here."""
    doc = load(secrets)
    doc["key"]["port"] = 2
    assert_refused(doc, secrets_file, "'login' .* alias or a merge key")


def test_a_secret_that_defines_an_anchor_can_be_edited(load, secrets_file):
    """An anchor another entry refers to is fine while it stays what it is."""
    text = "login: {user: &user guest, port: 1}\nother: *user\n"
    doc = load(text)
    doc["key"]["port"] = 2
    assert_saves(doc, secrets_file, text.replace("1", "2"))


def test_removing_an_anchor_in_use_is_refused(load, secrets_file):
    """An alias in another entry would refer to nothing."""
    doc = load("login: {user: &user guest, port: 1}\nother: *user\n")
    del doc["key"]["user"]
    assert_refused(doc, secrets_file, r"alias '\*user' on line 2")


def test_an_alias_of_an_anchor_further_down_is_refused(load, secrets_file):
    """An alias to an anchor in another secret is not written."""
    doc = load(
        "first: {n: 1}\nsecond: {n: &x 1}\n", b"b: !secret second\na: !secret first\n"
    )
    doc.node["a"]["n"].make_alias("x")
    assert_refused(doc, secrets_file, r"alias '\*x' .* outside that secret")


def test_an_env_var_has_no_content_to_edit(load, secrets_file, monkeypatch):
    """The value of an !env_var is a string, and there is no file to write."""
    monkeypatch.setenv("YAMLROCKS_TOKEN", "abc")
    source = b"key: !env_var YAMLROCKS_TOKEN\n"
    doc = load(BLOCK, source)
    with pytest.raises(TypeError):
        doc["key"]["x"] = 1
    with pytest.raises(ValueError, match="!env_var"):
        doc.node["key"].style = "single"
    assert doc.save() == []
    assert doc.to_yaml() == source


# -- Which file, and where ----------------------------------------------------


def test_the_file_of_a_parent_directory_is_written(load, secrets_file, tmp_path):
    """The edit goes to the file that defined the secret, not to a nearer one."""
    nested = tmp_path / "nested"
    nested.mkdir()
    (nested / "secrets.yaml").write_text("other: 1\n")
    (nested / "part.yaml").write_bytes(b"key: !secret login\n")
    doc = load(BLOCK, b"part: !include nested/part.yaml\n")
    doc["part"]["key"]["port"] = 2
    assert doc.save() == [str(secrets_file)]
    assert secrets_file.read_text() == BLOCK.replace("1", "2")
    assert (nested / "secrets.yaml").read_text() == "other: 1\n"
    assert (nested / "part.yaml").read_bytes() == b"key: !secret login\n"


def test_dump_includes_writes_an_edited_secrets_file(load, secrets_file, tmp_path):
    """The two functions report `secrets.yaml` only with an edit in it."""
    (tmp_path / "part.yaml").write_bytes(b"a: 1\n")
    doc = load(BLOCK, MAIN + b"part: !include part.yaml\n")
    assert str(secrets_file) not in yamlrocks.dump_includes_map(doc)

    doc["key"]["port"] = 2
    written = BLOCK.replace("1", "2")
    assert yamlrocks.dump_includes_map(doc)[str(secrets_file)] == written.encode()
    assert secrets_file.read_text() == BLOCK

    yamlrocks.dump_includes(doc, include_dir=tmp_path)
    assert secrets_file.read_text() == written
    assert (tmp_path / "part.yaml").read_bytes() == b"a: 1\n"


def test_a_document_from_bytes_writes_through_dump_includes(secrets_file, tmp_path):
    """A document that has no path of its own can still write its secrets."""
    secrets_file.write_text(BLOCK)
    option = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_SECRETS
    doc = yamlrocks.loads(MAIN, option=option, include_dir=tmp_path)
    doc["key"]["port"] = 2
    yamlrocks.dump_includes(doc, include_dir=tmp_path)
    assert secrets_file.read_text() == BLOCK.replace("1", "2")


def test_saving_elsewhere_still_writes_the_secrets(load, secrets_file, tmp_path):
    """A document saved under another path holds the directive, not the edit."""
    doc = load(BLOCK)
    doc["key"]["port"] = 2
    copy = tmp_path / "copy.yaml"
    assert sorted(doc.save(str(copy))) == [str(copy), str(secrets_file)]
    assert copy.read_bytes() == MAIN
    assert secrets_file.read_text() == BLOCK.replace("1", "2")


@pytest.mark.skipif(sys.platform == "win32", reason="needs symlinks")
def test_a_file_that_moved_outside_the_base_is_refused(load, tmp_path):
    """A directory swapped for a symlink after the load gets no secrets."""
    base = tmp_path / "base"
    nested = base / "nested"
    nested.mkdir(parents=True)
    outside = tmp_path / "outside"
    outside.mkdir()
    (nested / "secrets.yaml").write_text(BLOCK)
    (nested / "part.yaml").write_bytes(b"key: !secret login\n")
    config = base / "config.yaml"
    config.write_bytes(b"part: !include nested/part.yaml\n")
    doc = yamlrocks.load(config, option=OPTIONS)
    doc["part"]["key"]["port"] = 2

    nested.rename(base / "moved")
    nested.symlink_to(outside)
    with pytest.raises(yamlrocks.YAMLRocksIncludeConfinementError):
        doc.save()
    with pytest.raises(yamlrocks.YAMLRocksIncludeConfinementError):
        yamlrocks.dump_includes(doc, include_dir=base)
    assert list(outside.iterdir()) == []


@pytest.mark.skipif(sys.platform == "win32", reason="needs POSIX permissions")
def test_the_permissions_of_the_file_stay(load, secrets_file):
    """A private file stays private."""
    doc = load(BLOCK)
    secrets_file.chmod(0o600)
    doc["key"]["port"] = 2
    doc.save()
    assert stat.S_IMODE(os.stat(secrets_file).st_mode) == 0o600


@pytest.mark.skipif(sys.platform == "win32", reason="needs symlinks")
def test_a_symlink_is_replaced_and_stays_private(load, secrets_file, tmp_path):
    """The file the link led to is left alone, and the new one is as private."""
    doc = load(BLOCK)
    real = tmp_path / "real.yaml"
    secrets_file.rename(real)
    real.chmod(0o600)
    secrets_file.symlink_to(real)
    doc["key"]["port"] = 2
    doc.save()
    assert not secrets_file.is_symlink()
    assert secrets_file.read_text() == BLOCK.replace("1", "2")
    assert stat.S_IMODE(os.stat(secrets_file).st_mode) == 0o600
    assert real.read_text() == BLOCK


# -- The upgrade from YAML 1.1 ------------------------------------------------

OLD = b"%YAML 1.1\n---\nkey: !secret login\n"
OLD_SECRETS = "other: yes\nlogin: {mode: 010, on: yes}\n"


def test_an_upgrade_leaves_the_secrets_file_alone(load, secrets_file):
    """The upgrade writes the document, not a file other documents may read."""
    doc = load(OLD_SECRETS, OLD, yamlrocks.OPT_UPGRADE_1_1)
    doc["new"] = 1
    assert doc.save() == [doc.origin]
    assert secrets_file.read_text() == OLD_SECRETS
    assert yamlrocks.dump_includes_map(doc) == {}


def test_an_edit_after_an_upgrade_is_the_only_change(load, secrets_file):
    """The spellings next to the edited value stay the ones the file has."""
    doc = load(OLD_SECRETS, OLD, yamlrocks.OPT_UPGRADE_1_1)
    doc["key"]["mode"] = 9
    assert str(secrets_file) in doc.save()
    assert secrets_file.read_text() == OLD_SECRETS.replace("010", "9")


def test_a_flow_mapping_rebuilt_after_an_upgrade_reads_the_same(load, secrets_file):
    """A key added in flow style writes that mapping anew, for either version."""
    doc = load(OLD_SECRETS, OLD, yamlrocks.OPT_UPGRADE_1_1)
    doc["key"]["new"] = "no"
    doc.save()
    assert secrets_file.read_text() == (
        'other: yes\nlogin: {mode: 8, true: true, new: "no"}\n'
    )
    for option in (yamlrocks.OPT_YAML_1_1, 0):
        read = yamlrocks.loads(secrets_file.read_bytes(), option=option)
        assert read["login"] == {"mode": 8, True: True, "new": "no"}


def test_a_saved_edit_stays_when_its_directive_goes(load, secrets_file):
    """Another use of the secret, still as loaded, does not undo what was saved."""
    doc = load(FLOW, b"a: !secret login\nb: !secret login\nz: 1\n")
    doc["a"]["port"] = 2
    doc.save()
    written = secrets_file.read_bytes()

    del doc["a"]
    doc["z"] = 2
    doc.save()
    assert secrets_file.read_bytes() == written


@pytest.mark.parametrize("edit", ["delete", "move"])
def test_an_anchor_that_moves_inside_a_secret_is_refused(load, secrets_file, edit):
    """An alias elsewhere in the file would mean another value without a word."""
    secrets = "login: {a: &x 1, b: &x 2}\nother: *x\n"
    doc = load(secrets, b"key: !secret login\n")
    if edit == "delete":
        del doc["key"]["b"]
    else:
        doc.node["key"]["b"].anchor = None
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match=r"alias '\*x'"):
        doc.save()
    assert secrets_file.read_text() == secrets


def test_a_secrets_file_that_is_included_as_well_saves_twice(load, secrets_file):
    """The include left the file alone, so it does not speak against the edit."""
    doc = load(FLOW, b"all: !include secrets.yaml\nkey: !secret login\n")
    doc["key"]["port"] = 2
    assert doc.save() == [str(secrets_file)]
    assert doc.save() == []
    assert secrets_file.read_text() == FLOW.replace("1", "2")


def test_a_merge_key_without_an_alias_is_written(load, secrets_file):
    """A mapping merged in place belongs to the secret alone, so it can be edited."""
    doc = load("login: {<<: {user: guest}, port: 1}\n")
    doc["key"]["port"] = 2
    doc.save()
    assert secrets_file.read_text() == "login: {<<: {user: guest}, port: 2}\n"


def test_a_comment_set_back_after_a_save_is_saved(load, secrets_file):
    """A use a save wrote from says what the secret holds, edited or not."""
    doc = load(BLOCK, b"key: !secret login\nother: !secret login\n")
    doc.node["key"]["port"].comment = "note"
    doc.save()
    assert "# note" in secrets_file.read_text()

    doc.node["key"]["port"].comment = None
    assert doc.save() == [str(secrets_file)]
    assert secrets_file.read_text() == BLOCK


def test_an_anchor_taken_off_around_another_is_refused(load, secrets_file):
    """The anchor on a collection comes after the ones inside it."""
    secrets = "login: {group: &x {child: &x 1}}\nother: *x\n"
    doc = load(secrets, b"key: !secret login\n")
    doc.node["key"]["group"].anchor = None
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match=r"alias '\*x'"):
        doc.save()
    assert secrets_file.read_text() == secrets


def test_an_anchored_item_that_shifts_is_still_itself(load, secrets_file):
    """Removing the item in front of it does not change what an alias means."""
    doc = load("login: [1, &x 2]\nother: *x\n", b"key: !secret login\n")
    del doc["key"][0]
    doc.save()
    assert secrets_file.read_text() == "login: [&x 2]\nother: *x\n"


def test_an_alias_above_the_secret_is_not_in_the_way(load, secrets_file):
    """It means an anchor above it, whatever the secret below does to its own."""
    secrets = "base: &x 0\nother: *x\nlogin: {a: &x 1, b: &x 2}\n"
    doc = load(secrets, b"key: !secret login\n")
    del doc["key"]["b"]
    doc.save()
    assert secrets_file.read_text() == secrets.replace(", b: &x 2", "")


def test_one_of_two_saved_uses_set_back_is_a_conflict(load, secrets_file):
    """A use a save wrote from still has a say once its edit is set back."""
    doc = load(BLOCK, b"key: !secret login\nother: !secret login\n")
    doc.node["key"]["port"].comment = "note"
    doc.node["other"]["port"].comment = "note"
    doc.save()
    saved = secrets_file.read_text()

    doc.node["key"]["port"].comment = None
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="conflicting"):
        doc.save()
    assert secrets_file.read_text() == saved


def test_an_anchor_left_on_a_key_that_reads_the_same_is_refused(load, secrets_file):
    """The keys ``1`` and ``"1"`` are two places for an anchor to be on."""
    secrets = 'login: {1: &x 1, "1": &x 2}\nother: *x\n'
    doc = load(secrets, b"key: !secret login\n")
    doc["key"][1] = 3
    del doc["key"]["1"]
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match=r"alias '\*x'"):
        doc.save()
    assert secrets_file.read_text() == secrets


def test_an_anchor_left_on_a_key_with_another_tag_is_refused(load, secrets_file):
    """A key of the file is known by where it is, not by how it reads."""
    secrets = "login: {!!int 1: &x 1, !!str 1: &x 2}\nother: *x\n"
    doc = load(secrets, b"key: !secret login\n")
    doc["key"][1] = 3
    del doc["key"]["1"]
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match=r"alias '\*x'"):
        doc.save()
    assert secrets_file.read_text() == secrets


def test_an_anchor_left_on_an_item_that_moved_is_refused(load, secrets_file):
    """An item an edit made is not known by its index once items come and go."""
    secrets = "login: [&x 1, &x 2]\nother: *x\n"
    doc = load(secrets, b"key: !secret login\n")
    doc["key"][0] = 3
    del doc["key"][1]
    doc["key"].insert(0, 0)
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match=r"alias '\*x'"):
        doc.save()
    assert secrets_file.read_text() == secrets


def test_a_new_value_on_an_anchor_an_alias_below_means_is_refused(load, secrets_file):
    """A node an edit made is never taken for the one the alias meant."""
    secrets = "login: [&x 1, &x 2]\nother: *x\n"
    doc = load(secrets, b"key: !secret login\n")
    doc["key"][1] = 3
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match=r"alias '\*x'"):
        doc.save()
    assert secrets_file.read_text() == secrets


def test_an_anchor_set_on_a_new_item_is_refused(load, secrets_file):
    """Also when it sits where the anchored item was."""
    secrets = "login: [0, &x 1, 2]\nother: *x\n"
    doc = load(secrets, b"key: !secret login\n")
    del doc["key"][1]
    doc["key"][1] = 3
    doc.node["key"][1].anchor = "x"
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match=r"alias '\*x'"):
        doc.save()
    assert secrets_file.read_text() == secrets


def test_an_alias_of_an_anchor_in_another_secret_is_refused(load, secrets_file):
    """The file and the document order the secrets their own way."""
    secrets = "first: {n: &x 1}\nsecond: {n: &x 2}\nthird: {n: 0}\n"
    doc = load(secrets, b"a: !secret second\nb: !secret first\nc: !secret third\n")
    doc.node["c"]["n"].make_alias("x")
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="outside that secret"):
        doc.save()
    assert secrets_file.read_text() == secrets


def test_an_alias_of_an_anchor_in_the_same_secret_is_written(load, secrets_file):
    """Both read it as the anchor written above it in that secret."""
    doc = load("login: {a: &x 1, b: 0}\n", b"key: !secret login\n")
    doc.node["key"]["b"].make_alias("x")
    doc.save()
    assert secrets_file.read_text() == "login: {a: &x 1, b: *x}\n"


def test_a_secret_in_a_merged_directory_keeps_its_yaml_version(load, secrets_file):
    """A tag is checked under the directives of the secrets file it is in."""
    members = secrets_file.parent / "members"
    members.mkdir()
    (members / "a.yaml").write_bytes(b"!secret items\n")
    secrets = "%YAML 1.1\n---\nitems: [!!str yes]\n"
    doc = load(secrets, b"key: !include_dir_merge_list members\n")
    with pytest.raises(ValueError, match="reads as another value"):
        doc.node["key"][0].tag = None
    assert doc.save() == []
    assert secrets_file.read_text() == secrets


def test_an_anchor_written_in_between_takes_the_alias_over(load, secrets_file):
    """The alias never meant the anchor in the secret, so that one may go."""
    secrets = "login: {a: &x 1, b: &x 2}\nshadow: &x 3\nother: *x\n"
    doc = load(secrets, b"key: !secret login\n")
    del doc["key"]["b"]
    doc.save()
    assert secrets_file.read_text() == secrets.replace(", b: &x 2", "")


def test_an_include_edit_set_back_is_held_against_the_secret(load, secrets_file):
    """An edit through the include that is set back still has its say."""
    secrets = "login: {port: 1}\n"
    doc = load(secrets, b"all: !include secrets.yaml\nkey: !secret login\n")
    doc["all"]["login"]["port"] = 2
    doc["key"]["port"] = 2
    doc.save()
    saved = secrets_file.read_text()
    assert saved == "login: {port: 2}\n"

    doc["all"]["login"]["port"] = 1
    with pytest.raises(yamlrocks.YAMLRocksIncludeError):
        doc.save()
    assert secrets_file.read_text() == saved


def test_an_include_comment_set_back_is_held_against_the_secret(load, secrets_file):
    """An include a save wrote from has its say, also with no edit left on it."""
    doc = load(BLOCK, b"all: !include secrets.yaml\nkey: !secret login\n")
    doc.node["all"]["login"]["port"].comment = "note"
    doc.node["key"]["port"].comment = "note"
    doc.save()
    saved = secrets_file.read_text()
    assert "# note" in saved

    doc.node["all"]["login"]["port"].comment = None
    with pytest.raises(yamlrocks.YAMLRocksIncludeError):
        doc.save()
    assert secrets_file.read_text() == saved
