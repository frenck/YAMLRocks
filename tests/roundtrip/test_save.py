"""YAMLRocksDocument.save() - write back only the changed files (HA workflow)."""

from __future__ import annotations

import os

import pytest

import yamlrocks

RT_INC = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES


@pytest.fixture
def config(tmp_path):
    (tmp_path / "automations.yaml").write_text(
        "# My automations\n- alias: Morning\n  trigger: sunrise\n"
    )
    (tmp_path / "secrets.yaml").write_text("token: ABC\n")
    root = tmp_path / "configuration.yaml"
    root.write_text(
        "# HA config\n"
        "automation: !include automations.yaml\n"
        "name: Home\n"
        "api: !secret token\n"
    )
    return tmp_path, root


def test_origin_is_tracked(config):
    """A loaded YAMLRocksDocument records the file path it came from as origin."""
    _tmp_path, root = config
    doc = yamlrocks.load(root, option=RT_INC)
    assert doc.origin == str(root)


def test_save_writes_only_changed_include(config):
    """save() rewrites only the included file that was edited."""
    tmp_path, root = config
    original_root = root.read_text()
    doc = yamlrocks.load(root, option=RT_INC)
    doc["automation"][0]["trigger"] = "civil_twilight"

    written = doc.save()
    assert [os.path.basename(p) for p in written] == ["automations.yaml"]
    assert "civil_twilight" in (tmp_path / "automations.yaml").read_text()
    # The root file is left exactly as it was.
    assert root.read_text() == original_root


def test_save_writes_root_on_root_edit(config):
    """save() rewrites the root file and leaves includes and secrets intact."""
    tmp_path, root = config
    automations_before = (tmp_path / "automations.yaml").read_text()
    doc = yamlrocks.load(root, option=RT_INC)
    doc["name"] = "My House"

    written = doc.save()
    assert [os.path.basename(p) for p in written] == ["configuration.yaml"]
    assert "My House" in root.read_text()
    # Includes untouched, and the secret is not expanded into the root.
    assert (tmp_path / "automations.yaml").read_text() == automations_before
    assert "ABC" not in root.read_text()
    assert "!secret token" in root.read_text()


def test_save_nothing_when_unmodified(config):
    """save() writes nothing and returns an empty list when unmodified."""
    _, root = config
    doc = yamlrocks.load(root, option=RT_INC)
    assert doc.save() == []


@pytest.mark.parametrize(
    ("edit", "undo"),
    [
        pytest.param(
            lambda doc: setattr(doc.node["automation"][0]["trigger"], "tag", "!t"),
            lambda doc: setattr(doc.node["automation"][0]["trigger"], "tag", None),
            id="tag-in-an-include",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["name"], "style", "double"),
            lambda doc: setattr(doc.node["name"], "style", "plain"),
            id="style-in-the-root",
        ),
        pytest.param(
            lambda doc: setattr(doc.node["name"], "comment", "note"),
            lambda doc: setattr(doc.node["name"], "comment", None),
            id="comment-in-the-root",
        ),
        pytest.param(
            lambda doc: doc["automation"][0].__setitem__("mode", "single"),
            lambda doc: doc["automation"][0].__delitem__("mode"),
            id="added-entry",
        ),
    ],
)
def test_an_edit_set_back_after_a_save_is_saved_too(config, edit, undo):
    """A file an earlier save wrote is written again once its edit is set back."""
    tmp_path, root = config
    before = {path.name: path.read_text() for path in tmp_path.iterdir()}
    doc = yamlrocks.load(root, option=RT_INC)

    edit(doc)
    assert doc.save()
    undo(doc)
    assert doc.save()
    assert {path.name: path.read_text() for path in tmp_path.iterdir()} == before


def test_a_set_back_include_is_saved_next_to_a_twice_included_one(tmp_path):
    """A set-back file is written again while one occurrence of another is edited."""
    (tmp_path / "once.yaml").write_text("k: 1\n")
    (tmp_path / "twice.yaml").write_text("q: 1\n")
    root = tmp_path / "configuration.yaml"
    root.write_text(
        "a: !include once.yaml\nb1: !include twice.yaml\nb2: !include twice.yaml\n"
    )
    doc = yamlrocks.load(root, option=RT_INC)

    doc["a"]["k"] = 2
    assert doc.save() == [str(tmp_path / "once.yaml")]

    doc["a"]["k"] = 1
    doc["b1"]["q"] = 2
    assert sorted(doc.save()) == [
        str(tmp_path / "once.yaml"),
        str(tmp_path / "twice.yaml"),
    ]
    assert (tmp_path / "once.yaml").read_text() == "k: 1\n"
    assert (tmp_path / "twice.yaml").read_text() == "q: 2\n"


def _edit_assign(node, doc):
    doc["a1"]["n"] = 2


def _edit_tag(node, doc):
    node["n"].tag = "!!int"


def _edit_comment(node, doc):
    node["n"].comment = "note"


def _edit_added_key(node, doc):
    doc["a1"]["m"] = 3


@pytest.mark.parametrize(
    "edit",
    [
        pytest.param(_edit_assign, id="assign"),
        pytest.param(_edit_tag, id="tag"),
        pytest.param(_edit_comment, id="comment"),
        pytest.param(_edit_added_key, id="added-key"),
    ],
)
def test_a_style_set_back_is_saved_next_to_one_edited_occurrence(tmp_path, edit):
    """A style set back after a save is written while one of two occurrences is edited."""
    (tmp_path / "a.yaml").write_text("k: v\nn: 1\n")
    (tmp_path / "b.yaml").write_text("q: text\n")
    root = tmp_path / "main.yaml"
    root.write_text("a1: !include a.yaml\na2: !include a.yaml\nb: !include b.yaml\n")
    doc = yamlrocks.load(root, option=RT_INC)

    doc.node["b"]["q"].style = "double"
    assert doc.save() == [str(tmp_path / "b.yaml")]
    assert (tmp_path / "b.yaml").read_text() == 'q: "text"\n'

    doc.node["b"]["q"].style = "plain"
    edit(doc.node["a1"], doc)
    assert sorted(doc.save()) == [str(tmp_path / "a.yaml"), str(tmp_path / "b.yaml")]
    assert (tmp_path / "b.yaml").read_text() == "q: text\n"
    assert yamlrocks.load(tmp_path / "a.yaml") == doc.to_dict()["a1"]


def test_a_twice_included_file_set_back_after_a_save_is_saved(tmp_path):
    """A tag set back in a file included twice reaches that file again."""
    (tmp_path / "a.yaml").write_text("k: v\n")
    root = tmp_path / "main.yaml"
    root.write_text("a1: !include a.yaml\na2: !include a.yaml\n")
    doc = yamlrocks.load(root, option=RT_INC)

    doc.node["a1"]["k"].tag = "!!str"
    doc.node["a2"]["k"].tag = "!!str"
    assert doc.save() == [str(tmp_path / "a.yaml")]
    assert (tmp_path / "a.yaml").read_text() == "k: !!str v\n"

    doc.node["a1"]["k"].tag = None
    doc.node["a2"]["k"].tag = None
    assert doc.save() == [str(tmp_path / "a.yaml")]
    assert (tmp_path / "a.yaml").read_text() == "k: v\n"


def test_a_twice_included_file_set_back_once_is_refused(tmp_path):
    """Setting back one occurrence of a saved twice-included file is a conflict."""
    (tmp_path / "a.yaml").write_text("k: v\n")
    root = tmp_path / "main.yaml"
    root.write_text("a1: !include a.yaml\na2: !include a.yaml\n")
    doc = yamlrocks.load(root, option=RT_INC)

    doc.node["a1"]["k"].tag = "!!str"
    doc.node["a2"]["k"].tag = "!!str"
    doc.save()

    doc.node["a1"]["k"].tag = None
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="conflicting edits"):
        doc.save()
    assert (tmp_path / "a.yaml").read_text() == "k: !!str v\n"


def test_a_directory_member_set_back_after_a_save_is_saved(tmp_path):
    """A style set back in a directory member after a save reaches its file."""
    (tmp_path / "parts").mkdir()
    (tmp_path / "parts" / "one.yaml").write_text("q: text\n")
    (tmp_path / "parts" / "two.yaml").write_text("r: 1\n")
    root = tmp_path / "main.yaml"
    root.write_text("parts: !include_dir_named parts\n")
    doc = yamlrocks.load(root, option=RT_INC)

    doc.node["parts"]["one"]["q"].style = "single"
    assert doc.save() == [str(tmp_path / "parts" / "one.yaml")]
    assert (tmp_path / "parts" / "one.yaml").read_text() == "q: 'text'\n"

    doc.node["parts"]["one"]["q"].style = "plain"
    assert doc.save() == [str(tmp_path / "parts" / "one.yaml")]
    assert (tmp_path / "parts" / "one.yaml").read_text() == "q: text\n"
    assert (tmp_path / "parts" / "two.yaml").read_text() == "r: 1\n"


def test_save_as_to_explicit_path(tmp_path):
    """save(path) writes to the given path byte-for-byte when unmodified."""
    src = tmp_path / "in.yaml"
    src.write_text("a: 1\nb: 2\n")
    doc = yamlrocks.load(src, option=yamlrocks.OPT_ROUND_TRIP)
    out = tmp_path / "out.yaml"
    written = doc.save(str(out))
    assert written == [str(out)]
    # Save-as of an unmodified document is byte-for-byte.
    assert out.read_bytes() == src.read_bytes()


@pytest.fixture
def odd_directory(tmp_path):
    """A directory with a name that is not UTF-8."""
    directory = os.path.join(tmp_path, os.fsdecode(b"\xff"))
    try:
        os.mkdir(directory)
    except OSError:
        pytest.skip("the file system takes UTF-8 names only")
    return directory


def read(path):
    """The bytes of the file at ``path``."""
    with open(path, "rb") as handle:
        return handle.read()


not_on_windows = pytest.mark.skipif(
    os.name == "nt", reason="file names are text on Windows"
)


@not_on_windows
@pytest.mark.parametrize("spelled", [os.fsdecode, os.fsencode])
def test_a_file_name_that_is_not_utf8_is_saved_to(odd_directory, spelled):
    """save() writes to the file that was loaded, whatever its name."""
    path = os.path.join(odd_directory, os.fsdecode(b"\xe9.yaml"))
    with open(path, "wb") as handle:
        handle.write(b"a: 1  # note\n")
    doc = yamlrocks.load(spelled(path), option=yamlrocks.OPT_ROUND_TRIP)
    assert doc.origin == path

    doc["a"] = 2
    assert doc.save() == [path]
    assert read(path) == b"a: 2  # note\n"
    assert os.listdir(odd_directory) == [os.path.basename(path)]

    copy = os.path.join(odd_directory, os.fsdecode(b"\xe8.yaml"))
    assert doc.save(copy) == [copy]
    assert read(copy) == b"a: 2  # note\n"


@not_on_windows
def test_an_included_file_in_a_directory_that_is_not_utf8_is_reported(odd_directory):
    """The paths save() returns open the files it wrote."""
    root = os.path.join(odd_directory, "root.yaml")
    with open(root, "wb") as handle:
        handle.write(b"sub: !include sub.yaml\n")
    with open(os.path.join(odd_directory, "sub.yaml"), "wb") as handle:
        handle.write(b"port: 1\n")

    doc = yamlrocks.load(root, option=RT_INC)
    doc["sub"]["port"] = 2
    (written,) = doc.save()
    assert read(written) == b"port: 2\n"
    assert read(root) == b"sub: !include sub.yaml\n"


def test_save_without_origin_raises(tmp_path):
    """save() raises when the YAMLRocksDocument was not loaded from a file."""
    doc = yamlrocks.loads(b"a: 1\n", option=yamlrocks.OPT_ROUND_TRIP)
    doc["a"] = 2
    with pytest.raises(ValueError, match="not loaded from a file"):
        doc.save()


def test_dump_document_no_target_saves(config):
    """dump(document) without a target saves the document in place."""
    tmp_path, root = config
    doc = yamlrocks.load(root, option=RT_INC)
    doc["automation"][0]["trigger"] = "noon"
    yamlrocks.dump(doc)
    assert "noon" in (tmp_path / "automations.yaml").read_text()


def test_dump_no_target_non_document_raises():
    """dump() without a target raises for a non-YAMLRocksDocument object."""
    with pytest.raises(TypeError):
        yamlrocks.dump({"a": 1})


@pytest.mark.skipif(os.name != "posix", reason="POSIX permission bits")
def test_save_keeps_the_permissions_of_the_files_it_rewrites(config):
    """save() leaves a private root file and a private include private."""
    tmp_path, root = config
    automations = tmp_path / "automations.yaml"
    root.chmod(0o600)
    automations.chmod(0o640)

    doc = yamlrocks.load(root, option=RT_INC)
    doc["name"] = "Away"
    doc["automation"][0]["trigger"] = "sunset"
    assert sorted(os.path.basename(p) for p in doc.save()) == [
        "automations.yaml",
        "configuration.yaml",
    ]

    assert root.stat().st_mode & 0o777 == 0o600
    assert automations.stat().st_mode & 0o777 == 0o640


@pytest.mark.skipif(os.name != "posix", reason="POSIX permission bits")
@pytest.mark.parametrize("mode", [0o600, 0o640, 0o644])
@pytest.mark.parametrize("option", [RT_INC, yamlrocks.OPT_ROUND_TRIP])
def test_save_over_a_symlink_keeps_the_permissions_of_its_target(
    tmp_path, option, mode
):
    """save() replaces a symlinked root with a file as private as the one the link led to."""
    stored = tmp_path / "stored.yaml"
    stored.write_text("name: Home\n")
    stored.chmod(mode)
    root = tmp_path / "configuration.yaml"
    root.symlink_to(stored)

    doc = yamlrocks.load(root, option=option)
    doc["name"] = "Away"
    doc.save()

    assert not root.is_symlink()
    assert root.read_text() == "name: Away\n"
    assert root.stat().st_mode & 0o777 == mode
    assert stored.read_text() == "name: Home\n"
    assert stored.stat().st_mode & 0o777 == mode


@pytest.mark.skipif(os.name != "posix", reason="POSIX permission bits")
def test_save_of_a_symlinked_include_keeps_the_link_and_the_permissions(config):
    """save() writes a symlinked include to the file it leads to, which stays as private as it was."""
    tmp_path, root = config
    automations = tmp_path / "automations.yaml"
    stored = tmp_path / "stored.yaml"
    automations.rename(stored)
    stored.chmod(0o600)
    automations.symlink_to(stored)

    doc = yamlrocks.load(root, option=RT_INC)
    doc["automation"][0]["trigger"] = "sunset"
    doc.save()

    assert automations.is_symlink()
    assert "sunset" in stored.read_text()
    assert stored.stat().st_mode & 0o777 == 0o600


@pytest.mark.skipif(os.name != "posix", reason="POSIX permission bits")
def test_dump_includes_keeps_the_permissions_of_the_files_it_rewrites(config):
    """dump_includes() leaves a private included file private, as save() does."""
    tmp_path, root = config
    automations = tmp_path / "automations.yaml"
    automations.chmod(0o600)

    doc = yamlrocks.load(root, option=RT_INC)
    doc["automation"][0]["trigger"] = "sunset"
    yamlrocks.dump_includes(doc)

    assert "sunset" in automations.read_text()
    assert automations.stat().st_mode & 0o777 == 0o600
