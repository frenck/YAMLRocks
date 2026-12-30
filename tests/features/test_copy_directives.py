"""Copying a parsed node that is, or holds, an include, a secret or an environment variable."""

import pytest

import yamlrocks

OPTIONS = (
    yamlrocks.OPT_ROUND_TRIP
    | yamlrocks.OPT_INCLUDES
    | yamlrocks.OPT_SECRETS
    | yamlrocks.OPT_ENV_VAR
)
FILES = {
    "secrets.yaml": "pw: hunter2\ndb:\n  user: u\n  password: topsecret\n",
    "main.yaml": (
        "a: !secret pw # pp\n"
        "db: !secret db\n"
        "inc: !include part.yaml # ii\n"
        "sub: !include sub/deep.yaml\n"
        "named: !include_dir_named dir\n"
        "merged: !include_dir_merge_named dir\n"
        "env: !env_var COPIED\n"
        "one: {a: 1}\n"
        "list:\n"
        "  - 1\n"
    ),
    "part.yaml": "p: 1 # p\nq: !secret pw\nr:\n  - 'x'\n",
    "sub/deep.yaml": "d: !secret pw\ninc: !include leaf.yaml\n",
    "sub/leaf.yaml": "leaf: 1\n",
    "dir/one.yaml": "aa: 1\n",
    "dir/two.yaml": "!secret db\n",
}
MAIN = FILES["main.yaml"]


@pytest.fixture
def config(tmp_path, monkeypatch):
    """A directory with the files of a small configuration."""
    monkeypatch.setenv("COPIED", "from the environment")
    for name, text in FILES.items():
        path = tmp_path / name
        path.parent.mkdir(exist_ok=True)
        path.write_bytes(text.encode())
    return tmp_path


def load(config, name="main.yaml", options=OPTIONS):
    """The file `name` of `config`, as a round-trip document."""
    return yamlrocks.load(config / name, option=options)


def assert_saves(doc, config):
    """Once saved, the files load as the data `doc` holds."""
    data = doc.to_dict()
    doc.save()
    assert load(config).to_dict() == data


@pytest.mark.parametrize(
    ("key", "written"),
    [
        ("a", "!secret pw # pp"),
        ("db", "!secret db"),
        ("inc", "!include part.yaml # ii"),
        ("sub", "!include sub/deep.yaml"),
        ("named", "!include_dir_named dir"),
        ("merged", "!include_dir_merge_named dir"),
        ("env", "!env_var COPIED"),
    ],
)
def test_a_copied_directive_stays_a_directive(config, key, written):
    """In the same file a directive is copied as it is written, and no other file changes."""
    doc = load(config)
    doc["new"] = doc.node[key]

    assert doc.to_yaml().decode() == f"{MAIN}new: {written}\n"
    assert doc.to_dict()["new"] == doc.to_dict()[key]
    assert_saves(doc, config)
    for name in set(FILES) - {"main.yaml"}:
        assert (config / name).read_text() == FILES[name]


def test_a_directive_is_copied_to_every_kind_of_place(config):
    """Over a value, over another directive, into a list, and into a flow collection."""
    doc = load(config)
    doc["one"]["n"] = doc.node["env"]
    doc["db"] = doc.node["a"]
    doc["list"].extend([doc["inc"], doc.node["a"]])
    doc["list"][0] = doc["inc"]
    text = doc.to_yaml().decode()

    assert "db: !secret pw\n" in text
    assert "one: {a: 1, n: !env_var COPIED}\n" in text
    assert text.endswith(
        "list:\n  - !include part.yaml\n  - !include part.yaml # ii\n  - !secret pw # pp\n"
    )
    assert_saves(doc, config)


def test_a_part_of_an_included_file_is_copied_as_text(config):
    """What stands inside an included file is a plain node, and a secret in it stays one."""
    doc = load(config)
    doc["n"] = doc["inc"]["r"]
    doc["m"] = doc.node["inc"]["q"]
    doc["o"] = doc.node["inc"]["p"]

    assert doc.to_yaml().decode() == f"{MAIN}n:\n  - 'x'\nm: !secret pw\no: 1 # p\n"
    assert_saves(doc, config)


def test_a_copy_into_an_included_file_is_written_there(config):
    """A node assigned inside an included file ends up in that file."""
    doc = load(config)
    doc["inc"]["new"] = doc["one"]
    doc["inc"]["env"] = doc.node["env"]

    assert doc.to_yaml().decode() == MAIN
    assert_saves(doc, config)
    assert (config / "part.yaml").read_text() == (
        FILES["part.yaml"] + "new: {a: 1}\nenv: !env_var COPIED\n"
    )


def test_a_copied_include_is_its_own_use_of_the_file(config):
    """An edit in the copy is written to the file, and does not show in the original."""
    doc = load(config)
    doc["new"] = doc["inc"]
    doc["new"]["p"] = 2

    assert doc["inc"]["p"] == 1
    doc.save()
    assert (config / "part.yaml").read_text() == FILES["part.yaml"].replace(
        "p: 1", "p: 2"
    )


def test_two_uses_of_a_file_edited_differently_are_refused(config):
    """As for two includes that were loaded, one file cannot hold both, and none is dropped."""
    doc = load(config)
    doc["new"] = doc["inc"]
    doc["new"]["p"] = 2
    doc["inc"]["p"] = 3

    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="conflicting edits"):
        doc.save()
    assert (config / "part.yaml").read_text() == FILES["part.yaml"]


def test_an_edit_inside_a_copied_secret_goes_to_the_secrets_file(config):
    """A copy of a secret is one more use of it, also for an edit inside it."""
    doc = load(config)
    doc["new"] = doc["db"]
    doc["new"]["user"] = "other"
    doc["db"]["user"] = "other"
    doc.save()

    assert "user: other\n" in (config / "secrets.yaml").read_text()
    assert load(config)["new"].to_dict() == {"user": "other", "password": "topsecret"}


# Refused: the directive would not point to the same thing, or a secret would show.


def assert_refused(doc, assign, *words):
    """`assign` raises an include error with `words` in it, and `doc` stays as it was."""
    before, data = doc.to_yaml(), doc.to_dict()
    with pytest.raises(yamlrocks.YAMLRocksIncludeError) as refusal:
        assign()
    for word in words:
        assert word in str(refusal.value)
    assert "hunter2" not in str(refusal.value)
    assert "topsecret" not in str(refusal.value)
    assert doc.to_yaml() == before
    assert doc.to_dict() == data


def test_an_include_that_would_read_another_file_is_refused(config):
    """An include is relative to its file, so in another folder it names something else."""
    doc = load(config)
    assert_refused(
        doc,
        lambda: doc.__setitem__("n", doc["sub"]["inc"]),
        "'!include leaf.yaml'",
        "deep.yaml",
        "would read another file",
    )
    assert_refused(
        doc, lambda: doc["sub"].__setitem__("n", [doc["inc"]]), "'!include part.yaml'"
    )


def test_a_copy_that_holds_such_an_include_is_refused(config):
    """The directive can be anywhere in what is copied."""
    doc = load(config)
    doc["sub"]["new"] = {"deep": [1]}
    doc["sub"]["new"]["deep"].append(doc["sub"]["inc"])
    assert_refused(
        doc, lambda: doc.__setitem__("n", doc["sub"]["new"]), "'!include leaf.yaml'"
    )


def test_a_secret_from_another_folder_is_refused(config):
    """In another folder a nearer `secrets.yaml` could hold another value under that name."""
    (config / "sub" / "secrets.yaml").write_bytes(b"pw: nearer\n")
    doc = load(config)
    assert_refused(
        doc,
        lambda: doc.__setitem__("n", doc.node["sub"]["d"]),
        "'!secret pw'",
        "could read another secret",
    )


def test_an_include_into_the_file_it_reads_is_refused(config):
    """A file cannot include itself."""
    doc = load(config)
    assert_refused(
        doc,
        lambda: doc["inc"].__setitem__("n", doc["inc"]),
        "'!include part.yaml'",
        "file that it reads",
    )


def test_an_include_into_a_file_read_further_on_is_refused(config):
    """A file is not given an include of one that includes it in turn."""
    (config / "main.yaml").write_bytes(
        b"outer: !include outer.yaml\ninner: !include inner.yaml\n"
    )
    (config / "outer.yaml").write_bytes(b"deep:\n  - !include inner.yaml\n")
    (config / "inner.yaml").write_bytes(b"k: 1\n")
    doc = load(config)

    with pytest.raises(
        yamlrocks.YAMLRocksIncludeError, match="in a file that it reads"
    ):
        doc["inner"]["loop"] = doc["outer"]
    assert_saves(doc, config)


def load_part(config, base, text):
    """`text`, as the file `sub/main.yaml` of a load that reads inside `base`."""
    path = config / "sub/main.yaml"
    path.write_bytes(text)
    return yamlrocks.loads(
        text,
        option=OPTIONS,
        include_dir=base,
        root_path=path,
        on_missing_secret=lambda name, file, line: None,
    )


@pytest.mark.parametrize("directive", ["!include ../out.yaml", "!secret above"])
def test_an_include_that_reads_outside_the_base_further_on_is_refused(
    config, directive
):
    """What the files in an include read is inside the base of the other document too."""
    (config / "out.yaml").write_bytes(b"k: 1\n")
    (config / "secrets.yaml").write_bytes(b"above: hunter2\n")
    (config / "sub/part.yaml").write_bytes(f"x: {directive}\n".encode())
    wide = load_part(config, config, b"i: !include part.yaml\n")
    narrow = load_part(config, config / "sub", b"z: 1\n")

    with pytest.raises(
        yamlrocks.YAMLRocksIncludeError, match="outside the include base"
    ):
        narrow["n"] = wide["i"]
    assert narrow.to_yaml() == b"z: 1\n"


def test_an_include_with_a_missing_secret_is_refused_under_another_base(config):
    """A secret one document did not find is not found through the other one."""
    (config / "secrets.yaml").write_bytes(b"above: hunter2\n")
    (config / "sub/part.yaml").write_bytes(b"x: !secret above\n")
    narrow = load_part(config, config / "sub", b"i: !include part.yaml\n")
    wide = load_part(config, config, b"z: 1\n")

    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="secret that is missing"):
        wide["n"] = narrow["i"]

    same = load_part(config, config / "sub", b"z: 1\n")
    same["n"] = narrow["i"]
    assert same.to_yaml() == b"z: 1\nn: !include part.yaml\n"


@pytest.mark.parametrize("path", [("db", "password"), ("merged", "password")])
def test_a_part_of_a_secret_is_refused(config, path):
    """No directive names a part of a secret, so it would land in the file as plain text."""
    doc = load(config)
    part = doc.node[path[0]][path[1]]
    assert_refused(
        doc, lambda: doc.__setitem__("n", part), "'!secret db'", "part of that secret"
    )
    assert_refused(doc, lambda: doc["list"].append([part]), "'!secret db'")


@pytest.mark.parametrize("key", ["a", "db", "inc", "named", "env"])
def test_a_document_that_does_not_read_directives_refuses_them(config, key):
    """Loaded without the option, the directive would be a tag there, and its value lost."""
    origin = load(config)
    doc = yamlrocks.loads("x: 1\n", option=yamlrocks.OPT_ROUND_TRIP)
    assert_refused(
        doc,
        lambda: doc.__setitem__("n", origin.node[key]),
        "without the option that reads it",
    )


@pytest.mark.parametrize("options", [yamlrocks.OPT_YAML_1_1, yamlrocks.OPT_TIMESTAMPS])
def test_a_document_loaded_with_other_options_refuses_an_include(config, options):
    """The same file could read as other data there."""
    origin = load(config)
    doc = load(config, options=OPTIONS | options)
    assert_refused(doc, lambda: doc.__setitem__("n", origin["inc"]), "other options")


# Between documents.


def test_a_directive_is_copied_to_another_document_of_the_folder(config):
    """Where it names the same thing, a directive stays one in another document too."""
    (config / "other.yaml").write_bytes(b"x: 1\n")
    origin = load(config)
    doc = load(config, "other.yaml")
    for key in ("a", "db", "inc", "sub", "named", "merged", "env"):
        doc[key] = origin.node[key]

    text = "".join(f"{line}\n" for line in MAIN.splitlines()[:7])
    assert doc.to_yaml().decode() == "x: 1\n" + text
    doc["inc"]["p"] = 5
    doc["db"]["user"] = "other"
    data = doc.to_dict()
    doc.save()

    assert origin.to_yaml().decode() == MAIN
    assert origin["inc"]["p"] == 1
    assert (config / "part.yaml").read_text() == FILES["part.yaml"].replace(
        "p: 1", "p: 5"
    )
    assert "user: other\n" in (config / "secrets.yaml").read_text()
    again = load(config, "other.yaml").to_dict()
    assert again["inc"] == data["inc"]
    assert again["db"] == data["db"]


def test_an_error_in_a_copied_include_names_its_file(config):
    """A node of a copied include still knows the file and line it is written at."""
    (config / "other.yaml").write_bytes(b"x: 1\n")
    origin = load(config)
    doc = load(config, "other.yaml")
    doc["inc"] = origin["inc"]

    assert doc.node["inc"]["q"].line == 2
    assert doc.node["inc"]["q"].file == str(config / "part.yaml")


def test_an_edited_include_is_refused_in_another_document(config):
    """The other document would write the file from before the edit, or lose the edit."""
    (config / "other.yaml").write_bytes(b"x: 1\n")
    origin = load(config)
    origin["inc"]["p"] = 9
    doc = load(config, "other.yaml")
    assert_refused(
        doc, lambda: doc.__setitem__("n", origin["inc"]), "edited since it was loaded"
    )


@pytest.mark.parametrize("key", ["a", "inc", "env"])
def test_a_directive_is_refused_in_a_secret(config, key):
    """No directive is read in a `secrets.yaml`, so none is written there."""
    doc = load(config)
    plain = "a secrets.yaml is plain data"
    assert_refused(doc, lambda: doc["db"].__setitem__("again", doc.node[key]), plain)
    assert_refused(doc, lambda: doc["db"].__setitem__("user", [doc.node[key]]), plain)

    assert_saves(doc, config)


@pytest.mark.parametrize(("second", "fits"), [(20, True), (21, False)])
def test_a_chain_of_includes_stays_within_the_limit(config, second, fits):
    """A copy cannot make a chain of includes that is too long to load again."""
    for name, length in (("one", 30), ("two", second)):
        for number in range(1, length):
            text = f"next: !include {name}{number + 1}.yaml\n"
            (config / f"{name}{number}.yaml").write_bytes(text.encode())
        (config / f"{name}{length}.yaml").write_bytes(b"end: 1\n")
    (config / "main.yaml").write_bytes(
        b"one: !include one1.yaml\ntwo: !include two1.yaml\n"
    )
    doc = load(config)
    last = doc["one"]
    for _ in range(29):
        last = last["next"]

    if fits:
        last["more"] = doc["two"]
    else:
        with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="chain of includes"):
            last["more"] = doc["two"]
    assert_saves(doc, config)


def test_a_directory_read_further_on_needs_the_same_options(config):
    """An include of a file that includes a directory reads that the same way, or is refused."""
    (config / "main.yaml").write_bytes(b"i: !include lists.yaml\n")
    (config / "lists.yaml").write_bytes(b"all: !include_dir_list dir\n")
    (config / "other.yaml").write_bytes(b"x: 1\n")
    origin = load(config, options=OPTIONS | yamlrocks.OPT_INCLUDE_DIR_RECURSIVE)
    other = load(config, "other.yaml")
    with pytest.raises(
        yamlrocks.YAMLRocksIncludeError, match="loaded with other options"
    ):
        other["i"] = origin["i"]

    assert other.to_yaml() == b"x: 1\n"


def test_edits_to_two_secrets_of_one_file_are_saved_together(config):
    """A secret copied from another document is one of the same `secrets.yaml` as those here."""
    (config / "secrets.yaml").write_bytes(b"one: {k: 1}\ntwo: {k: 2}\nthree: {k: 3}\n")
    (config / "main.yaml").write_bytes(b"one: !secret one\ntwo: !secret two\n")
    (config / "other.yaml").write_bytes(b"three: !secret three\n")
    origin = load(config)
    other = load(config, "other.yaml")
    other["one"] = origin["one"]
    other["more"] = [other["three"], origin["two"]]
    other["one"]["k"] = 11
    other["more"][1]["k"] = 22
    other["three"]["k"] = 33
    other["more"][0]["k"] = 33
    other.save()

    saved = (config / "secrets.yaml").read_bytes()
    assert saved == b"one: {k: 11}\ntwo: {k: 22}\nthree: {k: 33}\n"
    assert load(config, "other.yaml").to_dict() == other.to_dict()


def test_every_document_of_an_included_file_counts_against_the_limit(config):
    """An include keeps all documents of its file, so copies of it are charged for all of them."""
    later = "---\n[" + "1, " * 20_000 + "1]\n"
    (config / "main.yaml").write_bytes(b"inc: !include streams.yaml\n")
    (config / "streams.yaml").write_bytes(b"a: 1\n" + later.encode())
    doc = load(config)
    with pytest.raises(yamlrocks.YAMLRocksParseError, match="too many nodes"):
        doc["more"] = [doc.node["inc"]] * 60

    assert doc.to_yaml() == b"inc: !include streams.yaml\n"


def test_a_document_stays_within_the_files_a_load_reads(config):
    """Copies of an include stop at the number of files one load reads."""
    (config / "main.yaml").write_bytes(
        b"inc: !include one.yaml\nold: !include one.yaml\n"
    )
    (config / "one.yaml").write_bytes(b"1\n")
    doc = load(config)
    include = doc.node["inc"]
    with pytest.raises(
        yamlrocks.YAMLRocksIncludeError, match="more files than a load allows"
    ):
        doc["old"] = [include] * 10_000
    assert doc.to_yaml() == b"inc: !include one.yaml\nold: !include one.yaml\n"

    # The one that is replaced does not count.
    doc["old"] = [include] * 9_999
    assert_saves(doc, config)


def test_a_directive_that_is_kept_counts_with_the_copies(config):
    """An include the new value restates stays, so it leaves room for one copy less."""
    before = b"a:\n  x: !include pw.yaml\nb: !include one.yaml\n"
    (config / "main.yaml").write_bytes(before)
    (config / "pw.yaml").write_bytes(b"!secret pw\n")
    (config / "secrets.yaml").write_bytes(b"pw: value\n")
    (config / "one.yaml").write_bytes(b"1\n")
    doc = load(config)
    include = doc.node["b"]
    with pytest.raises(
        yamlrocks.YAMLRocksIncludeError, match="more files than a load allows"
    ):
        doc["a"] = {"x": "value", "copies": [include] * 9_999}
    assert doc.to_yaml() == before

    doc["a"] = {"x": "value", "copies": [include] * 9_998}
    assert b"x: !include pw.yaml" in doc.to_yaml()
    assert_saves(doc, config)


KEEP_MISSING = (
    yamlrocks.OPT_SECRET_NOT_FOUND_WARN | yamlrocks.OPT_ENV_VAR_NOT_FOUND_WARN
)


@pytest.mark.parametrize("key", ["env", "secret", "file", "inside"])
def test_a_missing_reference_goes_only_where_it_may_be_missing(config, key):
    """A copy that would make the next load raise is refused; one that reads as null is not."""
    (config / "main.yaml").write_bytes(
        b"env: !env_var COPY_NOT_SET\nsecret: !secret nope\n"
        b"file: !include env.yaml\ninside: !include inside.yaml\n"
    )
    (config / "env.yaml").write_bytes(b"!env_var COPY_NOT_SET\n")
    (config / "inside.yaml").write_bytes(b"x: !secret nope\n")
    (config / "other.yaml").write_bytes(b"z: 1\n")
    origin = load(config, options=OPTIONS | KEEP_MISSING)

    strict = load(config, "other.yaml")
    with pytest.raises(
        yamlrocks.YAMLRocksIncludeError, match="what it names is missing"
    ):
        strict["n"] = origin.node[key]
    assert strict.to_yaml() == b"z: 1\n"

    other = load(config, "other.yaml", OPTIONS | KEEP_MISSING)
    other["n"] = origin.node[key]
    other.save()
    assert (
        load(config, "other.yaml", OPTIONS | KEEP_MISSING).to_dict() == other.to_dict()
    )


def test_deleted_entries_of_an_included_file_count_against_the_limit(config):
    """What was deleted from an include is still held by it, so its copies are charged for it."""
    (config / "main.yaml").write_bytes(b"inc: !include big.yaml\n")
    big = "a: 1\nnested:\n  big: [" + "1, " * 20_000 + "1]\n  b: 1\n"
    (config / "big.yaml").write_bytes(big.encode())
    doc = load(config)
    del doc["inc"]["nested"]["big"]
    with pytest.raises(yamlrocks.YAMLRocksParseError, match="too many nodes"):
        doc["more"] = [doc.node["inc"]] * 60

    assert "more" not in doc


@pytest.mark.parametrize(
    ("directive", "files", "reads"),
    [
        # A file that is no mapping is read and then dropped, with what it includes.
        (
            "!include_dir_merge_named",
            {"a.yaml": "1\n", "b.yaml": "!include ../one.yaml\n"},
            4,
        ),
        # Every directory below it is listed too.
        (
            "!include_dir_list",
            {"a.yaml": "1\n", "x/b.yaml": "2\n", "x/y/z/none.txt": ""},
            6,
        ),
    ],
)
def test_everything_a_directory_include_reads_is_counted(
    config, directive, files, reads
):
    """Copies of a directory include stop where a load stops, dropped files and all."""
    options = OPTIONS | yamlrocks.OPT_INCLUDE_DIR_RECURSIVE
    (config / "one.yaml").write_bytes(b"1\n")
    for name, text in files.items():
        path = config / "many" / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(text.encode())
    text = f"inc: {directive} many\n".encode()
    (config / "main.yaml").write_bytes(text)

    doc = load(config, options=options)
    include = doc.node["inc"]
    fits = 10_000 // reads - 1
    with pytest.raises(
        yamlrocks.YAMLRocksIncludeError, match="more files than a load allows"
    ):
        doc["more"] = [include] * (fits + 1)
    assert doc.to_yaml() == text

    doc["more"] = [include] * fits
    doc.save()
    assert load(config, options=options).to_dict() == doc.to_dict()


def merge_dropped(config, dropped):
    """`main.yaml` includes a directory of which `dropped` is a file that adds nothing."""
    (config / "many").mkdir()
    (config / "many" / "a.yaml").write_bytes(b"x: 1\n")
    (config / "many" / "b.yaml").write_bytes(dropped)
    (config / "main.yaml").write_bytes(b"inc: !include_dir_merge_named many\n")


@pytest.mark.parametrize("dropped", [b"!env_var COPY_NOT_SET\n", b"[!secret nope]\n"])
def test_a_missing_reference_in_a_dropped_file_is_refused(config, dropped):
    """A file that adds nothing to the directory is read all the same, so it can raise."""
    merge_dropped(config, dropped)
    (config / "other.yaml").write_bytes(b"z: 1\n")
    origin = load(config, options=OPTIONS | KEEP_MISSING)

    strict = load(config, "other.yaml")
    assert_refused(
        strict,
        lambda: strict.__setitem__("n", origin.node["inc"]),
        "what it names is missing",
    )

    lenient = load(config, "other.yaml", options=OPTIONS | KEEP_MISSING)
    lenient["n"] = origin.node["inc"]
    lenient.save()
    again = load(config, "other.yaml", options=OPTIONS | KEEP_MISSING)
    assert again.to_dict() == {"z": 1, "n": {"x": 1}}


def test_a_dropped_file_that_reads_the_target_is_refused(config):
    """The copy would make the file include itself, through a file that adds nothing."""
    merge_dropped(config, b"- !include ../other.yaml\n")
    (config / "other.yaml").write_bytes(b"z: 1\n")
    origin = load(config)
    doc = load(config, "other.yaml")
    assert_refused(
        doc,
        lambda: doc.__setitem__("n", origin.node["inc"]),
        "written in a file that it reads",
    )


@pytest.mark.parametrize(("length", "fits"), [(29, True), (30, False)])
def test_a_chain_in_a_dropped_file_stays_within_the_limit(config, length, fits):
    """The includes a dropped file leads to count for the depth of a copy."""
    merge_dropped(config, b"- !include ../two1.yaml\n")
    for name, count in (("one", 20), ("two", length)):
        for number in range(1, count):
            text = f"n: !include {name}{number + 1}.yaml\n"
            (config / f"{name}{number}.yaml").write_bytes(text.encode())
        (config / f"{name}{count}.yaml").write_bytes(b"end: 1\n")
    with (config / "main.yaml").open("ab") as main:
        main.write(b"one: !include one1.yaml\n")

    doc = load(config)
    end = doc["one"]
    for _ in range(19):
        end = end["n"]
    if fits:
        end["more"] = doc.node["inc"]
        assert_saves(doc, config)
    else:
        assert_refused(
            doc, lambda: end.__setitem__("more", doc.node["inc"]), "chain of includes"
        )


def test_a_directory_below_that_is_outside_the_base_is_refused(tmp_path):
    """An empty directory is no file, but a load refuses a link to one outside its base."""
    many = tmp_path / "sub" / "many"
    many.mkdir(parents=True)
    (tmp_path / "outside").mkdir()
    try:
        (many / "link").symlink_to(tmp_path / "outside", target_is_directory=True)
    except OSError:
        pytest.skip("this system does not allow symlinks")
    text = b"inc: !include_dir_list many\n"
    (tmp_path / "sub" / "one.yaml").write_bytes(text)
    (tmp_path / "sub" / "two.yaml").write_bytes(b"z: 1\n")

    options = OPTIONS | yamlrocks.OPT_INCLUDE_DIR_RECURSIVE
    origin = yamlrocks.loads(
        b"sub: !include sub/one.yaml\n", option=options, include_dir=tmp_path
    )
    doc = load(tmp_path / "sub", "two.yaml", options=options)
    assert_refused(
        doc,
        lambda: doc.__setitem__("n", origin["sub"].node["inc"]),
        "outside the include base",
    )


def test_the_entries_a_directory_include_lists_are_counted(config):
    """A load looks at every entry of a directory, also at those that are not YAML."""
    (config / "many").mkdir()
    for number in range(1_000):
        (config / "many" / f"{number}.txt").touch()
    (config / "main.yaml").write_bytes(b"inc: !include_dir_list many\n")

    doc = load(config)
    include = doc.node["inc"]
    assert_refused(
        doc,
        lambda: doc.__setitem__("more", [include] * 1_000),
        "more files than a load allows",
    )
    doc["more"] = [include] * 999


@pytest.mark.parametrize("form", ["!include_dir_merge_named", "!include_dir_named"])
def test_chains_from_two_files_of_a_directory_are_not_added_up(config, form):
    """Each file of a directory starts a chain of its own, so a copy of both fits."""
    (config / "many").mkdir()
    (config / "many" / "a.yaml").write_bytes(b"!include ../one1.yaml\n")
    (config / "many" / "b.yaml").write_bytes(b"right: !include ../two1.yaml\n")
    for name in ("one", "two"):
        for number in range(1, 30):
            text = f"!include {name}{number + 1}.yaml\n"
            (config / f"{name}{number}.yaml").write_bytes(text.encode())
        (config / f"{name}30.yaml").write_bytes(b"left: 1\n")
    (config / "main.yaml").write_bytes(f"inc: {form} many\n".encode())
    (config / "other.yaml").write_bytes(b"z: 1\n")

    doc = load(config, "other.yaml")
    doc["n"] = load(config).node["inc"]
    doc.save()
    assert load(config, "other.yaml").to_dict() == doc.to_dict()


def test_a_missing_directory_takes_nothing_of_the_limit(config):
    """A directory that does not exist is not listed, so a load allows any number of them."""
    (config / "main.yaml").write_bytes(b"inc: !include_dir_list missing\n")
    (config / "other.yaml").write_bytes(b"z: 1\n")
    doc = load(config)
    include = doc.node["inc"]
    doc["more"] = [include] * 10_000
    assert_saves(doc, config)

    other = load(config, "other.yaml")
    other["n"] = load(config).node["inc"]
    other.save()
    assert load(config, "other.yaml").to_dict() == {"z": 1, "n": []}


def test_a_missing_directory_outside_the_base_is_refused(tmp_path):
    """A load refuses a path outside its base, also when nothing is there."""
    (tmp_path / "sub").mkdir()
    (tmp_path / "sub" / "one.yaml").write_bytes(b"inc: !include_dir_list ../missing\n")
    (tmp_path / "sub" / "two.yaml").write_bytes(b"z: 1\n")
    origin = yamlrocks.loads(
        b"sub: !include sub/one.yaml\n", option=OPTIONS, include_dir=tmp_path
    )
    doc = load(tmp_path / "sub", "two.yaml")
    assert_refused(
        doc,
        lambda: doc.__setitem__("n", origin["sub"].node["inc"]),
        "outside the include base",
    )
