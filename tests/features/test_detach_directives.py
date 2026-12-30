"""Detaching an alias whose definition holds a ``!secret`` or an ``!env_var``.

The copy keeps the directive. Its value never ends up in the file, and a
directive that could read another secret from there is refused.
"""

from __future__ import annotations

import pytest

import yamlrocks

SECRETS = "pw: hunter2\nlogin: {user: me, pass: hunter2}\nhosts:\n- hunter2\n"

OPTIONS = (
    yamlrocks.OPT_ROUND_TRIP
    | yamlrocks.OPT_INCLUDES
    | yamlrocks.OPT_SECRETS
    | yamlrocks.OPT_ENV_VAR
)


@pytest.fixture
def load(tmp_path, monkeypatch):
    """Load a source as ``main.yaml``, next to ``SECRETS`` and the given files."""
    monkeypatch.setenv("DB_PASSWORD", "hunter2")

    def load_source(source, files=None, **options):
        for name, text in {
            "secrets.yaml": SECRETS,
            **(files or {}),
            "main.yaml": source,
        }.items():
            path = tmp_path / name
            path.parent.mkdir(exist_ok=True)
            path.write_text(text, newline="\n")
        return yamlrocks.load(tmp_path / "main.yaml", **{"option": OPTIONS, **options})

    return load_source


def assert_writes(doc, tmp_path, written):
    """The document reads and saves as ``written``, and leaves the secrets alone."""
    data = doc.to_dict()
    assert yamlrocks.dumps(doc).decode() == written
    assert doc.save() == [str(tmp_path / "main.yaml")]
    assert (tmp_path / "main.yaml").read_bytes().decode() == written
    assert (tmp_path / "secrets.yaml").read_bytes().decode() == SECRETS
    assert yamlrocks.load(doc.origin, option=OPTIONS).to_dict() == data


@pytest.mark.parametrize(
    ("definition", "copy"),
    [
        ("&o\n  p: !secret pw  # note", "\n  p: !secret pw  # note"),
        ("&o !secret 'pw'  # note", " !secret 'pw'  # note"),
        ("&o !secret login", " !secret login"),
        ("&o !secret hosts", " !secret hosts"),
        ("&o\n  l:\n  - {p: !secret pw}", "\n  l:\n  - {p: !secret pw}"),
        ("&o\n  p: !env_var DB_PASSWORD", "\n  p: !env_var DB_PASSWORD"),
        ("&o !env_var DB_PASSWORD", " !env_var DB_PASSWORD"),
        ("&o {x: &i !secret pw, y: *i}", " {x: !secret pw, y: !secret pw}"),
    ],
)
def test_a_detached_copy_keeps_the_directive(load, tmp_path, definition, copy):
    """The directive comes along as it is written, without the anchor."""
    doc = load(f"a: {definition}\nb: *o\n")
    doc.node["b"].detach()
    assert_writes(doc, tmp_path, f"a: {definition}\nb:{copy}\n")


def test_a_detached_copy_keeps_the_spelling_of_the_tag(load, tmp_path):
    """A tag handle stays in its own file, and is spelled out in another."""
    head = "%TAG !e! !\n---\n"
    doc = load(f"{head}a: &o !e!secret pw\nb: *o\n")
    doc.node["b"].detach()
    assert_writes(doc, tmp_path, f"{head}a: &o !e!secret pw\nb: !e!secret pw\n")

    doc = load("a: &o !include i.yaml\nb: *o\n", {"i.yaml": f"{head}!e!secret pw\n"})
    doc.node["b"].detach()
    assert_writes(doc, tmp_path, "a: &o !include i.yaml\nb: !secret pw\n")


@pytest.mark.parametrize(
    ("directive", "copy"),
    [
        ("!secret pw", "!e!secret pw"),
        ("!env_var DB_PASSWORD", "!e!env_var DB_PASSWORD"),
    ],
)
def test_a_detached_copy_is_spelled_as_its_document_reads_tags(
    load, tmp_path, directive, copy
):
    """Where ``%TAG`` gives ``!`` another meaning, a handle of the document names the tag."""
    head = "%TAG ! !local-\n%TAG !e! !\n---\n"
    doc = load(f"{head}a: &o !e!include i.yaml\nb: *o\n", {"i.yaml": f"{directive}\n"})
    doc.node["b"].detach()
    assert doc["b"] == "hunter2"
    assert_writes(doc, tmp_path, f"{head}a: &o !e!include i.yaml\nb: {copy}\n")


def test_a_tag_the_document_cannot_write_is_refused(load):
    """Without a handle that names the tag, the copy would read as another tag."""
    source = "%TAG ! !local-\n%TAG !e! !inc\n---\na: &o !e!lude i.yaml\nb: *o\n"
    doc = load(source, {"i.yaml": "!secret pw\n"})
    with pytest.raises(
        yamlrocks.YAMLRocksIncludeError, match="'!secret' of "
    ) as raised:
        doc.node["b"].detach()

    assert raised.value.line == 5
    assert "hunter2" not in str(raised.value)
    assert doc.node["b"].is_alias
    assert doc.to_yaml().decode() == source
    assert doc.save() == []


def test_a_deep_secret_counts_as_one_level_where_the_copy_is_written(load, tmp_path):
    """What the directive reads nests in ``secrets.yaml``, not in the file of the copy."""
    deep, around = 900, 200
    secrets = f"pw: {'[' * deep}hunter2{']' * deep}\n"
    written = f"a: &o !secret pw\nb: {'[' * around}{{}}{']' * around}\n"
    doc = load(written.format("*o"), {"secrets.yaml": secrets})

    alias = doc.node["b"]
    for _ in range(around):
        alias = alias[0]
    alias.detach()

    assert doc.save() == [str(tmp_path / "main.yaml")]
    assert (tmp_path / "main.yaml").read_bytes().decode() == written.format(
        "!secret pw"
    )
    assert (tmp_path / "secrets.yaml").read_bytes().decode() == secrets
    yamlrocks.load(tmp_path / "main.yaml", option=OPTIONS)


@pytest.mark.parametrize("edited", ["a", "b"])
@pytest.mark.parametrize("definition", ["&o !secret login", "&o\n  x: !secret login"])
def test_an_edit_inside_either_use_is_saved(load, tmp_path, definition, edited):
    """The original and the copy each write an edit to ``secrets.yaml``, save after save."""
    doc = load(f"a: {definition}\nb: *o\n")
    doc.node["b"].detach()

    for value in ("first", "second"):
        login = doc[edited]["x"] if "x:" in definition else doc[edited]
        login["pass"] = value
        assert str(tmp_path / "secrets.yaml") in doc.save()
        written = SECRETS.replace("pass: hunter2", f"pass: {value}")
        assert (tmp_path / "secrets.yaml").read_bytes().decode() == written
    assert (tmp_path / "main.yaml").read_bytes().decode().count("!secret login") == 2


def test_a_second_copy_in_one_item_leaves_a_saved_edit_alone(load, tmp_path):
    """A copy that takes the place of an edited one is a use of its own."""
    doc = load("a: &o !secret login\nb: [*o]\n")
    doc.node["b"][0].detach()
    doc["b"][0]["pass"] = "changed"
    doc.save()

    doc.node["b"][0].value = 0
    doc.node["b"][0].make_alias("o")
    doc.node["b"][0].detach()
    doc.save()

    written = SECRETS.replace("pass: hunter2", "pass: changed")
    assert (tmp_path / "secrets.yaml").read_bytes().decode() == written
    assert (tmp_path / "main.yaml").read_bytes().decode() == (
        "a: &o !secret login\nb: [!secret login]\n"
    )


def test_an_edit_inside_a_copy_in_a_new_item_is_saved(load, tmp_path):
    """The copy of an alias an edit added writes its edit like any other."""
    doc = load("a: &o !secret login\nb: [1]\n")
    doc["b"].append(0)
    doc.node["b"][1].make_alias("o")
    doc.node["b"][1].detach()
    doc["b"][1]["pass"] = "new"

    doc.save()
    written = SECRETS.replace("pass: hunter2", "pass: new")
    assert (tmp_path / "secrets.yaml").read_bytes().decode() == written
    assert doc.to_yaml() == b"a: &o !secret login\nb: [1, !secret login]\n"


@pytest.mark.parametrize("names", [None, "other: 1\n"])
def test_a_secret_of_an_include_below_is_kept(load, tmp_path, names):
    """The lookup from the subfolder climbed past the alias's folder, so it is the same secret."""
    files = {"sub/i.yaml": "p: !secret pw\n"}
    if names:
        files["sub/secrets.yaml"] = names
    doc = load("a: &o !include sub/i.yaml\nb: *o\n", files)
    doc.node["b"].detach()
    assert_writes(doc, tmp_path, "a: &o !include sub/i.yaml\nb:\n  p: !secret pw\n")


# The alias's folder does not find the secret of the subfolder, a folder the
# lookup never passed could have a `secrets.yaml` of its own, and the entries
# of a merged secret have no directive left to write.
@pytest.mark.parametrize(
    ("source", "files", "directive"),
    [
        (
            "a: &o !include sub/i.yaml\nb: *o\n",
            {"sub/i.yaml": "p: !secret pw\n", "sub/secrets.yaml": "pw: hunter2\n"},
            "!secret pw",
        ),
        (
            "!include sub/i.yaml\n",
            {
                "sub/i.yaml": "a: &o !include ../p.yaml\nb: *o\n",
                "p.yaml": "!secret pw\n",
            },
            "!secret pw",
        ),
        (
            "a: &o !include_dir_merge_list sub\nb: *o\n",
            {"sub/i.yaml": "!secret hosts\n"},
            "!secret hosts",
        ),
        (
            "a: &o\n  x: !include_dir_merge_named sub\nb: *o\n",
            {"sub/i.yaml": "!include ../p.yaml\n", "p.yaml": "!secret login\n"},
            "!secret login",
        ),
    ],
    ids=["other-secrets-file", "unknown-folder", "merged-list", "merged-named"],
)
def test_a_secret_that_cannot_stay_is_refused(load, source, files, directive):
    """The error names the directive, and the document stays as it was."""
    doc = load(source, files)
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match=directive) as raised:
        doc.node["b"].detach()

    assert raised.value.line == 2 + source.count("\n  x")
    assert "hunter2" not in str(raised.value)
    assert doc.node["b"].is_alias
    assert doc.to_yaml().decode() == source
    assert doc.save() == []


def test_a_document_from_bytes_looks_from_the_include_dir(load, tmp_path):
    """Without a file, the lookup starts in the include directory, as it does on a load."""
    files = {"sub/i.yaml": "p: !secret pw\n"}
    source = "a: &o !include sub/i.yaml\nb: *o\n"
    load(source, files)
    doc = yamlrocks.loads(source.encode(), option=OPTIONS, include_dir=tmp_path)
    doc.node["b"].detach()
    assert doc.to_yaml().endswith(b"b:\n  p: !secret pw\n")


MISSING = "a: &o !secret nope  # note\nb: *o\ne: !env_var NOPE_X\nc: 1\n"


@pytest.fixture
def load_missing(load):
    """Load a source in which a missing secret or variable reads as null."""

    def load_source(source, files=None):
        return load(
            source,
            files,
            on_missing_secret=lambda *_: None,
            on_missing_env_var=lambda *_: None,
        )

    return load_source


def written_by(doc, tmp_path):
    """What a save writes to ``main.yaml``."""
    doc.save()
    return (tmp_path / "main.yaml").read_bytes().decode()


def test_a_missing_directive_is_written_again_on_a_rebuild(load_missing, tmp_path):
    """It read as null, and the file still asks for the secret and the variable."""
    doc = load_missing(MISSING)
    assert doc.to_dict() == {"a": None, "b": None, "e": None, "c": 1}

    doc["z"] = 1
    assert written_by(doc, tmp_path) == MISSING + "z: 1\n"


def test_a_missing_directive_is_written_again_with_the_warning_options(load, tmp_path):
    """The options that warn about a missing one keep the directive as the callbacks do."""
    warn = yamlrocks.OPT_SECRET_NOT_FOUND_WARN | yamlrocks.OPT_ENV_VAR_NOT_FOUND_WARN
    doc = load(MISSING, option=OPTIONS | warn)

    doc["z"] = 1
    assert written_by(doc, tmp_path) == MISSING + "z: 1\n"


def test_a_detached_copy_keeps_a_missing_directive(load_missing, tmp_path):
    """The copy and the definition both stay the directive."""
    doc = load_missing(MISSING)
    doc.node["b"].detach()
    assert written_by(doc, tmp_path) == MISSING.replace(
        "b: *o", "b: !secret nope  # note"
    )


def test_a_missing_directive_in_a_flow_collection_is_written_again(
    load_missing, tmp_path
):
    """A flow collection that is written anew keeps them as well."""
    doc = load_missing("a: {p: !secret nope, q: [!env_var NOPE_X]}\n")
    doc["a"]["z"] = 1
    assert written_by(doc, tmp_path) == (
        "a: {p: !secret nope, q: [!env_var NOPE_X], z: 1}\n"
    )


def test_null_over_a_missing_directive_changes_nothing(load_missing):
    """Assigning what it reads as leaves the directive, another value replaces it."""
    doc = load_missing(MISSING)
    doc["a"] = None
    doc["e"] = None
    assert doc.save() == []

    doc["a"] = "plain"
    assert doc.to_yaml().decode() == MISSING.replace("!secret nope", "plain")


def test_a_missing_secret_that_another_folder_could_have_is_refused(load_missing):
    """Written in a folder the lookup never went through, it could find a secret."""
    doc = load_missing(
        "a: !include y/j.yaml\n",
        {
            "y/j.yaml": "a: &o !include ../x/i.yaml\nb: *o\n",
            "x/i.yaml": "p: !secret nope\n",
            "y/secrets.yaml": "nope: found\n",
        },
    )
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="!secret nope"):
        doc.node["a"]["b"].detach()

    assert doc.node["a"]["b"].is_alias
    assert doc.save() == []


def test_a_missing_secret_stays_missing_in_a_folder_the_lookup_passed(
    load_missing, tmp_path
):
    """The lookup from the included file went through the folder of the alias."""
    source = "a: &o !include x/i.yaml\nb: *o\n"
    doc = load_missing(source, {"x/i.yaml": "p: !secret nope\n"})
    doc.node["b"].detach()
    assert written_by(doc, tmp_path) == source.replace(" *o", "\n  p: !secret nope")
