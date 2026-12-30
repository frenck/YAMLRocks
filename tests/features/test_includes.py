"""Native include resolution and writable includes."""

from __future__ import annotations

import io
import os
import re

import pytest

import deep
import opened_file
import reemit
import yamlrocks

RT_INC = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES


@pytest.fixture
def config_dir(tmp_path):
    (tmp_path / "automations.yaml").write_text(
        "- alias: morning  # turn on\n  trigger: sunrise\n"
        "- alias: night\n  trigger: sunset\n"
    )
    (tmp_path / "secrets.yaml").write_text("api_key: SECRET123\n")
    root = (
        "# Main config\n"
        "automation: !include automations.yaml\n"
        "secrets: !include secrets.yaml\n"
        "name: My Home\n"
    )
    return tmp_path, root


def test_fast_path_include_resolves(tmp_path):
    """Fast-path loading inlines an !include file's parsed content."""
    (tmp_path / "sub.yaml").write_text("nested:\n  deep: 1\n")
    result = yamlrocks.loads(
        b"top: !include sub.yaml\nx: 1\n",
        option=yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )
    assert result == {"top": {"nested": {"deep": 1}}, "x": 1}


def test_roundtrip_resolves_for_reading(config_dir):
    """Round-trip include mode resolves included content for reading."""
    tmp_path, root = config_dir
    doc = yamlrocks.loads(root.encode(), option=RT_INC, include_dir=str(tmp_path))
    assert doc["automation"][0]["alias"] == "morning"
    assert doc["name"] == "My Home"


def test_roundtrip_root_view_keeps_directives(config_dir):
    """Emitting the root view keeps !include directives without inlining."""
    tmp_path, root = config_dir
    doc = yamlrocks.loads(root.encode(), option=RT_INC, include_dir=str(tmp_path))
    out = doc.to_yaml().decode()
    assert "!include automations.yaml" in out
    assert "!include secrets.yaml" in out
    # The included content must not be inlined into the root view.
    assert "sunrise" not in out


def test_write_back_targets_included_file(config_dir):
    """Editing included data writes changes back to the included file."""
    tmp_path, root = config_dir
    doc = yamlrocks.loads(root.encode(), option=RT_INC, include_dir=str(tmp_path))
    doc["automation"][1]["trigger"] = "civil_dusk"

    changes = yamlrocks.dump_includes_map(doc)
    names = {os.path.basename(p) for p in changes}
    assert names == {"automations.yaml", "secrets.yaml"}

    automations = next(v for p, v in changes.items() if p.endswith("automations.yaml"))
    assert b"civil_dusk" in automations
    # An unrelated comment in the included file is preserved.
    assert b"# turn on" in automations


@pytest.mark.parametrize(
    "directive", ["!include parts/one.yaml", "!include_dir_list parts"]
)
@pytest.mark.parametrize(
    ("value", "expected"),
    [
        pytest.param(3, b"v: 1\nw: 2\nx: 3", id="plain"),
        pytest.param("a\nb\n", b"v: 1\nw: 2\nx: |\n  a\n  b\n", id="block-scalar"),
    ],
)
def test_write_back_keeps_a_missing_last_line_break(
    tmp_path, directive, value, expected
):
    """An included file that ends without a line break is written back without one."""
    (tmp_path / "parts").mkdir()
    (tmp_path / "parts" / "one.yaml").write_bytes(b"v: 1\nw: 2")
    root = f"a: {directive}\n".encode()
    doc = yamlrocks.loads(root, option=RT_INC, include_dir=str(tmp_path))

    part = doc["a"] if "dir" not in directive else doc["a"][0]
    part["x"] = value
    assert list(yamlrocks.dump_includes_map(doc).values()) == [expected]


def test_write_back_keeps_a_line_of_blanks_that_ends_the_file(tmp_path):
    """An edit in place leaves the blank lines at the end of an included file."""
    (tmp_path / "one.yaml").write_bytes(b"v: 1\n\n  ")
    doc = yamlrocks.loads(
        b"a: !include one.yaml\n", option=RT_INC, include_dir=str(tmp_path)
    )

    doc["a"]["v"] = 2

    assert list(yamlrocks.dump_includes_map(doc).values()) == [b"v: 2\n\n  "]


@pytest.mark.parametrize(
    "included",
    [b"v: 1\n\n", b"v: 1\n\n\n", b"v: 1\n  \n", b"v: 1", b"v: 1\r\n\r\n"],
)
def test_a_rebuilt_included_file_ends_the_way_it_was_loaded(tmp_path, included):
    """An included file rebuilt from the tree keeps the blank lines at its end."""
    (tmp_path / "one.yaml").write_bytes(included)
    doc = yamlrocks.loads(
        b"a: !include one.yaml\n", option=RT_INC, include_dir=str(tmp_path)
    )

    assert list(reemit.emit_includes_from_tree(doc).values()) == [included]


@pytest.mark.parametrize(
    ("included", "written"),
    [
        # The blank line is the block scalar's own, so it is written once.
        (b"v: |+\n  t\n\n", b"v: |+\n  t\n\nw: 2\n"),
        # A file without a root keeps its text, and its end is not the key's.
        (b"# header\n\n", b"# header\n\nw: 2\n"),
        (b"# header", b"# header\nw: 2"),
        (b"v: 1\n\n\n", b"v: 1\nw: 2\n\n\n"),
    ],
)
def test_a_key_added_to_an_included_file_keeps_its_end(tmp_path, included, written):
    """A key added to an included file leaves the blank lines at its end as they are."""
    (tmp_path / "one.yaml").write_bytes(included)
    doc = yamlrocks.loads(
        b"a: !include one.yaml\n", option=RT_INC, include_dir=str(tmp_path)
    )

    doc["a"]["w"] = 2

    assert list(yamlrocks.dump_includes_map(doc).values()) == [written]
    assert list(reemit.emit_includes_from_tree(doc).values()) == [written]


def test_a_rebuilt_included_file_of_the_lenient_reader_keeps_its_end(tmp_path):
    """An included file only OPT_PYYAML_COMPAT reads keeps the blank line at its end."""
    (tmp_path / "one.yaml").write_bytes(b"a: [\nx,\ny\n]\nv: 1\n\n")
    doc = yamlrocks.loads(
        b"a: !include one.yaml\n",
        option=RT_INC | yamlrocks.OPT_PYYAML_COMPAT,
        include_dir=str(tmp_path),
    )

    doc["a"]["v"] = [1]

    written = reemit.emit_includes_from_tree(doc)
    assert list(written.values()) == [b"a: [\n x,\n y\n ]\nv:\n- 1\n\n"]


def test_a_key_added_to_a_directory_member_keeps_its_end(tmp_path):
    """A key added to a file of an included directory leaves its end as it is."""
    members = tmp_path / "members"
    members.mkdir()
    (members / "one.yaml").write_bytes(b"v: |+\n  t\n\n")
    (members / "two.yaml").write_bytes(b"v: 1\n\n\n")
    doc = yamlrocks.loads(
        b"a: !include_dir_named members\n", option=RT_INC, include_dir=str(tmp_path)
    )

    doc["a"]["one"]["w"] = 2
    doc["a"]["two"]["w"] = 2

    written = yamlrocks.dump_includes_map(doc)
    assert written[str(members / "one.yaml")] == b"v: |+\n  t\n\nw: 2\n"
    assert written[str(members / "two.yaml")] == b"v: 1\nw: 2\n\n\n"


def test_same_file_included_twice_with_divergent_edits_is_rejected(tmp_path):
    """A file included twice cannot be written back with two different versions.

    Editing only one of the two occurrences makes the file's two subtrees re-emit
    to different bytes; write-back refuses rather than silently dropping one edit.
    An unmodified (identical) double-include still writes back cleanly.
    """
    (tmp_path / "shared.yaml").write_text("v: 1\n")
    root = b"a: !include shared.yaml\nb: !include shared.yaml\n"

    # Unmodified: both occurrences are identical, so there is no conflict.
    doc = yamlrocks.loads(root, option=RT_INC, include_dir=str(tmp_path))
    assert yamlrocks.dump_includes_map(doc)  # succeeds

    # Divergent: edit only the first occurrence.
    doc2 = yamlrocks.loads(root, option=RT_INC, include_dir=str(tmp_path))
    doc2["a"]["v"] = 999
    with pytest.raises(yamlrocks.YAMLRocksDecodeError, match="more than once"):
        yamlrocks.dump_includes_map(doc2)


def test_unmodified_include_reemits_verbatim(tmp_path):
    """An unmodified included file writes back byte-for-byte.

    The write-back uses each file's cached source, so a file the edit never
    touched is reproduced exactly - even formatting the AST emitter would
    otherwise normalize, like a compact block sequence and extra spacing before
    an inline comment.
    """
    included = (
        b"- alias: a    # extra spaces before the hash are kept\n"
        b"  trigger:\n"
        b"  - platform: x\n"
    )
    (tmp_path / "automations.yaml").write_bytes(included)
    root = b"automation: !include automations.yaml\n"
    doc = yamlrocks.loads(root, option=RT_INC, include_dir=str(tmp_path))

    changes = yamlrocks.dump_includes_map(doc)
    written = next(v for p, v in changes.items() if p.endswith("automations.yaml"))
    assert written == included  # verbatim, not reflowed


def test_editing_one_include_leaves_siblings_byte_identical(tmp_path):
    """Editing one included file re-emits only that file; siblings stay verbatim.

    The edited file is rendered from the AST (so the change lands) while keeping
    its compact sequence style; the untouched sibling is byte-for-byte identical.
    """
    autos = b"- alias: a\n  trigger:\n  - platform: x\n"
    scripts = b"greet:\n  sequence:\n  - service: notify.x   # keep spacing\n"
    (tmp_path / "automations.yaml").write_bytes(autos)
    (tmp_path / "scripts.yaml").write_bytes(scripts)
    root = b"automation: !include automations.yaml\nscript: !include scripts.yaml\n"
    doc = yamlrocks.loads(root, option=RT_INC, include_dir=str(tmp_path))

    doc["automation"][0]["alias"] = "edited"

    changes = yamlrocks.dump_includes_map(doc)
    written_autos = next(
        v for p, v in changes.items() if p.endswith("automations.yaml")
    )
    written_scripts = next(v for p, v in changes.items() if p.endswith("scripts.yaml"))
    assert b"alias: edited" in written_autos  # the edit landed
    assert b"  - platform: x" in written_autos  # compact sequence style kept
    assert written_scripts == scripts  # untouched sibling unchanged, byte for byte


def test_dump_includes_writes_files(config_dir):
    """dump_includes writes edited included content to disk."""
    tmp_path, root = config_dir
    doc = yamlrocks.loads(root.encode(), option=RT_INC, include_dir=str(tmp_path))
    doc["automation"][1]["trigger"] = "civil_dusk"
    yamlrocks.dump_includes(doc, include_dir=str(tmp_path))

    written = (tmp_path / "automations.yaml").read_text()
    assert "civil_dusk" in written


def test_dump_includes_requires_include_document():
    """dump_includes_map rejects a document loaded without includes."""
    doc = yamlrocks.loads(b"a: 1\n", option=yamlrocks.OPT_ROUND_TRIP)
    with pytest.raises(ValueError):
        yamlrocks.dump_includes_map(doc)


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
def test_dump_includes_does_not_write_through_a_swapped_symlink(config_dir):
    """A source file swapped for a symlink between load and write-back must be
    replaced, not followed: the write stays in the tree and the link target
    outside it is left untouched (an atomic, symlink-safe write)."""
    tmp_path, root = config_dir
    doc = yamlrocks.loads(root.encode(), option=RT_INC, include_dir=str(tmp_path))
    doc["automation"][1]["trigger"] = "civil_dusk"

    # Stage the attack: replace the tracked source file with a symlink that points
    # at a file outside the configuration tree.
    outside = tmp_path.parent / "outside.txt"
    outside.write_text("do-not-clobber\n")
    target = tmp_path / "automations.yaml"
    target.unlink()
    target.symlink_to(outside)

    yamlrocks.dump_includes(doc, include_dir=str(tmp_path))

    # The outside file is untouched, and the include path is now a real file.
    assert outside.read_text() == "do-not-clobber\n"
    assert not target.is_symlink()
    assert "civil_dusk" in target.read_text()


@pytest.fixture
def split_config(tmp_path):
    """A base whose root includes a file at its top and one two levels down,
    next to a directory outside the base."""
    base = tmp_path / "base"
    (base / "sub" / "deep").mkdir(parents=True)
    (tmp_path / "outside").mkdir()

    (base / "config.yaml").write_bytes(
        b"top: !include top.yaml\nin: !include sub/deep/inc.yaml\n"
    )
    (base / "top.yaml").write_bytes(b"v: 1\n")
    (base / "sub" / "deep" / "inc.yaml").write_bytes(b"v: 1\n")
    return base


def _load_with_both_includes_edited(base):
    """The document of `split_config`, with an edit in each included file."""
    doc = yamlrocks.load(base / "config.yaml", option=RT_INC)
    doc["top"]["v"] = 2
    doc["in"]["v"] = 2
    return doc


def _read_when_inside(path, base):
    """The check an include makes on the file it opened, without a load around it."""
    return yamlrocks._yamlrocks._read_when_inside(path, base)


@pytest.fixture
def inside_and_outside(tmp_path):
    """A `base` with `sub/Größe one.yaml` in it, and `base-two/one.yaml` beside it."""
    base = tmp_path / "base"
    (base / "sub").mkdir(parents=True)
    (base / "sub" / "Größe one.yaml").write_bytes(b"v: inside\n")
    outside = tmp_path / "base-two"
    outside.mkdir()
    (outside / "one.yaml").write_bytes(b"v: outside\n")
    return base, outside


def test_an_opened_file_inside_the_base_is_read(inside_and_outside):
    """The file an include opened is read when it is inside the base."""
    base, _ = inside_and_outside

    assert _read_when_inside(base / "sub" / "Größe one.yaml", base) == "v: inside\n"


def test_an_opened_file_outside_the_base_is_refused(inside_and_outside):
    """The file an include opened is refused when it is outside the base."""
    opened_file.skip_unless_located()
    base, outside = inside_and_outside

    assert _read_when_inside(outside / "one.yaml", base) is None
    assert _read_when_inside(base / ".." / "base-two" / "one.yaml", base) is None


def test_an_opened_file_that_is_missing_keeps_its_error(inside_and_outside):
    """A file that cannot be opened is an error of its own, not a refusal."""
    base, _ = inside_and_outside

    with pytest.raises(FileNotFoundError):
        _read_when_inside(base / "missing.yaml", base)


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
def test_an_opened_file_is_judged_by_where_a_symlink_leads(inside_and_outside):
    """A file opened through a symlink is inside or outside by where it really is."""
    opened_file.skip_unless_located()
    base, outside = inside_and_outside
    (base / "swapped").symlink_to(outside, target_is_directory=True)
    (base / "linked").symlink_to(base / "sub", target_is_directory=True)

    assert _read_when_inside(base / "swapped" / "one.yaml", base) is None
    assert _read_when_inside(base / "linked" / "Größe one.yaml", base) == "v: inside\n"


def _swap_for_symlink(directory, target):
    """Move `directory` aside and put a symlink to `target` in its place."""
    directory.rename(directory.with_name(directory.name + ".old"))
    directory.symlink_to(target, target_is_directory=True)


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
def test_save_refuses_a_root_swapped_out_of_the_base(tmp_path):
    """A root loaded from inside the base is not saved through a swapped directory."""
    base = tmp_path / "base"
    (base / "site").mkdir(parents=True)
    outside = tmp_path / "outside"
    outside.mkdir()
    (base / "site" / "config.yaml").write_bytes(b"a: 1\nb: !include ../part.yaml\n")
    (base / "part.yaml").write_bytes(b"v: 1\n")
    doc = yamlrocks.load(base / "site" / "config.yaml", option=RT_INC, include_dir=base)
    doc["a"] = 2
    doc["b"]["v"] = 2
    _swap_for_symlink(base / "site", outside)

    with pytest.raises(yamlrocks.YAMLRocksIncludeConfinementError) as refused:
        doc.save()

    assert refused.value.file == str(base / "site" / "config.yaml")
    assert list(outside.iterdir()) == []
    assert (base / "part.yaml").read_bytes() == b"v: 1\n"


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
def test_save_refuses_a_root_loaded_by_bare_name_and_swapped_out(tmp_path, monkeypatch):
    """A root loaded by its bare file name is held to the base like any other."""
    base = tmp_path / "base"
    (base / "site").mkdir(parents=True)
    outside = tmp_path / "outside"
    outside.mkdir()
    (base / "site" / "config.yaml").write_bytes(b"a: 1\n")
    monkeypatch.chdir(base / "site")
    doc = yamlrocks.load("config.yaml", option=RT_INC, include_dir=base)
    doc["a"] = 2
    monkeypatch.chdir(base)
    _swap_for_symlink(base / "site", outside)
    monkeypatch.chdir(base / "site")

    with pytest.raises(yamlrocks.YAMLRocksIncludeConfinementError):
        doc.save()

    assert list(outside.iterdir()) == []


def test_save_writes_a_root_loaded_by_bare_name(tmp_path, monkeypatch):
    """A root loaded by its bare file name, with includes, saves in place."""
    (tmp_path / "config.yaml").write_bytes(b"a: 1\nb: !include part.yaml\n")
    (tmp_path / "part.yaml").write_bytes(b"v: 1\n")
    monkeypatch.chdir(tmp_path)
    doc = yamlrocks.load("config.yaml", option=RT_INC)
    doc["a"] = 2

    assert doc.save() == ["config.yaml"]
    assert (tmp_path / "config.yaml").read_bytes() == b"a: 2\nb: !include part.yaml\n"


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
def test_save_to_a_given_path_is_not_held_to_the_base(tmp_path):
    """A path given to save() is the caller's choice, also outside the base."""
    base = tmp_path / "base"
    base.mkdir()
    (base / "config.yaml").write_bytes(b"a: 1\nb: !include part.yaml\n")
    (base / "part.yaml").write_bytes(b"v: 1\n")
    doc = yamlrocks.load(base / "config.yaml", option=RT_INC)
    doc["a"] = 2
    copy = tmp_path / "copy.yaml"

    assert doc.save(str(copy)) == [str(copy)]
    assert copy.read_bytes() == b"a: 2\nb: !include part.yaml\n"


WRITE_BACKS = [
    pytest.param(lambda doc: doc.save(), id="save"),
    pytest.param(yamlrocks.dump_includes, id="dump_includes"),
]


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
@pytest.mark.parametrize("write_back", WRITE_BACKS)
@pytest.mark.parametrize(
    ("swapped", "lands_in"),
    [("sub/deep", "."), ("sub", "deep"), ("sub", None)],
    ids=["parent", "ancestor", "ancestor_without_the_directory"],
)
def test_write_back_refuses_a_directory_swapped_out_of_the_base(
    split_config, write_back, swapped, lands_in
):
    """A directory swapped for a symlink out of the base refuses the whole write-back."""
    base = split_config
    outside = base.parent / "outside"
    if lands_in is not None:
        (outside / lands_in).mkdir(exist_ok=True)

    doc = _load_with_both_includes_edited(base)
    doc["added"] = "to the root"
    _swap_for_symlink(base / swapped, outside)
    root = (base / "config.yaml").read_bytes()

    with pytest.raises(
        yamlrocks.YAMLRocksIncludeConfinementError, match=r"inc\.yaml"
    ) as caught:
        write_back(doc)

    assert caught.value.file == str(base / "sub" / "deep" / "inc.yaml")
    assert not [path for path in outside.rglob("*") if path.is_file()]
    assert (base / "top.yaml").read_bytes() == b"v: 1\n"
    assert (base / "config.yaml").read_bytes() == root


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
@pytest.mark.parametrize("write_back", WRITE_BACKS)
def test_write_back_refuses_a_base_swapped_for_a_symlink(split_config, write_back):
    """The boundary is where the base was at load, not where its path leads now."""
    base = split_config
    outside = base.parent / "outside"
    (outside / "sub" / "deep").mkdir(parents=True)

    doc = _load_with_both_includes_edited(base)
    _swap_for_symlink(base, outside)

    with pytest.raises(yamlrocks.YAMLRocksIncludeConfinementError):
        write_back(doc)
    assert not [path for path in outside.rglob("*") if path.is_file()]


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
def test_save_ignores_a_swapped_directory_it_does_not_write_to(split_config):
    """save() checks the files it writes, so an unedited one elsewhere is no obstacle."""
    base = split_config
    doc = yamlrocks.load(base / "config.yaml", option=RT_INC)
    doc["top"]["v"] = 2
    _swap_for_symlink(base / "sub", base.parent / "outside")

    assert doc.save() == [str(base / "top.yaml")]
    assert (base / "top.yaml").read_bytes() == b"v: 2\n"


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
@pytest.mark.parametrize("write_back", WRITE_BACKS)
def test_write_back_follows_a_symlink_that_stays_inside_the_base(
    split_config, write_back
):
    """A directory swapped for a symlink to another place in the base is written through."""
    base = split_config
    (base / "moved").mkdir()

    doc = _load_with_both_includes_edited(base)
    _swap_for_symlink(base / "sub" / "deep", base / "moved")
    write_back(doc)

    assert (base / "moved" / "inc.yaml").read_bytes() == b"v: 2\n"
    assert (base / "top.yaml").read_bytes() == b"v: 2\n"


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
@pytest.mark.parametrize("write_back", WRITE_BACKS)
def test_write_back_works_for_a_base_given_through_a_symlink(split_config, write_back):
    """A base that is itself reached through a symlink is no escape."""
    base = split_config
    link = base.parent / "link"
    link.symlink_to(base, target_is_directory=True)

    write_back(_load_with_both_includes_edited(link))

    assert (base / "top.yaml").read_bytes() == b"v: 2\n"
    assert (base / "sub" / "deep" / "inc.yaml").read_bytes() == b"v: 2\n"


@pytest.mark.parametrize(
    ("write_back", "error"),
    [
        pytest.param(lambda doc: doc.save(), OSError, id="save"),
        pytest.param(yamlrocks.dump_includes, ValueError, id="dump_includes"),
    ],
)
def test_write_back_to_a_removed_directory_is_no_confinement_error(
    split_config, write_back, error
):
    """A directory that is gone fails the write itself, as a file that cannot be written."""
    base = split_config
    doc = _load_with_both_includes_edited(base)
    (base / "sub").rename(base / "sub.old")

    with pytest.raises(error, match="cannot write") as caught:
        write_back(doc)
    assert not isinstance(caught.value, yamlrocks.YAMLRocksIncludeConfinementError)


def test_save_writes_every_edited_file_inside_the_base(split_config):
    """save() writes the root and each edited include, and reports their paths."""
    base = split_config
    doc = _load_with_both_includes_edited(base)
    doc["added"] = 1

    assert doc.save() == [
        str(base / "top.yaml"),
        str(base / "sub" / "deep" / "inc.yaml"),
        str(base / "config.yaml"),
    ]
    assert (base / "top.yaml").read_bytes() == b"v: 2\n"
    assert (base / "sub" / "deep" / "inc.yaml").read_bytes() == b"v: 2\n"
    assert (base / "config.yaml").read_bytes().endswith(b"added: 1\n")


def test_save_writes_a_root_outside_the_base(split_config):
    """The root file is the caller's own path, so it may be outside the include base."""
    base = split_config
    root = base.parent / "outside" / "root.yaml"
    text = b"top: !include ../base/top.yaml\nname: one\n"
    root.write_bytes(text)

    doc = yamlrocks.loads(text, option=RT_INC, include_dir=base, root_path=root)
    doc.set_origin(str(root))
    doc["name"] = "two"
    doc["top"]["v"] = 2

    assert doc.save() == [str(base / "top.yaml"), str(root)]
    assert root.read_bytes() == b"top: !include ../base/top.yaml\nname: two\n"
    assert (base / "top.yaml").read_bytes() == b"v: 2\n"


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
def test_save_without_includes_has_no_boundary(tmp_path):
    """A document loaded without includes saves to its path, wherever that leads."""
    (tmp_path / "real").mkdir()
    (tmp_path / "conf").mkdir()
    path = tmp_path / "conf" / "app.yaml"
    path.write_bytes(b"port: 1\n")

    doc = yamlrocks.load(path, option=yamlrocks.OPT_ROUND_TRIP)
    doc["port"] = 2
    _swap_for_symlink(tmp_path / "conf", tmp_path / "real")

    assert doc.save() == [str(path)]
    assert (tmp_path / "real" / "app.yaml").read_bytes() == b"port: 2\n"


def test_include_dir_list(tmp_path):
    """!include_dir_list yields one entry per file in sorted order."""
    # !include_dir_list yields one entry per file (in sorted filename order).
    pkgs = tmp_path / "packages"
    pkgs.mkdir()
    (pkgs / "a.yaml").write_text("name: first\n")
    (pkgs / "b.yaml").write_text("name: second\n")
    result = yamlrocks.loads(
        b"items: !include_dir_list packages\n",
        option=yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )
    assert result["items"] == [{"name": "first"}, {"name": "second"}]


def test_include_dir_merge_list(tmp_path):
    """!include_dir_merge_list flattens per-file lists into one list."""
    # !include_dir_merge_list flattens the per-file lists into one.
    pkgs = tmp_path / "packages"
    pkgs.mkdir()
    (pkgs / "a.yaml").write_text("- 1\n- 2\n")
    (pkgs / "b.yaml").write_text("- 3\n")
    result = yamlrocks.loads(
        b"items: !include_dir_merge_list packages\n",
        option=yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )
    assert sorted(result["items"]) == [1, 2, 3]


def test_include_dir_named(tmp_path):
    """!include_dir_named maps each file's stem to its content."""
    pkgs = tmp_path / "things"
    pkgs.mkdir()
    (pkgs / "first.yaml").write_text("value: 1\n")
    (pkgs / "second.yaml").write_text("value: 2\n")
    result = yamlrocks.loads(
        b"things: !include_dir_named things\n",
        option=yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )
    assert result["things"] == {
        "first": {"value": 1},
        "second": {"value": 2},
    }


def test_include_dir_merge_named(tmp_path):
    """!include_dir_merge_named folds the per-file mappings into one."""
    pkgs = tmp_path / "packages"
    pkgs.mkdir()
    (pkgs / "a.yaml").write_text("sensor_a: 1\n")
    (pkgs / "b.yaml").write_text("sensor_b: 2\n")
    result = yamlrocks.loads(
        b"all: !include_dir_merge_named packages\n",
        option=yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )
    assert result["all"] == {"sensor_a": 1, "sensor_b": 2}


def test_include_dir_merge_named_collision_is_last_file_wins(tmp_path):
    """On a key collision, the file sorted last by name wins.

    Documents the defined merge order: files are read in sorted filename order
    and folded into one mapping, so a later file's key overrides an earlier
    one. ``OPT_DUPLICATE_KEYS_ERROR`` governs duplicates *within* a single
    document and does not turn cross-file overrides into an error.
    """
    pkgs = tmp_path / "packages"
    pkgs.mkdir()
    (pkgs / "a.yaml").write_text("shared: from_a\n")
    (pkgs / "z.yaml").write_text("shared: from_z\n")
    result = yamlrocks.loads(
        b"all: !include_dir_merge_named packages\n",
        option=yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )
    assert result["all"] == {"shared": "from_z"}


def test_include_dir_resolves_nested_directives(tmp_path):
    """A file loaded via !include_dir_named resolves its own !include, like
    a plain !include does."""
    pkgs = tmp_path / "pkgs"
    pkgs.mkdir()
    (pkgs / "a.yaml").write_text("inner: !include ../leaf.yaml\n")
    (tmp_path / "leaf.yaml").write_text("resolved: yes\n")
    result = yamlrocks.loads(
        b"all: !include_dir_named pkgs\n",
        option=yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )
    assert result == {"all": {"a": {"inner": {"resolved": "yes"}}}}


def test_missing_include_raises(tmp_path):
    """A missing included file raises YAMLRocksDecodeError."""
    with pytest.raises(yamlrocks.YAMLRocksDecodeError):
        yamlrocks.loads(
            b"x: !include nope.yaml\n",
            option=yamlrocks.OPT_INCLUDES,
            include_dir=str(tmp_path),
        )


def test_missing_include_names_the_file_as_written(tmp_path):
    """The error for a missing file names the argument of the directive."""
    with pytest.raises(
        yamlrocks.YAMLRocksIncludeNotFoundError,
        match=r"cannot read included file 'sub/nope\.yaml'",
    ):
        yamlrocks.loads(
            b"x: !include sub/nope.yaml\n",
            option=yamlrocks.OPT_INCLUDES,
            include_dir=tmp_path,
        )


def _assert_reads_every_way(base):
    """A plain include, a directory include and a secret all read from `base`."""
    data = yamlrocks.loads(
        "one: !include Größe/Één file.yaml\n"
        "all: !include_dir_named Größe\n"
        "secret: !secret token\n".encode(),
        option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS,
        include_dir=base,
    )
    assert data == {"one": {"v": 1}, "all": {"Één file": {"v": 1}}, "secret": "abc"}


@pytest.fixture
def accented_config(tmp_path):
    """An include base with spaces and accents in every name."""
    base = tmp_path / "My Cönfig"
    (base / "Größe").mkdir(parents=True)
    (base / "Größe" / "Één file.yaml").write_text("v: 1\n")
    (base / "secrets.yaml").write_text("token: abc\n")
    return base


def test_include_reads_paths_with_spaces_and_accents(accented_config):
    """An opened file whose path the system may spell its own way is inside the base."""
    _assert_reads_every_way(accented_config)


def test_include_reads_through_a_base_in_another_case(accented_config):
    """On a system that ignores case, a base given in another case still reads."""
    recased = accented_config.with_name(accented_config.name.swapcase())
    if not recased.exists():
        pytest.skip("this file system tells case apart")
    _assert_reads_every_way(recased)


def test_missing_relative_include_is_not_found_not_confinement(tmp_path, monkeypatch):
    """A missing in-tree file with a relative include_dir is not-found, not a
    confinement escape. Regression: a relative dir left the candidate path
    relative, so it failed the absolute-base check and was misreported as an
    attempt to escape the include directory."""
    monkeypatch.chdir(tmp_path)
    with pytest.raises(yamlrocks.YAMLRocksIncludeNotFoundError):
        yamlrocks.loads(
            b"x: !include missing.yaml\n",
            option=yamlrocks.OPT_INCLUDES,
            include_dir=".",
        )
    # A genuine escape is still a confinement error, even with a relative dir.
    with pytest.raises(yamlrocks.YAMLRocksIncludeConfinementError):
        yamlrocks.loads(
            b"x: !include ../escape.yaml\n",
            option=yamlrocks.OPT_INCLUDES,
            include_dir=".",
        )


def test_include_resolver_composes_tag_families(tmp_path, monkeypatch):
    """The include resolver expands !include, !secret, and !env_var together.

    Each tag family is independently gated, but a single load can enable all of
    them; this verifies they compose. The tags themselves are covered in depth by
    test_secret_tag and test_env_var_tag.
    """
    monkeypatch.setenv("YAMLROCKS_HOST", "example.com")
    (tmp_path / "secrets.yaml").write_text("api_key: SECRET123\n")
    (tmp_path / "sub.yaml").write_text("host: !env_var YAMLROCKS_HOST\n")
    data = yamlrocks.loads(
        b"s: !include sub.yaml\napi: !secret api_key\n",
        option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS | yamlrocks.OPT_ENV_VAR,
        include_dir=str(tmp_path),
    )
    assert data == {"s": {"host": "example.com"}, "api": "SECRET123"}


def test_root_includes_resolve_relative_to_root_file_directory(tmp_path):
    """A `!include` in the top-level file resolves relative to that file's own
    directory, even when `include_dir` points at a different (ancestor) directory.

    Registering the root under its real path (so it reports the right source
    file) means root includes follow the root file's location; confinement to
    `include_dir` still applies, since the target stays within it here.
    """
    sub = tmp_path / "sub"
    sub.mkdir()
    (sub / "data.yaml").write_text("value: 42\n")
    (sub / "main.yaml").write_text("section: !include data.yaml\n")
    data = yamlrocks.load(
        str(sub / "main.yaml"),
        option=yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),  # ancestor dir, differs from the file's own dir
    )
    assert data == {"section": {"value": 42}}


# -- The base directory is given or inferred, never the cwd ---------------------

# The flags that resolve against `include_dir`, alone and together.
_NEEDS_INCLUDE_DIR = {
    "includes": yamlrocks.OPT_INCLUDES,
    "secrets": yamlrocks.OPT_SECRETS,
    "both": yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS,
}


@pytest.fixture
def cwd_with_a_tree(tmp_path, monkeypatch):
    """A cwd that would satisfy an include and a secret, were it used as the base."""
    (tmp_path / "part.yaml").write_bytes(b"x: 1\n")
    (tmp_path / "secrets.yaml").write_bytes(b"pw: from-the-cwd\n")
    monkeypatch.chdir(tmp_path)
    return tmp_path


@pytest.mark.parametrize("option", _NEEDS_INCLUDE_DIR.values(), ids=_NEEDS_INCLUDE_DIR)
@pytest.mark.parametrize(
    "source",
    [b"a: !include part.yaml\npw: !secret pw\n", b"a: [unclosed\n"],
    ids=["resolvable-from-the-cwd", "not-yaml"],
)
def test_loads_without_include_dir_raises_before_parsing(
    option, source, cwd_with_a_tree
):
    """loads with a flag that resolves against include_dir raises TypeError without one, unparsed."""
    with pytest.raises(TypeError, match=r"^loads\(\) needs include_dir with OPT_"):
        yamlrocks.loads(source, option=option)


class _Unread(io.BytesIO):
    """A file object that fails the test if it is read."""

    def read(self, *args):
        """Fail: the call should have raised before reading the source."""
        pytest.fail("the source was read")


@pytest.mark.parametrize("option", _NEEDS_INCLUDE_DIR.values(), ids=_NEEDS_INCLUDE_DIR)
def test_load_file_object_without_include_dir_raises_before_reading(
    option, cwd_with_a_tree
):
    """load on a file object has no directory, so it raises like loads, before reading."""
    with pytest.raises(TypeError) as from_a_file_object:
        yamlrocks.load(_Unread(b"a: !include part.yaml\n"), option=option)
    with pytest.raises(TypeError) as from_bytes:
        yamlrocks.loads(b"a: !include part.yaml\n", option=option)

    assert str(from_a_file_object.value) == str(from_bytes.value)


def test_load_file_object_with_include_dir_resolves(tmp_path):
    """load on a file object resolves includes against the include_dir it is given."""
    (tmp_path / "part.yaml").write_bytes(b"x: 1\n")
    source = io.BytesIO(b"a: !include part.yaml\n")

    assert yamlrocks.load(
        source, option=yamlrocks.OPT_INCLUDES, include_dir=tmp_path
    ) == {"a": {"x": 1}}


def test_loads_with_include_dir_dot_resolves_against_the_cwd(cwd_with_a_tree):
    """include_dir="." keeps the current directory as the base when asked for explicitly."""
    loaded = yamlrocks.loads(
        b"a: !include part.yaml\npw: !secret pw\n",
        option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS,
        include_dir=".",
    )

    assert loaded == {"a": {"x": 1}, "pw": "from-the-cwd"}


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
@pytest.mark.parametrize(
    ("include_dir", "target"),
    [
        (".", "link.yaml"),
        (".", "missing/../link.yaml"),
        (".", "missing/../linked/file.yaml"),
        ("missing/..", "link.yaml"),
    ],
)
def test_symlink_out_of_the_base_is_refused_past_a_missing_segment(
    tmp_path, monkeypatch, include_dir, target
):
    """A path through a missing segment is confined by where it really leads."""
    outside = tmp_path / "outside"
    outside.mkdir()
    (outside / "file.yaml").write_bytes(b"x: 1\n")
    base = tmp_path / "base"
    base.mkdir()
    (base / "link.yaml").symlink_to(outside / "file.yaml")
    (base / "linked").symlink_to(outside, target_is_directory=True)
    monkeypatch.chdir(base)

    with pytest.raises(yamlrocks.YAMLRocksIncludeConfinementError):
        yamlrocks.loads(
            f"a: !include {target}\n".encode(),
            option=yamlrocks.OPT_INCLUDES,
            include_dir=include_dir,
        )


@pytest.mark.parametrize("include_dir", ["", "no-such-directory/.."])
@pytest.mark.parametrize("target", ["../outside.yaml", "{absolute}"])
def test_base_that_normalizes_to_nothing_is_still_a_boundary(
    tmp_path, monkeypatch, include_dir, target
):
    """An empty include_dir, or one that collapses to it, confines to the cwd."""
    outside = tmp_path / "outside.yaml"
    outside.write_bytes(b"x: 1\n")
    inside = tmp_path / "inside"
    inside.mkdir()
    (inside / "part.yaml").write_bytes(b"x: 2\n")
    monkeypatch.chdir(inside)
    escape = f"a: !include {target.format(absolute=outside.as_posix())}\n"

    with pytest.raises(yamlrocks.YAMLRocksIncludeConfinementError):
        yamlrocks.loads(
            escape.encode(), option=yamlrocks.OPT_INCLUDES, include_dir=include_dir
        )

    assert yamlrocks.loads(
        b"a: !include part.yaml\n",
        option=yamlrocks.OPT_INCLUDES,
        include_dir=include_dir,
    ) == {"a": {"x": 2}}


def test_load_path_resolves_against_its_own_directory_not_the_cwd(
    tmp_path, cwd_with_a_tree
):
    """load(path) resolves includes and secrets next to the file, not in the cwd."""
    config = tmp_path / "config"
    config.mkdir()
    (config / "part.yaml").write_bytes(b"x: 2\n")
    (config / "secrets.yaml").write_bytes(b"pw: next-to-the-file\n")
    (config / "configuration.yaml").write_bytes(
        b"a: !include part.yaml\npw: !secret pw\n"
    )

    loaded = yamlrocks.load(
        config / "configuration.yaml",
        option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS,
    )

    assert loaded == {"a": {"x": 2}, "pw": "next-to-the-file"}


# -- Directory-include enumeration: recursion, secrets, dotfiles ---------------


def test_include_dir_list_is_flat_by_default(tmp_path):
    """Without OPT_INCLUDE_DIR_RECURSIVE only the top level is read."""
    (tmp_path / "t").mkdir()
    (tmp_path / "t" / "zero.yaml").write_text("zero")
    (tmp_path / "t" / "sub").mkdir()
    (tmp_path / "t" / "sub" / "one.yaml").write_text("one")
    (tmp_path / "c.yaml").write_text("k: !include_dir_list t")
    data = yamlrocks.load(str(tmp_path / "c.yaml"), option=yamlrocks.OPT_INCLUDES)
    assert data == {"k": ["zero"]}


def test_include_dir_list_recursive_opt_walks_subdirs(tmp_path):
    """OPT_INCLUDE_DIR_RECURSIVE descends, top level before deeper, each sorted."""
    (tmp_path / "t").mkdir()
    (tmp_path / "t" / "zero.yaml").write_text("zero")
    (tmp_path / "t" / "sub").mkdir()
    (tmp_path / "t" / "sub" / "one.yaml").write_text("one")
    (tmp_path / "c.yaml").write_text("k: !include_dir_list t")
    data = yamlrocks.load(
        str(tmp_path / "c.yaml"),
        option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_INCLUDE_DIR_RECURSIVE,
    )
    assert data == {"k": ["zero", "one"]}


def test_include_dir_named_recursive_keys_by_stem(tmp_path):
    """Recursive !include_dir_named keys every file by its basename stem."""
    (tmp_path / "t").mkdir()
    (tmp_path / "t" / "a.yaml").write_text("x: 1")
    (tmp_path / "t" / "sub").mkdir()
    (tmp_path / "t" / "sub" / "b.yaml").write_text("y: 2")
    (tmp_path / "c.yaml").write_text("k: !include_dir_named t")
    data = yamlrocks.load(
        str(tmp_path / "c.yaml"),
        option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_INCLUDE_DIR_RECURSIVE,
    )
    assert data == {"k": {"a": {"x": 1}, "b": {"y": 2}}}


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
def test_include_dir_recursive_follows_a_symlinked_directory(tmp_path):
    """A recursive directory include descends into a symlink to another directory."""
    (tmp_path / "t").mkdir()
    (tmp_path / "other").mkdir()
    (tmp_path / "other" / "one.yaml").write_text("one")
    (tmp_path / "t" / "link").symlink_to("../other", target_is_directory=True)

    data = yamlrocks.loads(
        b"k: !include_dir_list t",
        option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_INCLUDE_DIR_RECURSIVE,
        include_dir=tmp_path,
    )

    assert data == {"k": ["one"]}


@pytest.mark.skipif(os.name != "posix", reason="symlink semantics differ on Windows")
def test_include_dir_recursive_reads_a_directory_for_every_link_to_it(tmp_path):
    """A directory two symlinks lead to is included twice: that is no loop."""
    (tmp_path / "t").mkdir()
    (tmp_path / "other").mkdir()
    (tmp_path / "other" / "one.yaml").write_text("one")
    for link in ("first", "second"):
        (tmp_path / "t" / link).symlink_to("../other", target_is_directory=True)

    data = yamlrocks.loads(
        b"k: !include_dir_list t",
        option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_INCLUDE_DIR_RECURSIVE,
        include_dir=tmp_path,
    )

    assert data == {"k": ["one", "one"]}


def test_include_dir_skips_secrets_yaml_only_with_secrets_opt(tmp_path):
    """secrets.yaml is content without OPT_SECRETS, skipped with it."""
    (tmp_path / "t").mkdir()
    (tmp_path / "t" / "first.yaml").write_text("one")
    (tmp_path / "t" / "secrets.yaml").write_text("some_secret: value")
    (tmp_path / "c.yaml").write_text("k: !include_dir_named t")
    without = yamlrocks.load(str(tmp_path / "c.yaml"), option=yamlrocks.OPT_INCLUDES)
    assert "secrets" in without["k"]
    with_secrets = yamlrocks.load(
        str(tmp_path / "c.yaml"),
        option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS,
    )
    assert with_secrets == {"k": {"first": "one"}}


def test_include_dir_skips_hidden_files_and_dirs(tmp_path):
    """Dotfiles and dot-directories are skipped during the walk."""
    (tmp_path / "t").mkdir()
    (tmp_path / "t" / "a.yaml").write_text("1")
    (tmp_path / "t" / ".hidden.yaml").write_text("2")
    (tmp_path / "t" / ".ignore").mkdir()
    (tmp_path / "t" / ".ignore" / "c.yaml").write_text("3")
    (tmp_path / "c.yaml").write_text("k: !include_dir_list t")
    data = yamlrocks.load(
        str(tmp_path / "c.yaml"),
        option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_INCLUDE_DIR_RECURSIVE,
    )
    assert data == {"k": [1]}


def test_empty_single_include_resolves_to_empty_mapping(tmp_path):
    """An empty !include file normalizes to {} (not None)."""
    (tmp_path / "empty.yaml").write_text("")
    data = yamlrocks.loads(
        b"k: !include empty.yaml",
        option=yamlrocks.OPT_INCLUDES,
        include_dir=str(tmp_path),
    )
    assert data == {"k": {}}


def test_empty_dir_named_entry_resolves_to_empty_mapping(tmp_path):
    """An empty file under !include_dir_named maps to {} (list forms exclude it)."""
    (tmp_path / "t").mkdir()
    (tmp_path / "t" / "full.yaml").write_text("a: 1\n")
    (tmp_path / "t" / "empty.yaml").write_text("")
    (tmp_path / "c.yaml").write_text("k: !include_dir_named t")
    data = yamlrocks.load(str(tmp_path / "c.yaml"), option=yamlrocks.OPT_INCLUDES)
    assert data == {"k": {"full": {"a": 1}, "empty": {}}}


@pytest.mark.parametrize(
    "tag",
    [
        "!include",
        "!include_dir_named",
        "!include_dir_list",
        "!include_dir_merge_named",
        "!include_dir_merge_list",
    ],
)
def test_include_tag_without_argument_errors(tag, tmp_path):
    """Every include tag requires a target; a bare tag is an error."""
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="needs an argument"):
        yamlrocks.loads(
            f"key: {tag}".encode(), option=yamlrocks.OPT_INCLUDES, include_dir=tmp_path
        )


def test_dir_named_key_annotated_with_included_file_location(tmp_path):
    """A synthetic dir-named key points at the included file's own line 1."""
    (tmp_path / "pkgs").mkdir()
    (tmp_path / "pkgs" / "alpha.yaml").write_text("x: 1\n")
    (tmp_path / "c.yaml").write_text("k: !include_dir_named pkgs")
    doc = yamlrocks.load(
        str(tmp_path / "c.yaml"),
        option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_ANNOTATED,
    )
    (key,) = list(doc["k"])
    assert key == "alpha"
    assert key.__file__.endswith(os.path.join("pkgs", "alpha.yaml"))
    assert key.__line__ == 1


# -- Structural validation follows !include boundaries (annotated mode) --------

# A document with an over-indented block (a block collection in mapping-key
# position): rejected as a root, and now equally when reached through an include.
_BAD = b"- platform: x\n      option1: abc\n"


def test_invalid_root_and_included_raise_identical_error(tmp_path):
    """The same malformed file errors identically as a root and via !include."""
    (tmp_path / "bad.yaml").write_bytes(_BAD)
    opt = yamlrocks.OPT_ANNOTATED | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_YAML_1_1

    with pytest.raises(yamlrocks.YAMLRocksParseError) as root:
        yamlrocks.loads(
            _BAD,
            option=opt,
            include_dir=tmp_path,
            root_path=str(tmp_path / "bad.yaml"),
        )

    (tmp_path / "configuration.yaml").write_text("iot_domain: !include bad.yaml\n")
    with pytest.raises(yamlrocks.YAMLRocksParseError) as via_include:
        yamlrocks.load(str(tmp_path / "configuration.yaml"), option=opt)

    # Same message and location; the included case points at the included file.
    assert root.value.message == via_include.value.message
    assert (root.value.line, root.value.column) == (
        via_include.value.line,
        via_include.value.column,
    )
    assert via_include.value.file.endswith("bad.yaml")
    assert (via_include.value.line, via_include.value.column) == (2, 14)


@pytest.mark.parametrize(
    ("directive", "make"),
    [
        ("k: !include bad.yaml", None),
        ("k: !include_dir_list d", "dir"),
        ("k: !include_dir_merge_list d", "dir"),
        ("k: !include_dir_named d", "dir"),
        ("k: !include_dir_merge_named d", "dir"),
    ],
)
def test_structural_error_in_included_file_is_reported(tmp_path, directive, make):
    """Every include form surfaces a structural error in a pulled-in file as a
    YAMLRocksParseError pointing at that file (not an opaque later failure)."""
    opt = yamlrocks.OPT_ANNOTATED | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_YAML_1_1
    if make == "dir":
        (tmp_path / "d").mkdir()
        (tmp_path / "d" / "bad.yaml").write_bytes(_BAD)
    else:
        (tmp_path / "bad.yaml").write_bytes(_BAD)
    (tmp_path / "c.yaml").write_text(directive + "\n")

    with pytest.raises(yamlrocks.YAMLRocksParseError) as err:
        yamlrocks.load(str(tmp_path / "c.yaml"), option=opt)
    assert err.value.file.endswith("bad.yaml")
    assert "block collection cannot be a mapping key" in str(err.value)


def test_valid_includes_unaffected_by_validation(tmp_path):
    """Validation does not disturb a valid include graph."""
    (tmp_path / "good.yaml").write_text("- platform: x\n")
    (tmp_path / "c.yaml").write_text("iot: !include good.yaml\n")
    opt = yamlrocks.OPT_ANNOTATED | yamlrocks.OPT_INCLUDES
    assert yamlrocks.load(str(tmp_path / "c.yaml"), option=opt) == {
        "iot": [{"platform": "x"}]
    }


# A collection (mapping or sequence) used as a mapping key is unhashable as a
# Python dict key, so YAMLRocks renders it as its hashable counterpart (a sequence
# becomes a tuple, a mapping a tuple of pairs). Annotated mode previously did not apply
# that conversion and raised an opaque `TypeError` ("cannot use
# 'YAMLRocksAnnotatedDict' as a dict key"); it now matches the fast path, including
# when the offending mapping is reached through an include.
_COMPLEX_KEY = b"[1, 2]: value\n"


@pytest.mark.parametrize(
    ("directive", "make"),
    [
        ("k: !include keyed.yaml", None),
        ("k: !include_dir_merge_named d", "dir"),
    ],
)
def test_complex_key_in_included_file_converts(tmp_path, directive, make):
    """A collection-as-mapping-key inside an included file converts to a hashable
    key under annotated mode instead of raising an opaque TypeError. Both a plain
    !include and a merge-named directory yield the same merged mapping."""
    opt = yamlrocks.OPT_ANNOTATED | yamlrocks.OPT_INCLUDES
    if make == "dir":
        (tmp_path / "d").mkdir()
        (tmp_path / "d" / "keyed.yaml").write_bytes(_COMPLEX_KEY)
    else:
        (tmp_path / "keyed.yaml").write_bytes(_COMPLEX_KEY)
    (tmp_path / "c.yaml").write_text(directive + "\n")

    data = yamlrocks.load(str(tmp_path / "c.yaml"), option=opt)
    assert data["k"] == {(1, 2): "value"}


def test_complex_key_agrees_between_fast_and_annotated_via_include(tmp_path):
    """The hashable key from an included file is identical with or without
    OPT_ANNOTATED, so annotated mode does not diverge from the fast path."""
    (tmp_path / "keyed.yaml").write_bytes(b"? {a: 1}\n: value\n")
    (tmp_path / "c.yaml").write_text("k: !include keyed.yaml\n")
    fast = yamlrocks.load(str(tmp_path / "c.yaml"), option=yamlrocks.OPT_INCLUDES)
    annotated = yamlrocks.load(
        str(tmp_path / "c.yaml"),
        option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_ANNOTATED,
    )
    assert fast == annotated == {"k": {(("a", 1),): "value"}}


def test_reject_complex_keys_fires_inside_an_included_file(tmp_path):
    """With OPT_REJECT_COMPLEX_KEYS, a complex key in an included file raises a
    located YAMLRocksComplexKeyError pointing at that file."""
    (tmp_path / "bad.yaml").write_bytes(b"{a: 1}: b\n")
    (tmp_path / "c.yaml").write_text("k: !include bad.yaml\n")
    opt = (
        yamlrocks.OPT_ANNOTATED
        | yamlrocks.OPT_INCLUDES
        | yamlrocks.OPT_REJECT_COMPLEX_KEYS
    )
    with pytest.raises(yamlrocks.YAMLRocksComplexKeyError) as err:
        yamlrocks.load(str(tmp_path / "c.yaml"), option=opt)
    assert err.value.file.endswith("bad.yaml")


# -- Include chains: a file whose root is itself a directive -------------------
#
# `a: !include mid.yaml` where `mid.yaml` is just `!include leaf.yaml`. The
# content belongs to `leaf.yaml`; `mid.yaml` holds only the directive. Every
# file keeps its own text: an edit lands in the leaf, and a file that is only a
# directive stays that directive.

CHAINS = {
    "two files": (
        {
            "root.yaml": "a: !include mid.yaml\n",
            "mid.yaml": "!include leaf.yaml\n",
            "leaf.yaml": "x: 1\n",
        },
        ("a",),
    ),
    "three files": (
        {
            "root.yaml": "a: !include one.yaml\n",
            "one.yaml": "!include two.yaml\n",
            "two.yaml": "!include leaf.yaml\n",
            "leaf.yaml": "x: 1\n",
        },
        ("a",),
    ),
    "headers, comments and empty documents": (
        {
            "root.yaml": "a: !include mid.yaml\n",
            "mid.yaml": (
                "%YAML 1.2\n%TAG !e! !\n---\n# head\n"
                "!e!include leaf.yaml # inline\n# foot\n...\n---\n...\n"
            ),
            "leaf.yaml": "%YAML 1.2\n---\n# leaf\nx: 1 # one\n",
        },
        ("a",),
    ),
    "root file is a chain": (
        {
            "root.yaml": "!include mid.yaml\n",
            "mid.yaml": "!include leaf.yaml\n",
            "leaf.yaml": "x: 1\n",
        },
        (),
    ),
    "sequence item": (
        {
            "root.yaml": "a:\n- !include mid.yaml\n- 2\n",
            "mid.yaml": "!include leaf.yaml\n",
            "leaf.yaml": "x: 1\n",
        },
        ("a", 0),
    ),
}


def _write_files(tmp_path, files):
    for name, text in files.items():
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
        # Bytes, so the text is the same on every platform: `write_text` turns
        # each newline into CRLF on Windows.
        (tmp_path / name).write_bytes(text.encode())


def _read_files(tmp_path, files):
    return {name: (tmp_path / name).read_bytes().decode() for name in files}


def _includes_map(doc):
    changes = yamlrocks.dump_includes_map(doc)
    return {os.path.basename(path): text.decode() for path, text in changes.items()}


def _at(data, path):
    for step in path:
        data = data[step]
    return data


@pytest.mark.parametrize("shape", CHAINS)
def test_unmodified_include_chain_writes_back_every_file_verbatim(tmp_path, shape):
    """An unmodified include chain writes every file back byte for byte."""
    files, _ = CHAINS[shape]
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    included = {name: text for name, text in files.items() if name != "root.yaml"}
    assert _includes_map(doc) == included
    assert doc.to_yaml().decode() == files["root.yaml"]
    assert doc.save() == []
    assert _read_files(tmp_path, files) == files


@pytest.mark.parametrize("shape", CHAINS)
def test_edit_behind_an_include_chain_lands_in_the_leaf(tmp_path, shape):
    """An edit behind an include chain is written to the file that holds it."""
    files, path = CHAINS[shape]
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    _at(doc, path)["x"] = 2

    expected = {**files, "leaf.yaml": files["leaf.yaml"].replace("x: 1", "x: 2")}
    included = {name: text for name, text in expected.items() if name != "root.yaml"}
    assert _includes_map(doc) == included

    written = {os.path.basename(path) for path in doc.save()}
    assert "leaf.yaml" in written
    assert not written & {"mid.yaml", "one.yaml", "two.yaml"}
    assert _read_files(tmp_path, files) == expected

    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert _at(reloaded.to_dict(), path) == {"x": 2}


def test_dump_includes_writes_an_edit_behind_a_chain_to_the_leaf(tmp_path):
    """dump_includes() writes an edit behind a chain to the leaf, not the middle."""
    files, _ = CHAINS["two files"]
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["x"] = 2

    yamlrocks.dump_includes(doc)
    assert _read_files(tmp_path, files) == {**files, "leaf.yaml": "x: 2\n"}


@pytest.mark.parametrize(
    "files",
    [
        {"root.yaml": "a: !include leaf.yaml\n", "leaf.yaml": "x: 1\n"},
        CHAINS["two files"][0],
    ],
    ids=["single include", "include chain"],
)
def test_replacing_an_included_value_rewrites_the_parent_file(tmp_path, files):
    """Replacing a whole included value lands in the parent file, chain or not."""
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"] = {"y": 1}

    assert _includes_map(doc) == {}
    assert [os.path.basename(path) for path in doc.save()] == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": "a:\n  y: 1\n"}

    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": {"y": 1}}


def test_chain_included_twice_rejects_an_edit_to_one_occurrence(tmp_path):
    """A chain included twice refuses an edit to one occurrence, as one file does."""
    files = {
        "root.yaml": "a: !include mid.yaml\nb: !include mid.yaml\n",
        "mid.yaml": "!include leaf.yaml\n",
        "leaf.yaml": "x: 1\n",
    }
    _write_files(tmp_path, files)

    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert _includes_map(doc) == {"mid.yaml": files["mid.yaml"], "leaf.yaml": "x: 1\n"}

    doc["a"]["x"] = 2
    with pytest.raises(
        yamlrocks.YAMLRocksDecodeError, match=r"leaf\.yaml.*more than once"
    ):
        yamlrocks.dump_includes_map(doc)


def test_save_refuses_two_different_edits_to_one_shared_leaf(tmp_path):
    """``save()`` writes nothing when two chains edit the leaf they share differently."""
    files = {
        "root.yaml": "a: !include one.yaml\nb: !include two.yaml\n",
        "one.yaml": "!include leaf.yaml\n",
        "two.yaml": "!include leaf.yaml\n",
        "leaf.yaml": "x: 1\n",
    }
    _write_files(tmp_path, files)

    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["x"] = 2
    doc["b"]["x"] = 3
    with pytest.raises(
        yamlrocks.YAMLRocksDecodeError, match=r"leaf\.yaml.*more than once"
    ):
        doc.save()

    assert _read_files(tmp_path, files) == files


def test_save_writes_a_shared_leaf_once_when_its_edits_agree(tmp_path):
    """``save()`` writes a leaf two chains share once when both hold the same edit."""
    files = {
        "root.yaml": "a: !include one.yaml\nb: !include two.yaml\n",
        "one.yaml": "!include leaf.yaml\n",
        "two.yaml": "!include leaf.yaml\n",
        "leaf.yaml": "x: 1\n",
    }
    _write_files(tmp_path, files)

    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["x"] = 2
    doc["b"]["x"] = 2

    assert doc.save() == [str(tmp_path / "leaf.yaml")]
    assert _read_files(tmp_path, files) == {**files, "leaf.yaml": "x: 2\n"}


@pytest.mark.parametrize(
    ("mid", "extra", "option", "expected", "members"),
    [
        (
            "!secret pw\n",
            {"secrets.yaml": "pw: hunter2\n"},
            yamlrocks.OPT_SECRETS,
            "hunter2",
            {},
        ),
        (
            "!env_var YAMLROCKS_CHAIN fallback\n",
            {},
            yamlrocks.OPT_ENV_VAR,
            "fallback",
            {},
        ),
        (
            "!include_dir_named d\n",
            {"d/one.yaml": "x: 1\n"},
            0,
            {"one": {"x": 1}},
            {"one.yaml": "x: 1\n"},
        ),
    ],
    ids=["secret", "env_var", "include_dir_named"],
)
def test_included_file_whose_root_is_another_directive_writes_back_verbatim(
    tmp_path, monkeypatch, mid, extra, option, expected, members
):
    """An included file whose root is another kind of directive stays verbatim."""
    monkeypatch.delenv("YAMLROCKS_CHAIN", raising=False)
    files = {"root.yaml": "a: !include mid.yaml\n", "mid.yaml": mid, **extra}
    _write_files(tmp_path, files)

    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC | option)
    assert doc.to_dict() == {"a": expected}
    assert _includes_map(doc) == {"mid.yaml": mid, **members}
    assert doc.save() == []
    assert _read_files(tmp_path, files) == files


def test_editing_a_directory_behind_an_include_keeps_the_directive(tmp_path):
    """An edit inside an !include_dir_named behind an !include lands in the member."""
    files = {
        "root.yaml": "a: !include mid.yaml\n",
        "mid.yaml": "!include_dir_named d\n",
        "d/one.yaml": "x: 1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["one"]["x"] = 2

    # The middle file holds only the directive, so the edit is not written
    # into it: it lands in the file of the directory it came from.
    expected = {**files, "d/one.yaml": "x: 2\n"}
    assert _includes_map(doc) == {"mid.yaml": files["mid.yaml"], "one.yaml": "x: 2\n"}
    assert doc.save() == [str(tmp_path / "d" / "one.yaml")]
    assert _read_files(tmp_path, files) == expected


def test_upgrade_behind_an_include_chain_rewrites_the_leaf(tmp_path):
    """OPT_UPGRADE_1_1 rewrites a 1.1 scalar behind a chain in the leaf file."""
    files = {**CHAINS["two files"][0], "leaf.yaml": "x: yes\n"}
    _write_files(tmp_path, files)
    option = RT_INC | yamlrocks.OPT_UPGRADE_1_1
    doc = yamlrocks.load(tmp_path / "root.yaml", option=option)

    assert _includes_map(doc) == {
        "mid.yaml": files["mid.yaml"],
        "leaf.yaml": "x: true\n",
    }
    doc.save()
    assert _read_files(tmp_path, files) == {**files, "leaf.yaml": "x: true\n"}


# -- An edit in an included file changes nothing else in it --------------------
#
# The edits go into the file's own text, as they do in the root file: the rest
# of it keeps its spacing, comments and line endings.

SPACED_ROOT = "a:   !include leaf.yaml\nb:  [1,  2]\n"


def _set(path, value):
    def edit(doc):
        _at(doc, path[:-1])[path[-1]] = value

    return edit


def _delete(path):
    def edit(doc):
        del _at(doc, path[:-1])[path[-1]]

    return edit


def _on_node(path, attribute, value):
    def edit(doc):
        node = doc.node
        for step in path:
            node = node[step]
        setattr(node, attribute, value)

    return edit


IN_PLACE = {
    "replaced": (
        {"leaf.yaml": "x:   1\ny: [3,  4]\nz: 5\n"},
        _set(("a", "z"), 6),
        {"leaf.yaml": "x:   1\ny: [3,  4]\nz: 6\n"},
    ),
    "deleted": (
        {"leaf.yaml": "x:   1\ny: [3,  4]\nz: 5\n"},
        _delete(("a", "x")),
        {"leaf.yaml": "y: [3,  4]\nz: 5\n"},
    ),
    "added": (
        {"leaf.yaml": "x:   1\ny: [3,  4]\n"},
        _set(("a", "n"), 7),
        {"leaf.yaml": "x:   1\ny: [3,  4]\nn: 7\n"},
    ),
    "comment": (
        {"leaf.yaml": "x:   1\ny: [3,  4]\n"},
        _on_node(("a", "x"), "comment", "note"),
        {"leaf.yaml": "x:   1 # note\ny: [3,  4]\n"},
    ),
    "anchor": (
        {"leaf.yaml": "x:   1\ny: [3,  4]\n"},
        _on_node(("a", "x"), "anchor", "one"),
        {"leaf.yaml": "x:   &one 1\ny: [3,  4]\n"},
    ),
    "item": (
        {"leaf.yaml": "- 1\n-   [3,  4]\n"},
        _set(("a", 0), 9),
        {"leaf.yaml": "- 9\n-   [3,  4]\n"},
    ),
    "item appended": (
        {"leaf.yaml": "# top\n- 1   # one\n-   [3,  4]\n"},
        lambda doc: doc["a"].append({"k": 5}),
        {"leaf.yaml": "# top\n- 1   # one\n-   [3,  4]\n- k: 5\n"},
    ),
    "item inserted first": (
        {"leaf.yaml": "# top\n- 1   # one\n-   [3,  4]\n"},
        lambda doc: doc["a"].insert(0, 0),
        {"leaf.yaml": "# top\n- 0\n- 1   # one\n-   [3,  4]\n"},
    ),
    "item popped": (
        {"leaf.yaml": "- 1   # one\n-   [3,  4]\n- 5\n"},
        lambda doc: doc["a"].pop(1),
        {"leaf.yaml": "- 1   # one\n- 5\n"},
    ),
    "key inserted first": (
        {"leaf.yaml": "# top\nx:   1   # one\ny: [3,  4]\n"},
        lambda doc: doc["a"].insert("n", 0, before="x"),
        {"leaf.yaml": "# top\nn: 0\nx:   1   # one\ny: [3,  4]\n"},
    ),
    "key inserted last": (
        {"leaf.yaml": "x:   1\ny: [3,  4]\n"},
        lambda doc: doc["a"].insert("n", {"k": 5}, after="y"),
        {"leaf.yaml": "x:   1\ny: [3,  4]\nn:\n  k: 5\n"},
    ),
    "flow item appended": (
        {"leaf.yaml": "[1,  2]   # c\n"},
        lambda doc: (doc["a"].append(3), doc["a"].insert(0, 0)),
        {"leaf.yaml": "[0,  1,  2,  3]   # c\n"},
    ),
    "flow item popped": (
        {"leaf.yaml": "x: [\n    1,  # one\n    2\n  ]\ny: 5\n"},
        lambda doc: doc["a"]["x"].pop(),
        {"leaf.yaml": "x: [\n    1  # one\n  ]\ny: 5\n"},
    ),
    "comments and blank lines": (
        {"leaf.yaml": "# top\nx:   1  # c\n\n# above y\ny: [3,  4]\n# end\n"},
        _set(("a", "x"), 2),
        {"leaf.yaml": "# top\nx:   2  # c\n\n# above y\ny: [3,  4]\n# end\n"},
    ),
    "crlf": (
        {"leaf.yaml": "x:   1\r\ny: [3,  4]\r\n"},
        _set(("a", "x"), 2),
        {"leaf.yaml": "x:   2\r\ny: [3,  4]\r\n"},
    ),
    "byte order mark": (
        {"leaf.yaml": "\ufeffx:   1\ny: [3,  4]\n"},
        _set(("a", "x"), 2),
        {"leaf.yaml": "\ufeffx:   2\ny: [3,  4]\n"},
    ),
    "headers and a later document": (
        {"leaf.yaml": "%YAML 1.2\n---\nx:   1\n---\ny: [3,  4]\n"},
        _set(("a", "x"), 2),
        {"leaf.yaml": "%YAML 1.2\n---\nx:   2\n---\ny: [3,  4]\n"},
    ),
    "anchor on the file's root": (
        {"leaf.yaml": "&base\nx:   1\ny: [3,  4]\n"},
        _set(("a", "x"), 2),
        {"leaf.yaml": "&base\nx:   2\ny: [3,  4]\n"},
    ),
    "directive in the file": (
        {
            "leaf.yaml": "x:   1\nn: {p: !include deep.yaml,  q: 1}\n",
            "deep.yaml": "k:  1\n",
        },
        _set(("a", "x"), 2),
        {"leaf.yaml": "x:   2\nn: {p: !include deep.yaml,  q: 1}\n"},
    ),
    "file behind a directive in the file": (
        {
            "leaf.yaml": "x:   1\nn: !include deep.yaml\n",
            "deep.yaml": "q:  1\nr: [1,  2]\n",
        },
        _set(("a", "n", "q"), 2),
        {"deep.yaml": "q:  2\nr: [1,  2]\n"},
    ),
}


@pytest.mark.parametrize("edit", IN_PLACE)
def test_an_edit_in_an_included_file_keeps_the_rest_of_it(tmp_path, edit):
    """An edit in an included file is written into its text; the rest stays as typed."""
    leaves, change, changed = IN_PLACE[edit]
    files = {"root.yaml": SPACED_ROOT, **leaves}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    change(doc)
    expected_data = doc.to_dict()

    assert {os.path.basename(path) for path in doc.save()} == set(changed)
    assert _read_files(tmp_path, files) == {**files, **changed}

    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == expected_data


def test_an_edit_in_the_root_and_an_included_file_keeps_both_as_typed(tmp_path):
    """Edits in the root file and in an included file each go into their own text."""
    files = {"root.yaml": SPACED_ROOT, "leaf.yaml": "x:   1\ny: [3,  4]\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["x"] = 2
    doc["b"][0] = 5

    doc.save()
    assert _read_files(tmp_path, files) == {
        "root.yaml": "a:   !include leaf.yaml\nb:  [5,  2]\n",
        "leaf.yaml": "x:   2\ny: [3,  4]\n",
    }


def test_one_edit_through_an_include_and_a_directory_writes_the_kept_text(tmp_path):
    """A file read as an include and as a directory member takes one edit made through both."""
    files = {
        "root.yaml": "a: !include d/one.yaml\nb: !include_dir_named d\n",
        "d/one.yaml": "x:   1\ny: [3,  4]\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["x"] = 2
    doc["b"]["one"]["x"] = 2

    assert _includes_map(doc) == {"one.yaml": "x:   2\ny: [3,  4]\n"}
    doc.save()
    assert _read_files(tmp_path, files) == {
        **files,
        "d/one.yaml": "x:   2\ny: [3,  4]\n",
    }


def test_an_edit_that_changes_nothing_in_a_file_included_twice_writes_it_as_is(
    tmp_path,
):
    """A value set to what it was through one of two includes of a file is no conflict."""
    files = {
        "root.yaml": "a: !include one.yaml\nb: !include one.yaml\n",
        "one.yaml": "x:   1\ny: [3,  4]\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["x"] = 1

    assert _includes_map(doc) == {"one.yaml": files["one.yaml"]}
    doc.save()
    assert _read_files(tmp_path, files) == files


@pytest.mark.parametrize(
    "text",
    ["x:   1\ny: [3,  4]\n", "x:   1\ny: [3,  4]\n---\nz:  2\n"],
    ids=["one-document", "two-documents"],
)
def test_a_file_included_twice_takes_one_edit_made_two_ways(tmp_path, text):
    """One edit through both includes agrees, also with a comment set and cleared in one."""
    files = {
        "root.yaml": "a: !include one.yaml\nb: !include one.yaml\n",
        "one.yaml": text,
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["x"] = 2
    doc["b"]["x"] = 2
    doc.node["a"]["x"].comment = "note"
    doc.node["a"]["x"].comment = None

    assert _includes_map(doc) == {"one.yaml": text.replace("x:   1", "x:   2")}


@pytest.mark.parametrize(
    "root",
    [
        "a: !include d/one.yaml\nb: !include d/one.yaml\nc: !include_dir_named d\n",
        "c: !include_dir_named d\na: !include d/one.yaml\nb: !include d/one.yaml\n",
    ],
    ids=["includes-first", "directory-first"],
)
def test_a_file_read_three_ways_takes_one_edit_in_any_order(tmp_path, root):
    """An untouched include, an edited include and an edited directory member agree in any order."""
    files = {"root.yaml": root, "d/one.yaml": "x:   1\ny: [3,  4]\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["b"]["x"] = 1
    doc["c"]["one"]["x"] = 1

    assert _includes_map(doc) == {"one.yaml": files["d/one.yaml"]}


def test_two_edits_through_an_include_and_a_directory_are_refused(tmp_path):
    """Different edits to one file through an include and a directory still conflict."""
    files = {
        "root.yaml": "a: !include d/one.yaml\nb: !include_dir_named d\n",
        "d/one.yaml": "x:   1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["x"] = 2
    doc["b"]["one"]["x"] = 3

    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="conflicting edits"):
        doc.save()
    assert _read_files(tmp_path, files) == files


@pytest.mark.parametrize(
    ("root", "leaf", "edit", "written"),
    [
        pytest.param(
            "a: !include leaf.yaml\nb: 2\nc: 3\n",
            "x: 1\ny: abcdefghijklmnopqr\n",
            lambda doc: (doc["a"].__delitem__("x"), doc.__delitem__("a")),
            "b: 2\nc: 3\n",
            id="after-an-edit-in-it",
        ),
        pytest.param(
            "a:   !include leaf.yaml\nb:  2\n",
            "x: 1\n",
            lambda doc: doc.__delitem__("a"),
            "b:  2\n",
            id="alone",
        ),
        pytest.param(
            "a: !include leaf.yaml # note\nb:  2\n",
            'x: "q # not"\n',
            lambda doc: doc.__delitem__("a"),
            "b:  2\n",
            id="with-a-comment",
        ),
    ],
)
def test_deleting_an_include_takes_only_its_own_lines(
    tmp_path, root, leaf, edit, written
):
    """Deleting an include leaves out its own lines in the file that holds it, and no others."""
    _write_files(tmp_path, {"root.yaml": root, "leaf.yaml": leaf})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    edit(doc)

    assert doc.to_yaml().decode() == written


def test_dump_includes_map_writes_an_edit_into_the_included_text(tmp_path):
    """dump_includes_map gives the edited file as its text with the edit written in."""
    files = {"root.yaml": SPACED_ROOT, "leaf.yaml": "x:   1\ny: [3,  4]\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["x"] = 2

    assert _includes_map(doc) == {"leaf.yaml": "x:   2\ny: [3,  4]\n"}


# -- Directory includes: each file a directory read is written back as itself --
#
# A directory include builds one mapping or sequence out of many files. An edit
# inside the content of one of them lands in that file, which keeps its own
# header and comments, and the other files are left alone. An edit that no
# single file can store is refused before anything is written.

MEMBER = "%YAML 1.2\n---\n# head\nx: 1 # one\n# foot\n"

DIRECTORIES = {
    "!include_dir_named": (
        {"d/one.yaml": MEMBER, "d/two.yaml": "y: 1\n"},
        ("one",),
    ),
    "!include_dir_list": (
        {"d/one.yaml": MEMBER, "d/two.yaml": "y: 1\n"},
        (0,),
    ),
    "!include_dir_merge_named": (
        {"d/one.yaml": MEMBER, "d/two.yaml": "y: 1\n"},
        (),
    ),
    "!include_dir_merge_list": (
        {
            "d/one.yaml": "%YAML 1.2\n---\n# head\n- x: 1 # one\n# foot\n",
            "d/two.yaml": "- y: 1\n",
        },
        (0,),
    ),
}


def _directory_files(tag):
    members, path = DIRECTORIES[tag]
    return {"root.yaml": f"a: {tag} d\n", **members}, ("a", *path)


def _saved(doc):
    return sorted(os.path.basename(path) for path in doc.save())


@pytest.mark.parametrize("tag", DIRECTORIES)
def test_unmodified_directory_writes_back_every_file_verbatim(tmp_path, tag):
    """An unmodified directory include writes every file it read back byte for byte."""
    files, _ = _directory_files(tag)
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    assert _includes_map(doc) == {
        "one.yaml": files["d/one.yaml"],
        "two.yaml": files["d/two.yaml"],
    }
    assert doc.to_yaml().decode() == files["root.yaml"]
    assert doc.save() == []
    assert _read_files(tmp_path, files) == files


@pytest.mark.parametrize("tag", DIRECTORIES)
def test_edit_inside_a_directory_lands_in_the_file_it_came_from(tmp_path, tag):
    """An edit inside a directory include is written to its file, header and comments kept."""
    files, path = _directory_files(tag)
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    _at(doc, path)["x"] = 2

    edited = files["d/one.yaml"].replace("x: 1", "x: 2")
    assert _includes_map(doc) == {"one.yaml": edited, "two.yaml": files["d/two.yaml"]}
    assert _saved(doc) == ["one.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/one.yaml": edited}

    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert _at(reloaded.to_dict(), path)["x"] == 2


def test_replacing_a_named_value_rewrites_its_file(tmp_path):
    """Replacing the whole value under a !include_dir_named key rewrites that file."""
    files, _ = _directory_files("!include_dir_named")
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["one"] = {"z": 3}

    edited = "%YAML 1.2\n---\n# head\nz: 3\n# foot\n"
    assert _saved(doc) == ["one.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/one.yaml": edited}


def test_an_edit_to_one_listed_document_rewrites_its_whole_file(tmp_path):
    """An edit to one document of a !include_dir_list file keeps its other documents."""
    files = {
        "root.yaml": "a: !include_dir_list d\n",
        "d/one.yaml": "%YAML 1.2\n---\nx: 1\n---\n# second\ny: 2\n",
        "d/two.yaml": "z: 3\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert doc.to_dict() == {"a": [{"x": 1}, {"y": 2}, {"z": 3}]}

    doc["a"][1]["y"] = 5
    edited = "%YAML 1.2\n---\nx: 1\n---\n# second\ny: 5\n"
    assert _saved(doc) == ["one.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/one.yaml": edited}


def test_an_empty_named_file_takes_an_edit(tmp_path):
    """An empty file under !include_dir_named is written once a key goes into it."""
    files = {"root.yaml": "a: !include_dir_named d\n", "d/empty.yaml": ""}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["empty"]["k"] = 1

    assert _saved(doc) == ["empty.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/empty.yaml": "k: 1\n"}


# -- Included files without content --------------------------------------------
#
# A file with no document root reads as an empty mapping through an include.
# Written back, it must stay without a root: a `{}` reads the same through the
# include, but turns a file that reads as nothing on its own into a mapping.

#: Files that hold no document root.
ROOTLESS_FILES = {
    "empty": "",
    "only a newline": "\n",
    "only a comment": "# nothing here yet\n",
}

#: The ways a rootless file is included: the root file, the included file's
#: name, and the path to the empty mapping it reads as.
ROOTLESS_INCLUDES = {
    "mapping value": ("a: !include e.yaml\n", "e.yaml", ("a",)),
    "sequence item": ("- !include e.yaml\n- 2\n", "e.yaml", (0,)),
    "named directory": ("a: !include_dir_named d\n", "d/e.yaml", ("a", "e")),
}


@pytest.mark.parametrize("include", ROOTLESS_INCLUDES)
@pytest.mark.parametrize("text", ROOTLESS_FILES)
def test_a_rootless_file_renders_from_the_tree_as_it_was(tmp_path, text, include):
    """An included file without a root renders from the tree as its own text, without a `{}`."""
    root, name, _ = ROOTLESS_INCLUDES[include]
    files = {"root.yaml": root, name: ROOTLESS_FILES[text]}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    rendered = reemit.emit_includes_from_tree(doc)
    assert {os.path.basename(path): data for path, data in rendered.items()} == {
        "e.yaml": files[name].encode()
    }


@pytest.mark.parametrize("include", ROOTLESS_INCLUDES)
@pytest.mark.parametrize("text", ROOTLESS_FILES)
def test_an_undone_edit_leaves_a_rootless_file_as_it_was(tmp_path, text, include):
    """An edit undone inside a file without a root writes the file back as it was."""
    root, name, path = ROOTLESS_INCLUDES[include]
    files = {"root.yaml": root, name: ROOTLESS_FILES[text]}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    _at(doc, path)["k"] = 1
    del _at(doc, path)["k"]

    assert _includes_map(doc) == {"e.yaml": files[name]}
    yamlrocks.dump_includes(doc)
    assert _read_files(tmp_path, files) == files
    # The key added and deleted again leaves nothing to save.
    assert _saved(doc) == []
    assert _read_files(tmp_path, files) == files
    assert yamlrocks.loads((tmp_path / name).read_bytes()) is None


@pytest.mark.parametrize("text", ROOTLESS_FILES)
def test_an_edit_lands_after_the_text_of_a_rootless_file(tmp_path, text):
    """A key written into a file without a root goes after the text it had."""
    files = {"root.yaml": "a: !include e.yaml\n", "e.yaml": ROOTLESS_FILES[text]}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["k"] = 1

    assert _saved(doc) == ["e.yaml"]
    edited = ROOTLESS_FILES[text] + "k: 1\n"
    assert _read_files(tmp_path, files) == {**files, "e.yaml": edited}


def test_removing_a_merged_key_rewrites_the_file_it_came_from(tmp_path):
    """Removing a key from !include_dir_merge_named rewrites only its file."""
    files = {
        "root.yaml": "a: !include_dir_merge_named d\n",
        "d/one.yaml": "# head\nx: 1\ny: 2 # two\n",
        "d/two.yaml": "z: 3\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    del doc["a"]["x"]
    doc["a"]["z"] = 4

    assert _saved(doc) == ["one.yaml", "two.yaml"]
    assert _read_files(tmp_path, files) == {
        **files,
        "d/one.yaml": "# head\ny: 2 # two\n",
        "d/two.yaml": "z: 4\n",
    }

    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": {"y": 2, "z": 4}}


def test_removing_a_merged_item_rewrites_the_file_it_came_from(tmp_path):
    """Removing an item from !include_dir_merge_list rewrites only its file."""
    files = {
        "root.yaml": "a: !include_dir_merge_list d\n",
        "d/one.yaml": "- 1\n- 2 # two\n",
        "d/three.yaml": "- 3\n",
        "d/two.yaml": "solo\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert doc.to_dict() == {"a": [1, 2, 3, "solo"]}

    # A file whose root is a sequence loses the item. One whose root is the
    # item itself has nothing left, and comes back empty.
    del doc["a"][3]
    del doc["a"][0]
    doc["a"][1] = 30

    assert _saved(doc) == ["one.yaml", "three.yaml", "two.yaml"]
    assert _read_files(tmp_path, files) == {
        **files,
        "d/one.yaml": "- 2 # two\n",
        "d/three.yaml": "- 30\n",
        "d/two.yaml": "",
    }

    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": [2, 30]}


def _add_key(doc):
    doc["a"]["new"] = 1


def _remove_key(doc):
    del doc["a"]["one"]


def _remove_item(doc):
    del doc["a"][0]


@pytest.mark.parametrize(
    ("tag", "files", "edit", "message"),
    [
        (
            "!include_dir_named",
            {"d/one.yaml": "x: 1\n"},
            _add_key,
            "has a key that none of its files holds; write-back cannot create a file",
        ),
        (
            "!include_dir_named",
            {"d/one.yaml": "x: 1\n"},
            _remove_key,
            "lost a key; write-back cannot delete the file it came from",
        ),
        (
            "!include_dir_list",
            {"d/one.yaml": "x: 1\n"},
            _remove_item,
            "had an item added or removed; write-back cannot tell which file",
        ),
        (
            "!include_dir_merge_named",
            {"d/one.yaml": "x: 1\n"},
            _add_key,
            "has a key that none of its files holds; write-back cannot choose a file",
        ),
    ],
    ids=[
        "named key added",
        "named key removed",
        "list item removed",
        "merge_named key added",
    ],
)
def test_a_directory_edit_no_file_can_store_is_refused(
    tmp_path, tag, files, edit, message
):
    """An edit to a directory's content that no single file can store raises, writing nothing."""
    files = {"root.yaml": f"base: &anchor 1\na: {tag} d\n", **files}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    edit(doc)

    # The message names the directory as it resolved, so match it exactly: a
    # pattern for "any path" breaks on a base directory with a quote in it.
    directory = os.path.realpath(tmp_path / "d")
    expected = re.escape(f"directory '{directory}' ({tag}) {message}")
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match=expected):
        yamlrocks.dump_includes_map(doc)
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match=expected):
        yamlrocks.dump_includes(doc)
    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match=expected):
        doc.save()
    assert _read_files(tmp_path, files) == files

    # The root still emits the directive it holds.
    assert reemit.emit_both_ways(doc).decode() == files["root.yaml"]
    assert yamlrocks.dumps(doc).decode() == files["root.yaml"]


@pytest.mark.parametrize("tag", ["!include_dir_list", "!include_dir_merge_list"])
def test_an_item_added_to_a_directory_list_is_refused(tmp_path, tag):
    """An item added to a list of files has no file to go in: write-back raises."""
    files = {"root.yaml": f"a: {tag} d\n", "d/one.yaml": "- 1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"].append(2)

    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match=re.escape(f"({tag})")):
        doc.save()
    assert _read_files(tmp_path, files) == files


UNDONE_ADDITIONS = {
    "appended-and-popped": lambda items: (items.append(9), items.pop()),
    "inserted-first-and-popped": lambda items: (items.insert(0, 9), items.pop(0)),
    "inserted-in-the-middle-and-popped": lambda items: (
        items.insert(2, 9),
        items.pop(2),
    ),
    "appended-twice-and-popped-twice": lambda items: (
        items.append(8),
        items.append(9),
        items.pop(),
        items.pop(),
    ),
    "appended-replaced-and-deleted": lambda items: (
        items.append(9),
        items.__setitem__(-1, 7),
        items.__delitem__(-1),
    ),
}


@pytest.mark.parametrize("tag", ["!include_dir_list", "!include_dir_merge_list"])
@pytest.mark.parametrize("edit", UNDONE_ADDITIONS)
def test_an_item_added_to_a_directory_list_and_taken_out_again(tmp_path, tag, edit):
    """Once the items added to a directory list are gone, it writes back untouched."""
    files = {
        "root.yaml": f"a: {tag} d\n",
        "d/one.yaml": "- 1\n- 2\n",
        "d/two.yaml": "- 3\n",
    }
    _write_files(tmp_path, files)
    untouched = _includes_map(yamlrocks.load(tmp_path / "root.yaml", option=RT_INC))
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    UNDONE_ADDITIONS[edit](doc["a"])

    assert _includes_map(doc) == untouched
    assert doc.save() == []
    assert _read_files(tmp_path, files) == files


@pytest.mark.parametrize("deleted", [1, 2])
def test_a_deletion_next_to_an_undone_addition_is_written_alone(tmp_path, deleted):
    """A real deletion between an item added and taken out again lands as it would alone."""
    files = {
        "root.yaml": "a: !include_dir_merge_list d\n",
        "d/one.yaml": "- 1\n- 2\n",
        "d/two.yaml": "- 3\n",
    }
    _write_files(tmp_path, files)
    alone = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    del alone["a"][deleted]
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"].insert(0, 9)
    del doc["a"][deleted + 1]
    assert doc["a"].pop(0) == 9

    assert doc.to_dict() == alone.to_dict()
    assert _includes_map(doc) == _includes_map(alone)


@pytest.mark.parametrize(
    ("tag", "members"),
    [
        ("!include_dir_merge_list", {"d/one.yaml": "- &x 1\n- *x\n"}),
        ("!include_dir_list", {"d/one.yaml": "1\n", "d/two.yaml": "2\n"}),
    ],
    ids=["merge_list", "list"],
)
@pytest.mark.parametrize(
    "edit",
    [
        lambda items: (items.append(9), items.__setitem__(0, 5), items.pop()),
        lambda items: (items.insert(0, 9), items.__setitem__(1, 5), items.pop(0)),
    ],
    ids=["added-behind", "added-in-front"],
)
def test_an_item_replaced_next_to_an_added_one(tmp_path, tag, members, edit):
    """An item replaced while an added one is there stays in its file, aliases and all."""
    files = {"root.yaml": f"l: {tag} d\n", **members}
    _write_files(tmp_path, files)
    alone = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    alone["l"][0] = 5
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    edit(doc["l"])

    assert doc["l"].unwrap() == alone["l"].unwrap()
    assert _includes_map(doc) == _includes_map(alone)


@pytest.mark.parametrize("tag", ["!include_dir_list", "!include_dir_merge_list"])
def test_an_item_replaced_next_to_an_added_one_stays_in_its_file(tmp_path, tag):
    """A value assigned while an added item is there is written in the member file."""
    files = {
        "root.yaml": f"l: {tag} d\n",
        "d/one.yaml": "- 1\n" if tag.endswith("merge_list") else "1\n",
        "d/two.yaml": "- 2\n" if tag.endswith("merge_list") else "2\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["l"].append(9)
    doc["l"][0] = 5
    doc["l"].pop()

    assert doc.node["l"][0].file == str(tmp_path / "d" / "one.yaml")


def _nested(depth):
    value = 0
    for _ in range(depth):
        value = [value]
    return value


@pytest.mark.parametrize(
    ("tag", "member", "make", "deepest"),
    [
        ("!include_dir_merge_list", "5\n", _nested, 998),
        ("!include_dir_merge_list", "- 5\n", _nested, 998),
        ("!include_dir_merge_list", "5\n", lambda depth: {"k": _nested(depth)}, 998),
        ("!include_dir_list", "5\n", _nested, 999),
    ],
    ids=["merge-list-document", "merge-list-item", "merge-list-mapping", "list"],
)
def test_a_value_in_a_directory_member_nests_no_deeper_than_reads_back(
    tmp_path, tag, member, make, deepest
):
    """The deepest value a member file can hold is saved and reloads; one more is refused."""
    files = {"root.yaml": f"l: {tag} d\n", "d/one.yaml": member}
    _write_files(tmp_path, files)

    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    with pytest.raises(ValueError, match="too deeply nested"):
        doc["l"][0] = make(deepest + 1)
    assert doc.save() == []

    doc["l"][0] = make(deepest)
    doc.save()
    yamlrocks.loads((tmp_path / "d" / "one.yaml").read_bytes())


def test_saving_with_an_added_item_present_stays_refused(tmp_path):
    """A replaced item next to an added one is not written back while that one is there."""
    files = {
        "root.yaml": "l: !include_dir_merge_list d\n",
        "d/one.yaml": "- &x 1\n- *x\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["l"].append(9)
    doc["l"][0] = 5
    assert doc["l"].unwrap() == [5, 5, 9]

    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="none of its files"):
        doc.save()
    assert _read_files(tmp_path, files) == files


def test_a_directory_list_with_a_deletion_left_stays_refused(tmp_path):
    """An `!include_dir_list` that lost a real document still refuses, undone addition or not."""
    files = {"root.yaml": "a: !include_dir_list d\n", "d/one.yaml": "- 1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"].insert(0, 9)
    del doc["a"][1]
    doc["a"].pop(0)

    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="added or removed"):
        doc.save()
    assert _read_files(tmp_path, files) == files


@pytest.mark.parametrize("tag", ["!include_dir_list", "!include_dir_merge_list"])
def test_extending_a_directory_list_with_nothing_changes_nothing(tmp_path, tag):
    """`extend([])` adds no item, so a directory list still writes back."""
    files = {"root.yaml": f"a: {tag} d\n", "d/one.yaml": "- 1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"].extend([])

    assert doc.save() == []
    assert _read_files(tmp_path, files) == files


def test_an_item_added_to_a_list_in_a_directory_member_lands_in_it(tmp_path):
    """A list inside one file of a directory include grows in that file."""
    files = {"root.yaml": "a: !include_dir_list d\n", "d/one.yaml": "-   1\n- 2\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"][0].insert(0, 0)
    doc["a"][0].append(3)

    assert _saved(doc) == ["one.yaml"]
    assert _read_files(tmp_path, files) == {
        **files,
        "d/one.yaml": "- 0\n-   1\n- 2\n- 3\n",
    }


@pytest.mark.parametrize("tag", ["!include_dir_named", "!include_dir_merge_named"])
def test_a_key_inserted_into_a_directory_mapping_is_refused(tmp_path, tag):
    """A key inserted into a mapping of files has no file to go in: write-back raises."""
    files = {"root.yaml": f"a: {tag} d\n", "d/one.yaml": "x: 1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"].insert("n", 9, before=next(iter(doc["a"])))

    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="none of its files"):
        doc.save()
    assert _read_files(tmp_path, files) == files


UNDONE_KEYS = {
    "inserted-first-and-deleted": lambda keys: (
        keys.insert("n", 9, before=next(iter(keys))),
        keys.__delitem__("n"),
    ),
    "inserted-last-and-deleted": lambda keys: (
        keys.insert("n", 9, after=list(keys)[-1]),
        keys.__delitem__("n"),
    ),
    "assigned-and-deleted": lambda keys: (
        keys.__setitem__("n", 9),
        keys.__delitem__("n"),
    ),
    "inserted-replaced-and-deleted": lambda keys: (
        keys.insert("n", 9, before=next(iter(keys))),
        keys.__setitem__("n", 7),
        keys.__delitem__("n"),
    ),
}


@pytest.mark.parametrize("tag", ["!include_dir_named", "!include_dir_merge_named"])
@pytest.mark.parametrize("edit", UNDONE_KEYS)
def test_a_key_added_to_a_directory_mapping_and_taken_out_again(tmp_path, tag, edit):
    """Once the keys added to a directory mapping are gone, it writes back untouched."""
    files = {
        "root.yaml": f"a: {tag} d\n",
        "d/one.yaml": "x: 1\n",
        "d/two.yaml": "y: 2\n",
    }
    _write_files(tmp_path, files)
    untouched = _includes_map(yamlrocks.load(tmp_path / "root.yaml", option=RT_INC))
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    UNDONE_KEYS[edit](doc["a"])

    assert _includes_map(doc) == untouched
    assert doc.save() == []
    assert _read_files(tmp_path, files) == files


@pytest.mark.parametrize(
    ("tag", "edited"),
    [("!include_dir_named", "7\n"), ("!include_dir_merge_named", "y: 7\n")],
    ids=["named", "merge_named"],
)
def test_a_key_edited_behind_an_inserted_one_stays_in_its_file(tmp_path, tag, edited):
    """A key in front shifts no file: an edit behind it lands in its own member."""
    files = {
        "root.yaml": f"a: {tag} d\n",
        "d/one.yaml": "x: 1\n",
        "d/two.yaml": "y: 2\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"].insert("n", 9, before=next(iter(doc["a"])))
    doc["a"][list(doc["a"])[2]] = 7
    del doc["a"]["n"]

    assert _saved(doc) == ["two.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/two.yaml": edited}


@pytest.mark.parametrize(
    ("tag", "member", "edit", "written"),
    [
        (
            "!include_dir_named",
            "x: 1\ny: 2\n",
            lambda doc: doc["a"]["one"].insert("n", 9, before="x"),
            "n: 9\nx: 1\ny: 2\n",
        ),
        (
            "!include_dir_merge_named",
            "x:\n  p: 1\n",
            lambda doc: doc["a"]["x"].insert("n", 9, before="p"),
            "x:\n  n: 9\n  p: 1\n",
        ),
    ],
    ids=["named", "merge_named"],
)
def test_a_key_inserted_into_a_mapping_in_a_directory_member_lands_in_it(
    tmp_path, tag, member, edit, written
):
    """A mapping inside one file of a directory include grows in that file."""
    files = {"root.yaml": f"a: {tag} d\n", "d/one.yaml": member}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    edit(doc)

    assert _saved(doc) == ["one.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/one.yaml": written}


def test_a_repeated_key_deleted_behind_an_inserted_one_leaves_every_file(tmp_path):
    """A key in front shifts no entry: every copy of a deleted key goes from its file."""
    files = {
        "root.yaml": "a: !include_dir_merge_named d\n",
        "d/one.yaml": "k: 1\nx: 1\nk: 2\n",
        "d/two.yaml": "y: 2\nk: 3\nz: 3\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"].insert("n", 9, before="x")
    del doc["a"]["k"]
    del doc["a"]["n"]

    assert _saved(doc) == ["one.yaml", "two.yaml"]
    assert _read_files(tmp_path, files) == {
        **files,
        "d/one.yaml": "x: 1\n",
        "d/two.yaml": "y: 2\nz: 3\n",
    }


@pytest.mark.parametrize("neighbour", [{"before": "a"}, {"after": "a"}])
def test_a_key_inserted_next_to_an_include_stays_in_the_root(tmp_path, neighbour):
    """A key next to an `!include` goes in the file that holds the mapping, not the included one."""
    files = {"root.yaml": "a: !include leaf.yaml\nz: 1\n", "leaf.yaml": "x: 1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc.insert("n", 9, **neighbour)

    assert _saved(doc) == ["root.yaml"]
    expected = "n: 9\na: !include leaf.yaml\nz: 1\n"
    if "after" in neighbour:
        expected = "a: !include leaf.yaml\nn: 9\nz: 1\n"
    assert _read_files(tmp_path, files) == {**files, "root.yaml": expected}


@pytest.mark.parametrize(
    ("tag", "member", "value", "edited"),
    [
        ("!include_dir_named", "x: 1\n", {"q": 1}, "a:\n  q: 1\nb: 1\n"),
        ("!include_dir_list", "x: 1\n", [5], "a:\n- 5\nb: 1\n"),
        ("!include_dir_merge_named", "x: 1\n", {"x": 2}, "a:\n  x: 2\nb: 1\n"),
        ("!include_dir_merge_list", "- 1\n", [1, 2], "a:\n- 1\n- 2\nb: 1\n"),
        ("!include_dir_named", "x: 1\n", "text", "a: text\nb: 1\n"),
    ],
    ids=["named", "list", "merge_named", "merge_list", "named by a scalar"],
)
def test_a_directory_include_replaced_whole_goes_inline(
    tmp_path, tag, member, value, edited
):
    """A directory include replaced as a whole is written inline in its place, leaving its files."""
    files = {"root.yaml": f"a: {tag} d\nb: 1\n", "d/one.yaml": member}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"] = value

    assert doc.to_yaml().decode() == edited
    assert _includes_map(doc) == {}
    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": edited}

    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": value, "b": 1}


def test_a_directory_include_replaced_whole_keeps_its_comment(tmp_path):
    """A value replacing a directory include takes over the comment on its line."""
    files = {"root.yaml": "a: !include_dir_named d  # lights\n", "d/one.yaml": "1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"] = 5

    assert doc.to_yaml().decode() == "a: 5  # lights\n"


def test_a_directory_include_in_an_included_file_replaced_whole_goes_inline(tmp_path):
    """A directory include replaced whole inside an included file goes inline in that file."""
    files = {
        "root.yaml": "a: !include mid.yaml\n",
        "mid.yaml": "b: !include_dir_list d\nc: 1\n",
        "d/one.yaml": "x: 1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["b"] = [7]

    edited = "b:\n- 7\nc: 1\n"
    assert _saved(doc) == ["mid.yaml"]
    assert _read_files(tmp_path, files) == {**files, "mid.yaml": edited}

    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": {"b": [7], "c": 1}}


def test_a_value_behind_an_include_of_a_directory_include_goes_inline(tmp_path):
    """A value behind an !include whose file is a directory include goes inline in the root."""
    files = {
        "root.yaml": "a: !include mid.yaml\n",
        "mid.yaml": "!include_dir_named d\n",
        "d/one.yaml": "1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"] = {"new": 1}

    edited = "a:\n  new: 1\n"
    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": edited}


def test_deleting_a_whole_directory_include_rewrites_only_the_root(tmp_path):
    """Deleting the key that holds a directory include rewrites the root, not the files."""
    files = {"root.yaml": "a: !include_dir_named d\nb: 1\n", "d/one.yaml": "x: 1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    del doc["a"]

    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": "b: 1\n"}


def test_an_include_inside_a_directory_member_writes_the_leaf(tmp_path):
    """An edit behind an !include in a directory member lands in the leaf; the member keeps its line."""
    files = {
        "root.yaml": "a: !include_dir_named d\n",
        "d/one.yaml": "x: !include ../leaf.yaml # leaf\ny: 1\n",
        "leaf.yaml": "v: 1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["one"]["x"]["v"] = 2

    assert _includes_map(doc) == {
        "one.yaml": files["d/one.yaml"],
        "leaf.yaml": "v: 2\n",
    }
    assert _saved(doc) == ["leaf.yaml"]
    assert _read_files(tmp_path, files) == {**files, "leaf.yaml": "v: 2\n"}


@pytest.mark.parametrize(
    ("tag", "edit", "leaf"),
    [
        (
            "!include_dir_named",
            lambda doc: doc["a"]["one"].__setitem__("v", 3),
            "v: 3\nw: 2\n",
        ),
        (
            "!include_dir_list",
            lambda doc: doc["a"][0].__setitem__("v", 3),
            "v: 3\nw: 2\n",
        ),
        ("!include_dir_merge_named", lambda doc: doc["a"].__delitem__("w"), "v: 1\n"),
    ],
    ids=["named", "list", "merge_named"],
)
def test_a_directory_member_whose_root_is_an_include_keeps_it(
    tmp_path, tag, edit, leaf
):
    """A directory member that is only an !include stays that line; the edit lands in the leaf."""
    files = {
        "root.yaml": f"a: {tag} d\n",
        "d/one.yaml": "!include ../leaf.yaml\n",
        "leaf.yaml": "v: 1\nw: 2\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    edit(doc)

    assert _includes_map(doc) == {"one.yaml": files["d/one.yaml"], "leaf.yaml": leaf}
    assert _saved(doc) == ["leaf.yaml"]
    assert _read_files(tmp_path, files) == {**files, "leaf.yaml": leaf}


def test_a_directory_inside_an_included_file_writes_its_member(tmp_path):
    """An edit inside a directory include held by an included file lands in the member."""
    files = {
        "root.yaml": "a: !include mid.yaml\n",
        "mid.yaml": "# mid\nk: !include_dir_list d\n",
        "d/one.yaml": "x: 1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["k"][0]["x"] = 2

    assert _includes_map(doc) == {"mid.yaml": files["mid.yaml"], "one.yaml": "x: 2\n"}
    assert _saved(doc) == ["one.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/one.yaml": "x: 2\n"}


def test_a_directory_behind_an_include_chain_writes_its_member(tmp_path):
    """An edit inside a directory include at the end of a chain lands in the member."""
    files = {
        "root.yaml": "a: !include one.yaml\n",
        "one.yaml": "!include two.yaml\n",
        "two.yaml": "!include_dir_merge_list d\n",
        "d/items.yaml": "- 1\n- 2\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"][1] = 20

    assert _includes_map(doc) == {
        "one.yaml": files["one.yaml"],
        "two.yaml": files["two.yaml"],
        "items.yaml": "- 1\n- 20\n",
    }
    assert _saved(doc) == ["items.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/items.yaml": "- 1\n- 20\n"}


def test_removing_a_merged_key_behind_an_include_chain_rewrites_its_file(tmp_path):
    """Removing a key of a !include_dir_merge_named behind an !include rewrites its file."""
    files = {
        "root.yaml": "a: !include mid.yaml\n",
        "mid.yaml": "!include_dir_merge_named d\n",
        "d/one.yaml": "x: 1\ny: 2\n",
        "d/two.yaml": "z: 3\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    del doc["a"]["x"]

    assert _saved(doc) == ["one.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/one.yaml": "y: 2\n"}


def test_an_unstorable_directory_edit_behind_a_chain_is_refused(tmp_path):
    """A directory edit no file can store is refused behind an include chain too."""
    files = {
        "root.yaml": "a: !include mid.yaml\n",
        "mid.yaml": "!include_dir_named d\n",
        "d/one.yaml": "x: 1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["two"] = {"y": 1}

    with pytest.raises(yamlrocks.YAMLRocksIncludeError, match="has a key that none"):
        doc.save()
    assert _read_files(tmp_path, files) == files


def test_a_recursive_directory_writes_a_nested_member(tmp_path):
    """With OPT_INCLUDE_DIR_RECURSIVE an edit lands in the file of a subdirectory."""
    files = {
        "root.yaml": "a: !include_dir_named d\n",
        "d/one.yaml": "x: 1\n",
        "d/sub/two.yaml": "y: 1\n",
    }
    _write_files(tmp_path, files)
    option = RT_INC | yamlrocks.OPT_INCLUDE_DIR_RECURSIVE
    doc = yamlrocks.load(tmp_path / "root.yaml", option=option)
    doc["a"]["two"]["y"] = 2

    assert _saved(doc) == ["two.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/sub/two.yaml": "y: 2\n"}


@pytest.mark.parametrize(
    "root",
    [
        "a: !include_dir_named d\nb: !include_dir_list d\n",
        "a: !include_dir_named d\nb: [!include d/one.yaml]\n",
    ],
    ids=["two directories", "directory and include"],
)
def test_a_file_reached_twice_refuses_two_different_edits(tmp_path, root):
    """A directory member reached twice and edited differently is refused, writing nothing."""
    files = {"root.yaml": root, "d/one.yaml": "x: 1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["one"]["x"] = 2
    doc["b"][0]["x"] = 3

    with pytest.raises(
        yamlrocks.YAMLRocksIncludeError, match=r"one\.yaml.*more than once"
    ):
        yamlrocks.dump_includes_map(doc)
    with pytest.raises(
        yamlrocks.YAMLRocksIncludeError, match=r"one\.yaml.*more than once"
    ):
        doc.save()
    assert _read_files(tmp_path, files) == files


def test_a_file_reached_twice_writes_one_agreeing_edit(tmp_path):
    """A directory member reached twice with the same edit is written once."""
    files = {
        "root.yaml": "a: !include_dir_named d\nb: !include_dir_list d\n",
        "d/one.yaml": "x: 1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["one"]["x"] = 2
    doc["b"][0]["x"] = 2

    assert _saved(doc) == ["one.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/one.yaml": "x: 2\n"}


# The later documents of a file that is read only for its first one (`!include`
# and the named directory forms). The last one includes a file that does not
# exist: it is never resolved, so it cannot fail the load.
LATER_DOCUMENTS = (
    "# head\nx: 1 # one\n---\n# second\ny: 2 # two\n"
    "...\n%YAML 1.2\n---\nz: !include missing.yaml\n"
)


@pytest.mark.parametrize(
    ("root", "file", "path"),
    [
        ("a: !include f.yaml\n", "f.yaml", ("a",)),
        ("a: !include_dir_named d\n", "d/f.yaml", ("a", "f")),
        ("a: !include_dir_merge_named d\n", "d/f.yaml", ("a",)),
    ],
    ids=["include", "named", "merge_named"],
)
def test_an_edit_keeps_the_later_documents_of_its_file(tmp_path, root, file, path):
    """An edit to a file read for its first document keeps the documents after it."""
    files = {"root.yaml": root, file: LATER_DOCUMENTS}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert _at(doc.to_dict(), path) == {"x": 1}
    assert _includes_map(doc) == {"f.yaml": LATER_DOCUMENTS}

    _at(doc, path)["x"] = 5
    edited = LATER_DOCUMENTS.replace("x: 1", "x: 5")
    assert _saved(doc) == ["f.yaml"]
    assert _read_files(tmp_path, files) == {**files, file: edited}


@pytest.mark.parametrize(
    ("member", "index", "expected"),
    [
        ("---\n# keep\n---\nsolo\n---\n", 0, "---\n# keep\n---\n"),
        ("- 1\n---\n# keep\n---\nsolo\n---\n- 3\n", 1, "- 1\n---\n# keep\n---\n- 3\n"),
    ],
    ids=["only document", "between documents"],
)
def test_removing_a_document_keeps_the_empty_documents_around_it(
    tmp_path, member, index, expected
):
    """Removing a !include_dir_merge_list document keeps the empty documents next to it."""
    files = {"root.yaml": "a: !include_dir_merge_list d\n", "d/one.yaml": member}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    del doc["a"][index]
    remaining = doc.to_dict()

    assert _saved(doc) == ["one.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/one.yaml": expected}
    assert yamlrocks.load(tmp_path / "root.yaml", option=RT_INC).to_dict() == remaining


@pytest.mark.parametrize(
    "between",
    [
        {"d/f.yaml": "!include_dir_merge_named ../e\n"},
        {"d/f.yaml": "!include ../x.yaml\n", "x.yaml": "!include_dir_merge_named e\n"},
    ],
    ids=["directory", "include of a directory"],
)
def test_removing_a_key_reaches_a_directory_behind_a_merged_member(tmp_path, between):
    """Removing a key held by a directory behind a merged member rewrites its file."""
    files = {
        "root.yaml": "a: !include_dir_merge_named d\n",
        **between,
        "e/g.yaml": "k: 1\nm: 2\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    del doc["a"]["k"]

    assert _saved(doc) == ["g.yaml"]
    assert _read_files(tmp_path, files) == {**files, "e/g.yaml": "m: 2\n"}


@pytest.mark.parametrize("value", [[1, 2], []], ids=["sequence", "empty sequence"])
def test_a_merged_document_replaced_by_a_sequence_stays_one_item(tmp_path, value):
    """A !include_dir_merge_list document replaced by a sequence reloads as one item."""
    files = {
        "root.yaml": "a: !include_dir_merge_list d\n",
        "d/1.yaml": "- 0\n",
        "d/2.yaml": "solo\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"][1] = value
    assert doc.to_dict() == {"a": [0, value]}

    assert _saved(doc) == ["2.yaml"]
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": [0, value]}


@pytest.mark.parametrize(
    ("value", "written"),
    [([1, 2], "-\n  - 1\n  - 2\n"), ([], "- []\n")],
    ids=["sequence", "empty sequence"],
)
def test_a_merged_document_replaced_by_a_sequence_keeps_its_comments(
    tmp_path, value, written
):
    """A merged document replaced by a sequence keeps the comments around it."""
    files = {
        "root.yaml": "a: !include_dir_merge_list d\n",
        "d/one.yaml": "# head\nsolo\n# keep\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"][0] = value

    assert _saved(doc) == ["one.yaml"]
    edited = f"# head\n{written}# keep\n"
    assert _read_files(tmp_path, files) == {**files, "d/one.yaml": edited}

    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": [value]}


def test_a_replaced_directory_document_root_keeps_its_document_header(tmp_path):
    """A directory include replaced as a document root goes inline under its %TAG and ---."""
    root = "%TAG !e! !\n---\n!e!include_dir_named d\n"
    _write_files(tmp_path, {"root.yaml": root, "d/one.yaml": "x: 1\n"})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc.node.value = {"q": 1}

    assert doc.to_yaml().decode() == "%TAG !e! !\n---\nq: 1\n"


def test_a_replaced_directory_document_keeps_its_header_in_a_stream(tmp_path):
    """A directory include replaced as a document of a stream goes inline under its header."""
    root = "k: 0\n...\n%TAG !e! !\n---\n!e!include_dir_list d\n"
    _write_files(tmp_path, {"root.yaml": root, "d/one.yaml": "x: 1\n"})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc[1] = [5]

    assert doc.to_yaml().decode() == "k: 0\n...\n%TAG !e! !\n---\n- 5\n"


def test_a_replaced_nested_directory_directive_gains_no_header(tmp_path):
    """A nested directory include replaced inline adds no header to the document."""
    root = "k: !include_dir_named d\n"
    _write_files(tmp_path, {"root.yaml": root, "d/one.yaml": "x: 1\n"})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["k"] = {"q": 1}

    assert doc.to_yaml().decode() == "k:\n  q: 1\n"


@pytest.mark.parametrize(
    "target",
    [
        # Every name here is a valid file name on Windows too, which rules
        # out `:` and `*`.
        '"x #1.yaml"',
        "'- dash.yaml'",
        '"@at.yaml"',
        "'&amp.yaml'",
        "'!bang.yaml'",
        "plain.yaml",
    ],
)
def test_a_rewritten_directive_keeps_how_its_target_is_written(tmp_path, target):
    """A directive written back keeps its target's quotes, or its plain spelling."""
    name = yamlrocks.loads(f"k: {target}\n".encode())["k"]
    root = f"a: !include {target}\nb: 1\n"
    _write_files(tmp_path, {"root.yaml": root, name: "v: 1\n"})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["b"] = 2

    assert reemit.emit_both_ways(doc).decode() == root.replace("b: 1", "b: 2")
    assert _saved(doc) == ["root.yaml"]
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": {"v": 1}, "b": 2}


def test_secret_env_var_and_directory_targets_keep_their_quotes(tmp_path, monkeypatch):
    """!secret, !env_var and !include_dir_* keep a quoted target when written back."""
    monkeypatch.delenv("YAMLROCKS_UNSET", raising=False)
    root = (
        "a: !secret 'p: w'\n"
        'b: !env_var "YAMLROCKS_UNSET x #y"\n'
        "c: !include_dir_named 'd #1'\n"
        "z: 1\n"
    )
    files = {
        "root.yaml": root,
        "secrets.yaml": "'p: w': s\n",
        "d #1/one.yaml": "x: 1\n",
    }
    _write_files(tmp_path, files)
    option = RT_INC | yamlrocks.OPT_SECRETS | yamlrocks.OPT_ENV_VAR
    doc = yamlrocks.load(tmp_path / "root.yaml", option=option)
    doc["z"] = 2

    assert reemit.emit_both_ways(doc).decode() == root.replace("z: 1", "z: 2")
    assert _saved(doc) == ["root.yaml"]
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=option)
    assert reloaded.to_dict() == {"a": "s", "b": "x #y", "c": {"one": {"x": 1}}, "z": 2}


def test_a_directory_member_keeps_its_quoted_directive(tmp_path):
    """A member rewritten for an edit keeps the quotes of its own directive's target."""
    files = {
        "root.yaml": "a: !include_dir_list d\n",
        "d/m.yaml": '!include "../leaf #1.yaml"\n---\ny: 1\n',
        "leaf #1.yaml": "v: 1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"][1]["y"] = 2

    edited = '!include "../leaf #1.yaml"\n---\ny: 2\n'
    assert _saved(doc) == ["m.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/m.yaml": edited}
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": [{"v": 1}, {"y": 2}]}


@pytest.mark.parametrize(
    ("root", "file", "path", "before", "after"),
    [
        (
            "a: !include e.yaml\n",
            "e.yaml",
            ("a",),
            "# keep\n",
            "# keep\nk: 1\n",
        ),
        (
            "a: !include_dir_named d\n",
            "d/e.yaml",
            ("a", "e"),
            "%YAML 1.2\n---\n# keep\n---\n",
            "%YAML 1.2\n---\n# keep\n---\nk: 1\n",
        ),
    ],
    ids=["include", "named"],
)
def test_a_file_without_a_root_keeps_its_text_when_it_gets_content(
    tmp_path, root, file, path, before, after
):
    """A file with no document root keeps its comments and headers when content goes in."""
    files = {"root.yaml": root, file: before}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    _at(doc, path)["k"] = 1

    assert _saved(doc) == ["e.yaml"]
    assert _read_files(tmp_path, files) == {**files, file: after}
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert _at(reloaded.to_dict(), path) == {"k": 1}


FLOW_DIRECTIVES = {
    "mapping value": (
        "a: {x: !include leaf.yaml, y: 1}\n",
        ("a", "y"),
        "a: {x: !include leaf.yaml, y: 2}\n",
        {"a": {"x": {"k": 1}, "y": 2}},
    ),
    "sequence item": (
        "a: [!include leaf.yaml, 1]\n",
        ("a", 1),
        "a: [!include leaf.yaml, 2]\n",
        {"a": [{"k": 1}, 2]},
    ),
    "nested in a block sequence": (
        "- [1, !include leaf.yaml]\n",
        (0, 0),
        "- [2, !include leaf.yaml]\n",
        [[2, {"k": 1}]],
    ),
    "beside a commented entry": (
        "a: {\n    # above\n    x: !include leaf.yaml,\n    y: 1 # note\n  }\n",
        ("a", "y"),
        "a: {\n    # above\n    x: !include leaf.yaml,\n    y: 2 # note\n  }\n",
        {"a": {"x": {"k": 1}, "y": 2}},
    ),
    "beside a commented item": (
        "a: [\n    !include leaf.yaml,\n    1 # note\n  ]\n",
        ("a", 1),
        "a: [\n    !include leaf.yaml,\n    2 # note\n  ]\n",
        {"a": [{"k": 1}, 2]},
    ),
}


@pytest.mark.parametrize("shape", FLOW_DIRECTIVES)
def test_a_directive_in_a_flow_collection_survives_an_edit(tmp_path, shape):
    """An include in a flow collection stays a directive when its file is rewritten."""
    root, path, edited, data = FLOW_DIRECTIVES[shape]
    files = {"root.yaml": root, "leaf.yaml": "k: 1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    _at(doc, path[:-1])[path[-1]] = 2

    assert reemit.emit_both_ways(doc).decode() == edited
    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": edited}
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == data


def test_a_directive_in_a_flow_collection_keeps_no_comment_of_its_file(tmp_path):
    """The included file's comments stay in that file, not around the flow directive."""
    files = {
        "root.yaml": "a: [!include leaf.yaml, 1]\n",
        "leaf.yaml": "# head\nv # inline\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"][1] = 2

    edited = "a: [!include leaf.yaml, 2]\n"
    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": edited}
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": ["v", 2]}


@pytest.mark.parametrize(
    ("root", "edit", "edited"),
    [
        ("a: !include leaf.yaml\nb: 1\n", ("b", 2), "a: !include leaf.yaml\nb: 2\n"),
        ("- !include leaf.yaml\n- 1\n", (1, 2), "- !include leaf.yaml\n- 2\n"),
    ],
    ids=["mapping value", "sequence item"],
)
def test_a_block_directive_keeps_no_comment_of_its_file(tmp_path, root, edit, edited):
    """The included file's comments stay in that file, not around a block directive."""
    files = {"root.yaml": root, "leaf.yaml": "\n# head\nv # inline\n# foot\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    key, value = edit
    doc[key] = value

    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": edited}


def test_a_root_directive_keeps_no_comment_of_its_file(tmp_path):
    """A root that is a directive leaves the included file's comments in that file."""
    files = {
        "root.yaml": "!include leaf.yaml\n",
        "leaf.yaml": "# head\nk: 1 # inline\n# foot\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["k"] = 2

    assert reemit.emit_both_ways(doc).decode() == "!include leaf.yaml\n"
    doc.save()
    edited = "# head\nk: 2 # inline\n# foot\n"
    assert _read_files(tmp_path, files) == {**files, "leaf.yaml": edited}


# Every file a directive below can read. Each holds comments of its own, which
# must stay in it and never show up around the directive that reads it.
COMMENTED_TARGETS = {
    "leaf.yaml": "# head\nv # inline\n# foot\n",
    "d/one.yaml": "# head\nx: 1 # inline\n",
    "l/one.yaml": "# head\n- 1 # inline\n",
    "secrets.yaml": "# head\npw: s # inline\n",
}
DIRECTIVE_COMMENT_OPTION = RT_INC | yamlrocks.OPT_SECRETS | yamlrocks.OPT_ENV_VAR

# A root with a commented directive, ending in a `1` the test edits to `2`,
# and the path to that `1`.
COMMENTED_DIRECTIVES = {
    "mapping value": ("a: !include leaf.yaml  # note\nb: 1\n", ("b",)),
    "sequence item": ("- !include leaf.yaml  # note\n- 1\n", (1,)),
    "head comment above the key": (
        "# above\na: !include leaf.yaml  # note\nb: 1\n",
        ("b",),
    ),
    "blank line and head above the item": (
        "- 0\n\n# above\n- !include leaf.yaml  # note\n- 1\n",
        (2,),
    ),
    "nested mapping value": (
        "top:\n  a: !include leaf.yaml  # note\n  b: 1\n",
        ("top", "b"),
    ),
    "include_dir_named": ("a: !include_dir_named d  # note\nb: 1\n", ("b",)),
    "include_dir_merge_named": (
        "a: !include_dir_merge_named d  # note\nb: 1\n",
        ("b",),
    ),
    "include_dir_list": ("a: !include_dir_list l  # note\nb: 1\n", ("b",)),
    "include_dir_merge_list": ("a: !include_dir_merge_list l  # note\nb: 1\n", ("b",)),
    "secret": ("a: !secret pw  # note\nb: 1\n", ("b",)),
    "env_var": ("a: !env_var YAMLROCKS_DIRECTIVE_COMMENT  # note\nb: 1\n", ("b",)),
    "comment on the key line": (
        "a: # note\n  # below\n  !include leaf.yaml\nb: 1\n",
        ("b",),
    ),
    "comment on the dash line": (
        "# above\n- # note\n  # below\n  !include leaf.yaml\n- 1\n",
        (1,),
    ),
    "comment below a bare dash": (
        "# above\n-\n  # below\n  !include leaf.yaml\n- 1\n",
        (1,),
    ),
    "comment below a bare dash and one behind": (
        "-\n  # below\n  !include leaf.yaml  # note\n- 1\n",
        (1,),
    ),
    "secret below a bare dash": ("-\n  # below\n  !secret pw  # note\n- 1\n", (1,)),
    "comment below a bare key": ("a:\n  # below\n  !include leaf.yaml\nb: 1\n", ("b",)),
    "comment below a bare key and one behind": (
        "a:\n  # below\n  # more\n  !include leaf.yaml  # note\nb: 1\n",
        ("b",),
    ),
    "blank line and comment below a bare key": (
        "a:\n\n  # below\n  !include leaf.yaml\nb: 1\n",
        ("b",),
    ),
    "anchored directive below a comment": (
        "a:\n  # below\n  &x !include leaf.yaml\nb: 1\n",
        ("b",),
    ),
    "nested below a bare key": (
        "top:\n  a:\n    # below\n    !include_dir_named d\n  b: 1\n",
        ("top", "b"),
    ),
    "secret below a bare key": ("a:\n  # below\n  !secret pw  # note\nb: 1\n", ("b",)),
    "env_var below a bare key": (
        "a:\n  # below\n  !env_var YAMLROCKS_DIRECTIVE_COMMENT\nb: 1\n",
        ("b",),
    ),
    "directly below a bare key": ("a:\n  !include leaf.yaml\nb: 1\n", ("b",)),
    "directly below a bare key with a comment behind": (
        "a:\n\n  &x !include leaf.yaml  # note\nb: 1\n",
        ("b",),
    ),
    "directly below a bare dash": ("-\n  !include leaf.yaml\n- 1\n", (1,)),
    "directly below a nested bare dash": (
        "- -\n    !include_dir_named d  # note\n- 1\n",
        (1,),
    ),
    "secret directly below a bare key": ("a:\n  !secret pw  # note\nb: 1\n", ("b",)),
    "blank lines around the comments above the key": (
        "# above\n\n# more\n\na: !include leaf.yaml  # note\nb: 1\n",
        ("b",),
    ),
    "blank lines around the comments above the item": (
        "- 0\n\n# above\n\n# more\n\n- !include leaf.yaml\n- 1\n",
        (2,),
    ),
    "blank lines around the comments below a bare key": (
        "a:\n  # below\n\n  # more\n\n  !include leaf.yaml\nb: 1\n",
        ("b",),
    ),
    "blank lines around the comments below a commented key": (
        "a: # note\n  # below\n\n  # more\n\n  &x !secret pw\nb: 1\n",
        ("b",),
    ),
    "blank lines around the comments at a bare dash": (
        "- 0\n# above\n\n-\n  # below\n\n  !include leaf.yaml\n- 1\n",
        (2,),
    ),
}


@pytest.mark.parametrize("shape", COMMENTED_DIRECTIVES)
def test_a_directive_keeps_its_own_comment_on_an_edit(tmp_path, monkeypatch, shape):
    """A directive's own comment stays with it when its file is rewritten after an edit."""
    monkeypatch.setenv("YAMLROCKS_DIRECTIVE_COMMENT", "value")
    root, path = COMMENTED_DIRECTIVES[shape]
    files = {"root.yaml": root, **COMMENTED_TARGETS}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=DIRECTIVE_COMMENT_OPTION)

    assert reemit.emit_from_tree(doc).decode() == root
    rendered = reemit.emit_includes_from_tree(doc)
    for written, data in rendered.items():
        name = os.path.relpath(written, tmp_path).replace(os.sep, "/")
        assert data.decode() == files[name]

    _at(doc, path[:-1])[path[-1]] = 2
    edited = root.removesuffix("1\n") + "2\n"
    assert reemit.emit_both_ways(doc).decode() == edited
    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": edited}


@pytest.mark.parametrize(
    ("root", "value", "expected"),
    [
        ("a:\n  !include leaf.yaml\nb: 1\n", 7, b"a:\n  7\nb: 1\n"),
        ("a:\n  &x !include leaf.yaml\nb: 1\n", 7, b"a:\n  &x 7\nb: 1\n"),
        ("a:\n  !include leaf.yaml\nb: 1\n", {"n": 1}, b"a:\n  n: 1\nb: 1\n"),
        ("a: !include\n  leaf.yaml\nb: 1\n", 7, b"a: 7\nb: 1\n"),
        (
            "a:\n  # c\n\n  !include leaf.yaml\nb: 1\n",
            7,
            b"a:\n  # c\n\n  7\nb: 1\n",
        ),
        (
            "a:\n  # c\n\n  !include leaf.yaml\nb: 1\n",
            {"n": 1},
            b"a:\n  # c\n\n  n: 1\nb: 1\n",
        ),
    ],
    ids=[
        "scalar",
        "anchored",
        "mapping",
        "tag on the line of the key",
        "scalar below a comment and a blank line",
        "mapping below a comment and a blank line",
    ],
)
def test_a_value_for_a_directive_takes_its_line(tmp_path, root, value, expected):
    """A value that replaces a directive starts on the line that one was written on."""
    _write_files(tmp_path, {"root.yaml": root, **COMMENTED_TARGETS})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=DIRECTIVE_COMMENT_OPTION)
    doc["a"] = value

    assert reemit.emit_both_ways(doc) == expected


def test_a_root_directive_keeps_its_own_comment(tmp_path):
    """A root that is a directive keeps its comments, and the included file keeps its own."""
    root = "# above\n!include leaf.yaml  # note\n"
    files = {"root.yaml": root, "leaf.yaml": "# head\nk: 1 # inline\n# foot\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    assert reemit.emit_from_tree(doc).decode() == root

    doc["k"] = 2
    assert reemit.emit_both_ways(doc).decode() == root
    doc.save()
    edited = "# head\nk: 2 # inline\n# foot\n"
    assert _read_files(tmp_path, files) == {**files, "leaf.yaml": edited}


def test_a_directive_as_the_root_of_an_included_file_keeps_its_comment(tmp_path):
    """An included file whose root is a commented directive renders with that comment."""
    files = {
        "root.yaml": "a: !include mid.yaml  # outer\n",
        "mid.yaml": "# above\n!include leaf.yaml  # inner\n",
        "leaf.yaml": "# head\nk: 1 # inline\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    rendered = reemit.emit_includes_from_tree(doc)
    assert {
        os.path.basename(path): data.decode() for path, data in rendered.items()
    } == {
        "mid.yaml": files["mid.yaml"],
        "leaf.yaml": files["leaf.yaml"],
    }


def test_a_directive_in_a_directory_member_keeps_its_comment(tmp_path):
    """A commented directive in a file a directory include read keeps its comment."""
    files = {
        "root.yaml": "a: !include_dir_named d\n",
        "d/m.yaml": "x: !include ../leaf.yaml  # note\ny: 1\n",
        "leaf.yaml": "# head\nk: 1 # inline\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["m"]["y"] = 2

    edited = "x: !include ../leaf.yaml  # note\ny: 2\n"
    assert _saved(doc) == ["m.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/m.yaml": edited}


def test_a_flow_directive_keeps_its_comment(tmp_path):
    """A comment after a flow collection holding a directive survives an edit elsewhere."""
    files = {
        "root.yaml": "a: {x: !include leaf.yaml, y: 1}  # note\nb: 1\n",
        "leaf.yaml": COMMENTED_TARGETS["leaf.yaml"],
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["b"] = 2

    edited = reemit.emit_from_tree(doc).decode()
    assert "# note" in edited
    assert "# head" not in edited
    assert "# inline" not in edited
    assert _saved(doc) == ["root.yaml"]
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": {"x": "v", "y": 1}, "b": 2}


@pytest.mark.parametrize(
    ("root", "key", "edited"),
    [
        ("a: !include leaf.yaml  # note\nb: 1\n", "a", "a: 5  # note\nb: 1\n"),
        ("- !include leaf.yaml  # note\n- 1\n", 0, "- 5  # note\n- 1\n"),
        ("a: !secret pw  # note\nb: 1\n", "a", "a: 5  # note\nb: 1\n"),
        (
            "a: # note\n  # below\n  !include leaf.yaml\nb: 1\n",
            "a",
            "a: # note\n  # below\n  5\nb: 1\n",
        ),
        (
            "- # note\n  # below\n  !include leaf.yaml\n- 1\n",
            0,
            "- # note\n  # below\n  5\n- 1\n",
        ),
    ],
    ids=[
        "mapping value",
        "sequence item",
        "secret",
        "comment on the key line",
        "comment on the dash line",
    ],
)
def test_a_replaced_directive_leaves_its_comment_not_its_files(
    tmp_path, root, key, edited
):
    """A value replacing a directive takes the directive's comment, not its file's comments."""
    files = {"root.yaml": root, **COMMENTED_TARGETS}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=DIRECTIVE_COMMENT_OPTION)
    doc[key] = 5

    assert doc.to_yaml().decode() == edited
    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": edited}


# A root holding one commented directive of each kind, the path to it, and
# the tag written on it. Each target file has comments and a tag of its own,
# which the directive's node must not report.
OWN_DIRECTIVES = {
    "include": ("# above\na: !include t.yaml  # note\n", ("a",), "!include"),
    "include as an item": (
        "- 0\n# above\n- !include t.yaml  # note\n",
        (1,),
        "!include",
    ),
    "include as the root": ("# above\n!include t.yaml  # note\n", (), "!include"),
    "include_dir_named": (
        "a: !include_dir_named d  # note\n",
        ("a",),
        "!include_dir_named",
    ),
    "include_dir_list": (
        "a: !include_dir_list d  # note\n",
        ("a",),
        "!include_dir_list",
    ),
    "include_dir_merge_named": (
        "a: !include_dir_merge_named d  # note\n",
        ("a",),
        "!include_dir_merge_named",
    ),
    "include_dir_merge_list": (
        "a: !include_dir_merge_list l  # note\n",
        ("a",),
        "!include_dir_merge_list",
    ),
    "secret": ("a: !secret pw  # note\n", ("a",), "!secret"),
    "env_var": (
        "a: !env_var YAMLROCKS_DIRECTIVE_COMMENT  # note\n",
        ("a",),
        "!env_var",
    ),
}


def _tree_at(doc, path):
    tree = doc.to_tree()
    for step in path:
        if isinstance(step, str):
            tree = next(value for key, value in tree.value if key.value == step)
        else:
            tree = tree.value[step]
    return tree


OWN_DIRECTIVE_TARGETS = {
    "t.yaml": "# head\n!t v # inner\n",
    "d/one.yaml": "# head\n!t {x: 1} # inner\n",
    "l/one.yaml": "# head\n!t [1] # inner\n",
    "secrets.yaml": "pw: !t s # inner\n",
}


@pytest.mark.parametrize("shape", OWN_DIRECTIVES)
def test_a_directive_reports_its_own_comment_and_tag(tmp_path, monkeypatch, shape):
    """A directive's node reads the comment and tag on its own line, not those of what it read."""
    monkeypatch.setenv("YAMLROCKS_DIRECTIVE_COMMENT", "value")
    root, path, tag = OWN_DIRECTIVES[shape]
    _write_files(tmp_path, {"root.yaml": root, **OWN_DIRECTIVE_TARGETS})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=DIRECTIVE_COMMENT_OPTION)

    node = _at(doc.node, path)
    assert node.comment == "note"
    assert node.tag == tag

    # The bulk snapshot reports what the cursor does.
    tree = _tree_at(doc, path)
    assert tree.comment == "note"
    assert tree.tag == tag


@pytest.mark.parametrize("shape", ["include as an item", "include as the root"])
def test_a_directive_reports_its_own_comment_before(tmp_path, shape):
    """A directive's node reads the comment above its own line, not its file's head comment."""
    root, path, _ = OWN_DIRECTIVES[shape]
    _write_files(tmp_path, {"root.yaml": root, **OWN_DIRECTIVE_TARGETS})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    assert _at(doc.node, path).comment_before == "above"
    assert _tree_at(doc, path).comment_before == "above"


@pytest.mark.parametrize(
    ("root", "path", "edited"),
    [
        ("a: !include t.yaml\nb: 1\n", ("a",), "a: !include t.yaml # set\nb: 1\n"),
        ("- !include t.yaml\n- 1\n", (0,), "- !include t.yaml # set\n- 1\n"),
        ("!include t.yaml\n", (), "!include t.yaml # set\n"),
        ("a: !include t.yaml  # was\n", ("a",), "a: !include t.yaml # set\n"),
        (
            "a: !include_dir_named d\n",
            ("a",),
            "a: !include_dir_named d # set\n",
        ),
        ("a: !include_dir_list d\n", ("a",), "a: !include_dir_list d # set\n"),
        (
            "a: !include_dir_merge_named d\n",
            ("a",),
            "a: !include_dir_merge_named d # set\n",
        ),
        (
            "a: !include_dir_merge_list l\n",
            ("a",),
            "a: !include_dir_merge_list l # set\n",
        ),
        ("a: !secret pw\n", ("a",), "a: !secret pw # set\n"),
        (
            "a: !env_var YAMLROCKS_DIRECTIVE_COMMENT\n",
            ("a",),
            "a: !env_var YAMLROCKS_DIRECTIVE_COMMENT # set\n",
        ),
    ],
    ids=[
        "mapping value",
        "sequence item",
        "document root",
        "replacing a comment",
        "include_dir_named",
        "include_dir_list",
        "include_dir_merge_named",
        "include_dir_merge_list",
        "secret",
        "env_var",
    ],
)
def test_a_comment_set_on_a_directive_is_written_on_its_line(
    tmp_path, monkeypatch, root, path, edited
):
    """A comment set on a directive's node is written on the directive's line, not in its file."""
    monkeypatch.setenv("YAMLROCKS_DIRECTIVE_COMMENT", "value")
    files = {"root.yaml": root, **OWN_DIRECTIVE_TARGETS}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=DIRECTIVE_COMMENT_OPTION)
    data = doc.to_dict()
    _at(doc.node, path).comment = "set"

    assert _at(doc.node, path).comment == "set"
    assert doc.to_yaml().decode() == edited
    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": edited}

    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=DIRECTIVE_COMMENT_OPTION)
    assert reloaded.to_dict() == data
    assert _at(reloaded.node, path).comment == "set"


def test_a_comment_set_on_a_flow_directive_is_written_on_its_line(tmp_path):
    """A comment set on a directive inside a flow mapping lands in the root, not in its file."""
    files = {"root.yaml": "a: {x: !include t.yaml}\n", **OWN_DIRECTIVE_TARGETS}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc.node["a"]["x"].comment = "set"

    assert "!include t.yaml # set" in doc.to_yaml().decode()
    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files)["t.yaml"] == files["t.yaml"]

    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": {"x": "v"}}
    assert reloaded.node["a"]["x"].comment == "set"


def test_a_comment_set_on_a_directive_in_an_included_file_lands_there(tmp_path):
    """A comment set on a directive inside an included file is written in that file only."""
    files = {
        "root.yaml": "a: !include mid.yaml\n",
        "mid.yaml": "b: !include t.yaml\n",
        **OWN_DIRECTIVE_TARGETS,
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc.node["a"]["b"].comment = "set"

    assert _includes_map(doc)["mid.yaml"] == "b: !include t.yaml # set\n"
    assert _includes_map(doc)["t.yaml"] == files["t.yaml"]


@pytest.mark.parametrize(
    ("attribute", "written"),
    [
        ("comment", "q: 1\nb: !include t.yaml # set\n"),
        ("comment_before", "q: 1\n# set\nb: !include t.yaml\n"),
        ("anchor", "q: 1\nb: &set !include t.yaml\n"),
    ],
)
def test_editing_a_directive_in_an_included_file_leaves_the_root_alone(
    tmp_path, attribute, written
):
    """An edit to a directive inside an included file saves that file, never the root."""
    files = {
        "root.yaml": "a: !include mid.yaml\nz:   1\n",
        "mid.yaml": "q: 1\nb: !include t.yaml\n",
        **OWN_DIRECTIVE_TARGETS,
    }
    _write_files(tmp_path, files)
    # Loaded from text, the root has no path: a save that wanted to write it
    # would raise.
    doc = yamlrocks.loads(files["root.yaml"], option=RT_INC, include_dir=str(tmp_path))
    setattr(doc.node["a"]["b"], attribute, "set")

    written_paths = doc.save()

    assert [os.path.basename(path) for path in written_paths] == ["mid.yaml"]
    assert _read_files(tmp_path, files) == {**files, "mid.yaml": written}


@pytest.mark.parametrize(
    ("root", "path", "edited"),
    [
        ("z: 1\na: !include t.yaml\n", ("a",), "z: 1\n# set\na: !include t.yaml\n"),
        ("a: !include t.yaml\n", ("a",), "# set\na: !include t.yaml\n"),
        ("- 1\n- !include t.yaml\n", (1,), "- 1\n# set\n- !include t.yaml\n"),
        ("!include t.yaml\n", (), "# set\n!include t.yaml\n"),
        (
            "z: 1\na: !include_dir_named d\n",
            ("a",),
            "z: 1\n# set\na: !include_dir_named d\n",
        ),
    ],
    ids=[
        "mapping value",
        "first mapping value",
        "sequence item",
        "document root",
        "include_dir_named",
    ],
)
def test_a_comment_set_above_a_directive_is_written_above_its_line(
    tmp_path, root, path, edited
):
    """A comment_before set on a directive's node is written above its line, not in its file."""
    files = {"root.yaml": root, **OWN_DIRECTIVE_TARGETS}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    _at(doc.node, path).comment_before = "set"

    assert _at(doc.node, path).comment_before == "set"
    assert doc.to_yaml().decode() == edited
    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": edited}


def test_a_comment_before_the_first_key_of_an_included_mapping_stays_in_its_file(
    tmp_path,
):
    """comment_before on the first key of an included item reads and writes that file's head."""
    files = {"root.yaml": "- !include m.yaml\n", "m.yaml": "# top\nk: 1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    assert doc.node[0].comment_before is None
    assert doc.node[0]["k"].comment_before == "top"

    doc.node[0]["k"].comment_before = "set"
    assert _saved(doc) == ["m.yaml"]
    assert _read_files(tmp_path, files) == {**files, "m.yaml": "# set\nk: 1\n"}


def test_a_root_directive_reports_and_sets_its_own_comment_after(tmp_path):
    """comment_after on a root directive is the foot of the including file, not its file's."""
    root = "# r\n!include m.yaml # c\n# rootfoot\n"
    files = {"root.yaml": root, "m.yaml": "k: 1\n# mfoot\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    assert doc.node.comment_after == "rootfoot"
    assert doc.to_tree().comment_after == "rootfoot"

    doc.node.comment_after = "set"
    edited = "# r\n!include m.yaml # c\n# set\n"
    assert doc.to_yaml().decode() == edited
    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": edited}


@pytest.mark.parametrize(
    ("root", "path"),
    [
        ("a: !include m.yaml\nb: 1\n", ("a",)),
        ("- !include m.yaml\n- 1\n", (0,)),
        ("a: !include_dir_merge_named d\nb: 1\n", ("a",)),
    ],
    ids=["mapping value", "sequence item", "include_dir_merge_named"],
)
def test_a_nested_directive_has_no_comment_after_of_its_files(tmp_path, root, path):
    """A directive below the root reads no foot comment, and refuses one, leaving its file."""
    files = {
        "root.yaml": root,
        "m.yaml": "k: 1\n# mfoot\n",
        "d/one.yaml": "k: 1\n# mfoot\n",
    }
    _check_no_comment_after(tmp_path, files, path)


@pytest.mark.parametrize(
    ("tag", "member", "path", "edited"),
    [
        (
            "!include_dir_list",
            "!include ../leaf.yaml\n# footer\n",
            (0,),
            "!include ../leaf.yaml\n# set\n",
        ),
        (
            "!include_dir_named",
            "!include ../leaf.yaml\n# footer\n",
            ("one",),
            "!include ../leaf.yaml\n# set\n",
        ),
        (
            "!include_dir_merge_list",
            "!include ../leaf.yaml\n# footer\n",
            (0,),
            "!include ../leaf.yaml\n# set\n",
        ),
        (
            "!include_dir_list",
            "x: 1\n---\n!include ../leaf.yaml\n# footer\n",
            (1,),
            "x: 1\n---\n!include ../leaf.yaml\n# set\n",
        ),
        ("!include_dir_list", "5\n# footer\n", (0,), "5\n# set\n"),
    ],
    ids=["list", "named", "merge_list", "second document", "scalar member"],
)
def test_a_directory_member_document_root_takes_a_comment_after(
    tmp_path, tag, member, path, edited
):
    """The root of a directory member's document reads and sets its foot in that file only."""
    files = {"root.yaml": f"a: {tag} d\n", "d/one.yaml": member, "leaf.yaml": "k: 1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    node = _at(doc.node["a"], path)

    assert node.comment_after == "footer"
    node.comment_after = "footer"
    assert _saved(doc) == []

    node.comment_after = "set"
    assert node.comment_after == "set"
    assert _includes_map(doc)["one.yaml"] == edited
    assert _saved(doc) == ["one.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/one.yaml": edited}


def test_a_directive_nested_in_a_directory_member_refuses_a_comment_after(tmp_path):
    """A directive inside a directory member's document is a single line, with no foot."""
    files = {
        "root.yaml": "a: !include_dir_list d\n",
        "d/one.yaml": "x: !include ../leaf.yaml\n# footer\n",
        "leaf.yaml": "k: 1\n",
    }
    _check_no_comment_after(tmp_path, files, ("a", 0, "x"))


def _check_no_comment_after(tmp_path, files, path):
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    node = _at(doc.node, path)

    assert node.comment_after is None
    assert _tree_at(doc, path).comment_after is None
    with pytest.raises(ValueError, match="comment_after is only supported"):
        node.comment_after = "set"
    node.comment_after = None

    assert _saved(doc) == []
    assert _read_files(tmp_path, files) == files


def test_setting_a_directives_comments_to_what_they_are_changes_nothing(tmp_path):
    """Setting a directive's comments to their current values leaves every file as it was."""
    root = "a:   !include t.yaml    # c\nb:    [1,2]\nc:\n-   !include t.yaml\n"
    files = {"root.yaml": root, "t.yaml": "k:    1   # inner\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    doc.node["a"].comment = "c"
    doc.node["a"].comment_before = None
    doc.node["a"].comment_after = None
    doc.node["c"][0].comment = None
    doc.node["c"][0].comment_before = None
    doc.node["c"][0].comment_after = None

    assert doc.to_yaml().decode() == root
    assert _includes_map(doc) == {"t.yaml": files["t.yaml"]}
    assert _saved(doc) == []
    assert yamlrocks.dumps(doc).decode() == root


INCLUDE_KEY_OPTIONS = {
    "plain": yamlrocks.OPT_INCLUDES,
    "annotated": yamlrocks.OPT_ANNOTATED | yamlrocks.OPT_INCLUDES,
    "round trip": RT_INC,
}


@pytest.mark.parametrize("mode", INCLUDE_KEY_OPTIONS)
@pytest.mark.parametrize(
    ("key", "tag"),
    [
        ("!include leaf.yaml", "!include"),
        ("!include_dir_named d", "!include_dir_named"),
        ("!include_dir_list d", "!include_dir_list"),
        ("!include_dir_merge_named d", "!include_dir_merge_named"),
        ("!include_dir_merge_list d", "!include_dir_merge_list"),
        ("!secret pw", "!secret"),
        ("!env_var YAMLROCKS_DIRECTIVE_COMMENT", "!env_var"),
    ],
)
def test_a_directive_as_a_mapping_key_is_refused(tmp_path, monkeypatch, mode, key, tag):
    """A directive written as a mapping key raises an include error naming its place."""
    monkeypatch.setenv("YAMLROCKS_DIRECTIVE_COMMENT", "value")
    _write_files(
        tmp_path,
        {
            "root.yaml": f"ok: 1\n{key} : 1\n",
            "leaf.yaml": "v\n",
            "d/one.yaml": "x: 1\n",
            "secrets.yaml": "pw: s\n",
        },
    )
    option = INCLUDE_KEY_OPTIONS[mode] | yamlrocks.OPT_SECRETS | yamlrocks.OPT_ENV_VAR

    with pytest.raises(yamlrocks.YAMLRocksIncludeError) as caught:
        yamlrocks.load(tmp_path / "root.yaml", option=option)

    # The position is the directive's argument, as for the other include errors.
    assert f"{tag} cannot be used in a mapping key" in str(caught.value)
    assert caught.value.file == str(tmp_path / "root.yaml")
    assert (caught.value.line, caught.value.column) == (2, len(tag) + 2)


@pytest.mark.parametrize(
    "root",
    [
        "? [!include leaf.yaml]\n: 1\n",
        "{!include leaf.yaml : 1}\n",
        "? {k: !include leaf.yaml}\n: 1\n",
    ],
    ids=["in a flow sequence key", "in a flow mapping", "in a mapping key's value"],
)
def test_a_directive_inside_a_mapping_key_is_refused(tmp_path, root):
    """A directive anywhere inside a complex mapping key raises an include error."""
    _write_files(tmp_path, {"root.yaml": root, "leaf.yaml": "v\n"})

    with pytest.raises(
        yamlrocks.YAMLRocksIncludeError,
        match="!include cannot be used in a mapping key",
    ):
        yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)


def test_a_directive_key_in_an_included_file_names_that_file(tmp_path):
    """A directive key in an included file is refused with that file and its include chain."""
    _write_files(
        tmp_path,
        {
            "root.yaml": "a: !include mid.yaml\n",
            "mid.yaml": "x: 1\n!include leaf.yaml : 1\n",
            "leaf.yaml": "v\n",
        },
    )

    with pytest.raises(yamlrocks.YAMLRocksIncludeError) as caught:
        yamlrocks.loads(
            "a: !include mid.yaml\n",
            option=yamlrocks.OPT_INCLUDES,
            include_dir=str(tmp_path),
        )

    assert caught.value.file == os.path.realpath(tmp_path / "mid.yaml")
    assert (caught.value.line, caught.value.column) == (2, 10)
    assert len(caught.value.include_stack) == 1


@pytest.mark.parametrize("mode", INCLUDE_KEY_OPTIONS)
@pytest.mark.parametrize(
    ("root", "position"),
    [
        ("a: &x !include t.yaml\n*x : 1\n", (2, 1)),
        ("a: &x !include t.yaml\n? [*x]\n: 1\n", (2, 4)),
        ("a: &x !include m.yaml\n? *x\n: 1\n", (2, 3)),
        ("a: &x plain\nb: &x !include t.yaml\n*x : 1\n", (3, 1)),
    ],
    ids=["alias key", "alias in a flow key", "alias to a mapping", "redefined anchor"],
)
def test_an_alias_to_a_directive_as_a_mapping_key_is_refused(
    tmp_path, mode, root, position
):
    """An alias in a mapping key that stands for a directive raises, pointing at the alias."""
    _write_files(tmp_path, {"root.yaml": root, "t.yaml": "v\n", "m.yaml": "k: 1\n"})

    with pytest.raises(yamlrocks.YAMLRocksIncludeError) as caught:
        yamlrocks.load(tmp_path / "root.yaml", option=INCLUDE_KEY_OPTIONS[mode])

    message = "the alias *x stands for !include, which cannot be used in a mapping key"
    assert message in str(caught.value)
    assert (caught.value.line, caught.value.column) == position


@pytest.mark.parametrize("mode", INCLUDE_KEY_OPTIONS)
def test_an_alias_to_a_value_holding_a_directive_as_a_key_is_refused(tmp_path, mode):
    """An alias key whose anchored value holds a directive raises too."""
    _write_files(
        tmp_path, {"root.yaml": "a: &y [!include t.yaml]\n*y : 1\n", "t.yaml": "v\n"}
    )

    with pytest.raises(
        yamlrocks.YAMLRocksIncludeError,
        match=re.escape("the alias *y stands for !include"),
    ):
        yamlrocks.load(tmp_path / "root.yaml", option=INCLUDE_KEY_OPTIONS[mode])


@pytest.mark.parametrize("mode", INCLUDE_KEY_OPTIONS)
@pytest.mark.parametrize(
    ("root", "expected"),
    [
        (
            "a: &x !include t.yaml\nb: &x plain\n*x : 1\n",
            {"a": "v", "b": "plain", "plain": 1},
        ),
        ("base: &b !include m.yaml\nc:\n  <<: *b\n", {"base": {"k": 1}, "c": {"k": 1}}),
    ],
    ids=["anchor redefined as plain", "merge key"],
)
def test_an_alias_that_stands_for_no_directive_in_a_key_loads(
    tmp_path, mode, root, expected
):
    """An alias key bound to a plain redefinition, and a merged include, still load."""
    _write_files(tmp_path, {"root.yaml": root, "t.yaml": "v\n", "m.yaml": "k: 1\n"})
    loaded = yamlrocks.load(tmp_path / "root.yaml", option=INCLUDE_KEY_OPTIONS[mode])

    if mode == "round trip":
        loaded = loaded.to_dict()
    assert loaded == expected


def test_a_directive_key_under_a_tag_handle_names_the_resolved_tag(tmp_path):
    """A directive key spelled through a %TAG handle is refused under the tag it resolves to."""
    root = "%TAG !e! !include\n---\n!e! t.yaml : 1\n"
    _write_files(tmp_path, {"root.yaml": root, "t.yaml": "v\n"})

    with pytest.raises(
        yamlrocks.YAMLRocksIncludeError,
        match=r"^!include cannot be used in a mapping key",
    ):
        yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)


def test_a_directive_key_without_includes_loads_as_a_tagged_key():
    """Without OPT_INCLUDES an !include key is an ordinary tagged key, as before."""
    assert yamlrocks.loads("!include leaf.yaml : 1\n") == {"leaf.yaml": 1}
    doc = yamlrocks.loads("!include leaf.yaml : 1\n", option=yamlrocks.OPT_ROUND_TRIP)
    assert doc.to_dict() == {"leaf.yaml": 1}


@pytest.mark.parametrize(
    ("root", "path", "edited"),
    [
        ("- 0\n\n- !include leaf.yaml  # note\n", (), "- !include leaf.yaml  # note\n"),
        (
            "a:\n  - 0\n\n  - !include leaf.yaml  # note\n",
            ("a",),
            "a:\n  - !include leaf.yaml  # note\n",
        ),
    ],
    ids=["document root", "nested sequence"],
)
def test_a_directive_moving_up_to_first_takes_the_first_items_spacing(
    tmp_path, root, path, edited
):
    """A directive item that becomes first after a delete does not open its sequence with a blank line."""
    files = {"root.yaml": root, **COMMENTED_TARGETS}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    del _at(doc, path)[0]

    assert doc.to_yaml().decode() == edited


# Every file an anchored directive below can read. Each root that can carry an
# anchor of its own does, which must stay in its file and never show up on the
# directive that reads it.
ANCHORED_TARGETS = {
    "leaf.yaml": "&inner\nk: 1\n",
    "d/one.yaml": "&member\nx: 1\n",
    "l/one.yaml": "- 1\n",
    "secrets.yaml": "pw: &secret hunter2\n",
}
ANCHORED_DIRECTIVE_OPTION = RT_INC | yamlrocks.OPT_SECRETS | yamlrocks.OPT_ENV_VAR

# A root with an anchored directive and an alias of it, ending in a `1` the
# test edits to `2`; the path to that `1`; and the data the root loads as.
ANCHORED_DIRECTIVES = {
    "mapping value": (
        "a: &a !include leaf.yaml\nb: *a\nz: 1\n",
        ("z",),
        {"a": {"k": 1}, "b": {"k": 1}, "z": 1},
    ),
    "sequence item": (
        "- &a !include leaf.yaml\n- *a\n- 1\n",
        (2,),
        [{"k": 1}, {"k": 1}, 1],
    ),
    "flow mapping": (
        "a: {x: &a !include leaf.yaml, y: *a}\nz: 1\n",
        ("z",),
        {"a": {"x": {"k": 1}, "y": {"k": 1}}, "z": 1},
    ),
    "with a comment": (
        "a: &a !include leaf.yaml  # note\nb: *a\nz: 1\n",
        ("z",),
        {"a": {"k": 1}, "b": {"k": 1}, "z": 1},
    ),
    "below a commented key": (
        "a: # note\n  &a !include leaf.yaml\nb: *a\nz: 1\n",
        ("z",),
        {"a": {"k": 1}, "b": {"k": 1}, "z": 1},
    ),
    "include_dir_named": (
        "a: &a !include_dir_named d\nb: *a\nz: 1\n",
        ("z",),
        {"a": {"one": {"x": 1}}, "b": {"one": {"x": 1}}, "z": 1},
    ),
    "include_dir_merge_named": (
        "a: &a !include_dir_merge_named d\nb: *a\nz: 1\n",
        ("z",),
        {"a": {"x": 1}, "b": {"x": 1}, "z": 1},
    ),
    "include_dir_list": (
        "a: &a !include_dir_list l\nb: *a\nz: 1\n",
        ("z",),
        {"a": [[1]], "b": [[1]], "z": 1},
    ),
    "include_dir_merge_list": (
        "a: &a !include_dir_merge_list l\nb: *a\nz: 1\n",
        ("z",),
        {"a": [1], "b": [1], "z": 1},
    ),
    "secret": (
        "a: &a !secret pw\nb: *a\nz: 1\n",
        ("z",),
        {"a": "hunter2", "b": "hunter2", "z": 1},
    ),
    "env_var": (
        "a: &a !env_var YAMLROCKS_DIRECTIVE_ANCHOR\nb: *a\nz: 1\n",
        ("z",),
        {"a": "value", "b": "value", "z": 1},
    ),
}


@pytest.mark.parametrize("shape", ANCHORED_DIRECTIVES)
def test_an_alias_of_an_anchored_directive_reads_its_value(
    tmp_path, monkeypatch, shape
):
    """An alias of an anchored directive loads as the value the directive resolved to."""
    monkeypatch.setenv("YAMLROCKS_DIRECTIVE_ANCHOR", "value")
    root, _, data = ANCHORED_DIRECTIVES[shape]
    _write_files(tmp_path, {"root.yaml": root, **ANCHORED_TARGETS})

    loaded = yamlrocks.load(tmp_path / "root.yaml", option=ANCHORED_DIRECTIVE_OPTION)
    assert loaded.to_dict() == data
    option = ANCHORED_DIRECTIVE_OPTION & ~yamlrocks.OPT_ROUND_TRIP
    assert yamlrocks.load(tmp_path / "root.yaml", option=option) == data


@pytest.mark.parametrize("shape", ANCHORED_DIRECTIVES)
def test_an_anchored_directive_keeps_its_anchor_on_an_edit(
    tmp_path, monkeypatch, shape
):
    """A directive's anchor stays with it when its file is rewritten, so its alias reloads."""
    monkeypatch.setenv("YAMLROCKS_DIRECTIVE_ANCHOR", "value")
    root, path, data = ANCHORED_DIRECTIVES[shape]
    files = {"root.yaml": root, **ANCHORED_TARGETS}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=ANCHORED_DIRECTIVE_OPTION)

    assert reemit.emit_from_tree(doc).decode() == root
    rendered = reemit.emit_includes_from_tree(doc)
    for written, text in rendered.items():
        name = os.path.relpath(written, tmp_path).replace(os.sep, "/")
        assert text.decode() == files[name]

    _at(doc, path[:-1])[path[-1]] = 2
    edited = root.removesuffix("1\n") + "2\n"
    assert reemit.emit_both_ways(doc).decode() == edited
    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": edited}

    _at(data, path[:-1])[path[-1]] = 2
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=ANCHORED_DIRECTIVE_OPTION)
    assert reloaded.to_dict() == data


def test_an_anchored_root_directive_keeps_its_anchor(tmp_path):
    """A root that is an anchored directive keeps the anchor, and the included file keeps its own."""
    root = "&a !include leaf.yaml\n"
    files = {"root.yaml": root, "leaf.yaml": ANCHORED_TARGETS["leaf.yaml"]}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    assert reemit.emit_from_tree(doc).decode() == root
    assert _includes_map(doc) == {"leaf.yaml": files["leaf.yaml"]}

    doc["k"] = 2
    assert reemit.emit_both_ways(doc).decode() == root
    assert _saved(doc) == ["leaf.yaml"]
    assert _read_files(tmp_path, files) == {**files, "leaf.yaml": "&inner\nk: 2\n"}


def test_each_anchored_directive_along_a_chain_keeps_its_anchor(tmp_path):
    """Each file along an include chain keeps the anchor written on its own root."""
    files = {
        "root.yaml": "a: &a !include mid.yaml\nb: *a\n",
        "mid.yaml": "&mid !include leaf.yaml\n",
        "leaf.yaml": ANCHORED_TARGETS["leaf.yaml"],
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    assert reemit.emit_from_tree(doc).decode() == files["root.yaml"]
    rendered = reemit.emit_includes_from_tree(doc)
    assert {
        os.path.basename(path): text.decode() for path, text in rendered.items()
    } == {"mid.yaml": files["mid.yaml"], "leaf.yaml": files["leaf.yaml"]}

    doc["a"]["k"] = 2
    assert _saved(doc) == ["leaf.yaml"]
    assert _read_files(tmp_path, files) == {**files, "leaf.yaml": "&inner\nk: 2\n"}
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": {"k": 2}, "b": {"k": 2}}


def test_an_anchored_directive_in_a_directory_member_keeps_its_anchor(tmp_path):
    """An anchored directive in a file a directory include read keeps its anchor and alias."""
    files = {
        "root.yaml": "a: !include_dir_merge_named d\n",
        "d/m.yaml": "x: &x !include ../leaf.yaml\ny: *x\nz: 1\n",
        "leaf.yaml": ANCHORED_TARGETS["leaf.yaml"],
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert doc.to_dict() == {"a": {"x": {"k": 1}, "y": {"k": 1}, "z": 1}}

    doc["a"]["z"] = 2
    edited = "x: &x !include ../leaf.yaml\ny: *x\nz: 2\n"
    assert _saved(doc) == ["m.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/m.yaml": edited}
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": {"x": {"k": 1}, "y": {"k": 1}, "z": 2}}


def test_an_alias_means_the_directive_not_a_same_named_anchor_it_includes(tmp_path):
    """An anchor name the included file uses too does not take over the directive's alias."""
    files = {
        "root.yaml": "p: &x 0\na: &x !include leaf.yaml\nb: *x\n",
        "leaf.yaml": "k: &x 1\nj: *x\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    leaf = {"k": 1, "j": 1}
    assert doc.to_dict() == {"p": 0, "a": leaf, "b": leaf}


@pytest.mark.parametrize(
    "files",
    [
        {
            "root.yaml": "r: !include_dir_merge_named d\n",
            "d/member.yaml": "!include ../leaf.yaml\n",
            "leaf.yaml": "p: &x 0\na: &x !include value.yaml\nb: *x\n",
            "value.yaml": "v: 1\n",
        },
        {
            "root.yaml": "r: !include_dir_merge_named d\n",
            "d/member.yaml": "!include ../mid.yaml\n",
            "mid.yaml": "!include leaf.yaml\n",
            "leaf.yaml": "p: &x 0\na: &x !include value.yaml\nb: *x\n",
            "value.yaml": "v: 1\n",
        },
    ],
    ids=["member including a file", "member including a chain"],
)
def test_an_anchored_directive_merged_in_through_an_include_keeps_its_alias(
    tmp_path, files
):
    """A merge directory member that includes a file scopes that file's directive anchors to it."""
    _write_files(tmp_path, files)

    value = {"v": 1}
    expected = {"r": {"p": 0, "a": value, "b": value}}
    for option in (yamlrocks.OPT_INCLUDES, RT_INC):
        data = yamlrocks.load(tmp_path / "root.yaml", option=option)
        if isinstance(data, yamlrocks.YAMLRocksDocument):
            data = data.to_dict()
        assert data == expected


@pytest.mark.parametrize(
    ("root", "data"),
    [
        ("a: !secret one\nb: !secret two\n", {"a": "hunter2", "b": "hunter2"}),
        ("b: !secret two\n", {"b": "hunter2"}),
        (
            "a: &a !secret one\nb: !secret two\nc: *a\n",
            {"a": "hunter2", "b": "hunter2", "c": "hunter2"},
        ),
    ],
    ids=["both secrets", "only the alias", "anchored directive"],
)
def test_a_secret_that_is_an_alias_reads_its_value(tmp_path, root, data):
    """A secret written as an alias of another secret reads as that value."""
    files = {
        "root.yaml": root,
        "secrets.yaml": "one: &pw hunter2\ntwo: *pw\n",
    }
    _write_files(tmp_path, files)

    for option in (
        yamlrocks.OPT_SECRETS,
        yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_SECRETS,
    ):
        loaded = yamlrocks.load(
            tmp_path / "root.yaml", option=option, include_dir=tmp_path
        )
        if isinstance(loaded, yamlrocks.YAMLRocksDocument):
            loaded = loaded.to_dict()
        assert loaded == data


def test_a_cursor_tells_the_copies_of_an_aliased_secret_item_apart(tmp_path):
    """Two items of a secret that are one definition and its alias are each their own item."""
    files = {
        "root.yaml": "s: !secret items\n",
        "secrets.yaml": "items: [&x a, *x, *x]\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(
        tmp_path / "root.yaml",
        option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_SECRETS,
        include_dir=tmp_path,
    )
    first, second, third = (doc.node["s"][index] for index in range(3))

    del doc["s"][0]

    with pytest.raises(KeyError, match="stale node"):
        _ = first.value
    doc["s"][0] = "b"
    assert (second.value, third.value) == ("b", "a")


def test_a_cursor_tells_two_directives_to_one_aliased_secret_apart(tmp_path):
    """Two items that name the same aliased secret are each their own item."""
    files = {
        "root.yaml": "s: [!secret two, !secret two, !secret one]\n",
        "secrets.yaml": "one: &pw a\ntwo: *pw\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(
        tmp_path / "root.yaml",
        option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_SECRETS,
        include_dir=tmp_path,
    )
    first, second, third = (doc.node["s"][index] for index in range(3))

    del doc["s"][0]

    with pytest.raises(KeyError, match="stale node"):
        _ = first.value
    assert (second.value, third.value) == ("a", "a")
    assert doc.to_yaml() == b"s: [!secret two, !secret one]\n"


@pytest.mark.parametrize("secret", ["[a]", "&q [a]\nother: *q"], ids=["plain", "alias"])
def test_a_cursor_tells_the_items_of_one_secret_merged_twice_apart(tmp_path, secret):
    """Two directory members that read one secret list each give items of their own."""
    files = {
        "root.yaml": "l: !include_dir_merge_list d\n",
        "d/a.yaml": "!secret items\n",
        "d/b.yaml": "!secret items\n",
        "secrets.yaml": f"items: {secret}\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(
        tmp_path / "root.yaml",
        option=RT_INC | yamlrocks.OPT_SECRETS,
        include_dir=tmp_path,
    )
    first, second = doc.node["l"][0], doc.node["l"][1]

    del doc["l"][1]

    assert first.value == "a"
    with pytest.raises(KeyError, match="stale node"):
        _ = second.value


@pytest.mark.parametrize(
    ("root", "edited", "data"),
    [
        (
            "a: &a !include leaf.yaml\nb: *a\n",
            "a: &a 5\nb: *a\n",
            {"a": 5, "b": 5},
        ),
        ("a: !include leaf.yaml\nb: 1\n", "a: 5\nb: 1\n", {"a": 5, "b": 1}),
    ],
    ids=["anchored", "unanchored"],
)
def test_a_replaced_directive_leaves_its_anchor_not_its_files(
    tmp_path, root, edited, data
):
    """A value replacing a directive takes the directive's anchor, not its file's tag and anchor."""
    files = {"root.yaml": root, "leaf.yaml": "&x !custom v\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"] = 5

    assert doc.to_yaml().decode() == edited
    assert _saved(doc) == ["root.yaml"]
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == data


@pytest.mark.parametrize(
    ("root", "files"),
    [
        ("a: &a !include leaf.yaml\nb: *a\n", {"leaf.yaml": "k: 1\n"}),
        ("a: &a {k: 1}\nb: *a\n", {}),
    ],
    ids=["directive", "plain value"],
)
def test_deleting_an_anchored_directive_its_alias_needs_is_refused(
    tmp_path, root, files
):
    """Deleting an anchored directive that an alias still names is refused, as for any value."""
    _write_files(tmp_path, {"root.yaml": root, **files})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    with pytest.raises(ValueError, match=r"anchor '&a', still referenced by an alias"):
        del doc["a"]
    assert doc.to_yaml().decode() == root


def test_deleting_an_anchor_a_same_named_one_in_another_file_does_not_cover(tmp_path):
    """Deleting an anchor its own file still aliases is refused, whatever other files define."""
    root = "nested: !include child.yaml\nvalue: &a 5\nref: *a\n"
    _write_files(tmp_path, {"root.yaml": root, "child.yaml": "x: &a 1\n"})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    with pytest.raises(ValueError, match=r"anchor '&a', still referenced by an alias"):
        del doc["value"]
    assert doc["ref"] == 5
    assert doc.to_yaml().decode() == root


def test_deleting_an_included_anchor_its_own_file_aliases_is_refused(tmp_path):
    """Deleting an anchor in an included file that file still aliases is refused."""
    child = "x: &a 1\ny: *a\n"
    files = {
        "root.yaml": "value: &a 5\nnested: !include child.yaml\n",
        "child.yaml": child,
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    with pytest.raises(ValueError, match=r"anchor '&a', still referenced by an alias"):
        del doc["nested"]["x"]
    assert doc["nested"]["y"] == 1


def test_deleting_an_included_anchor_only_another_file_aliases_is_allowed(tmp_path):
    """Deleting an anchor in an included file is allowed when only another file aliases its name."""
    root = "value: &a 5\nref: *a\nnested: !include child.yaml\n"
    _write_files(tmp_path, {"root.yaml": root, "child.yaml": "x: &a 1\ny: 2\n"})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    del doc["nested"]["x"]

    assert doc["ref"] == 5
    assert _saved(doc) == ["child.yaml"]
    assert (tmp_path / "child.yaml").read_text() == "y: 2\n"


def test_an_alias_does_not_reach_an_anchor_in_another_file(tmp_path):
    """An alias cannot be made to an anchor that only another file defines."""
    root = "value: &a 5\nnested: !include child.yaml\n"
    _write_files(tmp_path, {"root.yaml": root, "child.yaml": "x: 1\ny: 0\n"})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    with pytest.raises(ValueError, match=r"anchor '&a'"):
        doc.node["nested"]["y"].make_alias("a")
    assert doc["nested"]["y"] == 0
    assert doc.to_yaml().decode() == root


def test_renaming_an_anchor_its_own_file_aliases_is_refused(tmp_path):
    """Renaming an anchor its file still aliases is refused; another file's same-named anchor does not cover it."""
    root = "value: &a 5\nnested: !include child.yaml\n"
    _write_files(tmp_path, {"root.yaml": root, "child.yaml": "x: &a 1\ny: *a\n"})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    # The alias would dangle in its own file, not fall back to the root's `&a`.
    with pytest.raises(ValueError) as refused:
        doc.node["nested"]["x"].anchor = "b"

    child = tmp_path / "child.yaml"
    assert (
        f"alias '*a' at line 2, column 4 of {child}; the result would not re-parse"
        in str(refused.value)
    )

    assert doc.node["nested"]["x"].anchor == "a"
    assert doc["nested"]["y"] == 1
    assert doc.node["value"].aliases == []
    assert doc.to_yaml().decode() == root


def test_a_refusal_names_the_file_when_the_root_is_one_include(tmp_path):
    """A refusal names the included file when the whole root is one `!include`."""
    _write_files(
        tmp_path,
        {"root.yaml": "!include child.yaml\n", "child.yaml": "x: &a 1\ny: *a\n"},
    )
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    with pytest.raises(ValueError) as refused:
        doc.node["x"].anchor = "b"

    child = tmp_path / "child.yaml"
    assert f"alias '*a' at line 2, column 4 of {child};" in str(refused.value)
    assert doc.node["x"].anchor == "a"


def test_renaming_an_anchor_only_another_file_aliases_is_allowed(tmp_path):
    """Renaming an anchor is allowed when only another file aliases its name."""
    root = "value: &a 5\nref: *a\nnested: !include child.yaml\n"
    _write_files(tmp_path, {"root.yaml": root, "child.yaml": "x: &a 1\ny: 2\n"})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    doc.node["nested"]["x"].anchor = "b"

    assert doc["ref"] == 5
    doc.save()
    assert (tmp_path / "child.yaml").read_text() == "x: &b 1\ny: 2\n"


@pytest.mark.parametrize(
    ("included", "files"),
    [
        ("a: &x 1\nb: *x\n", {}),
        ("a: &x !include leaf.yaml\nb: *x\n", {"leaf.yaml": "7\n"}),
    ],
    ids=["plain value", "directive"],
)
@pytest.mark.parametrize("through", ["item", "node value"])
def test_a_value_assigned_in_an_included_file_takes_over_its_anchor(
    tmp_path, included, files, through
):
    """A value replacing an anchored one in an included file is what that file's aliases read."""
    root = "outside: &x 0\ninc: !include inc.yaml\n"
    _write_files(tmp_path, {"root.yaml": root, "inc.yaml": included, **files})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    if through == "item":
        doc["inc"]["a"] = 5
    else:
        doc.node["inc"]["a"].value = 5

    assert doc["inc"]["b"] == 5
    assert doc["outside"] == 0
    assert doc.node["inc"]["a"].file == str(tmp_path / "inc.yaml")
    doc.save()
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"outside": 0, "inc": {"a": 5, "b": 5}}


def test_an_item_assigned_in_an_included_sequence_takes_over_its_anchor(tmp_path):
    """A sequence item replacing an anchored one in an included file is what its aliases read."""
    root = "outside: &x 0\ninc: !include inc.yaml\n"
    _write_files(tmp_path, {"root.yaml": root, "inc.yaml": "- &x 1\n- *x\n"})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    doc["inc"][0] = 5

    assert doc["inc"].unwrap() == [5, 5]
    assert doc["outside"] == 0


def test_a_value_assigned_in_a_merged_directory_takes_over_its_members_anchor(tmp_path):
    """A value replacing an anchored one a merged directory read is what its member's aliases read."""
    files = {
        "root.yaml": "outside: &x 0\nm: !include_dir_merge_named d\n",
        "d/one.yaml": "a: &x 1\nb: *x\n",
        "d/two.yaml": "c: &x 2\ne: *x\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    doc["m"]["a"] = 5
    doc["m"]["c"] = 6

    assert doc["m"].unwrap() == {"a": 5, "b": 5, "c": 6, "e": 6}
    assert doc.node["m"]["c"].file == str(tmp_path / "d" / "two.yaml")


# A directory member holding two documents that each define `&x` and alias
# it: the directive, the member, and the path from the content to the second
# document's anchor.
MULTI_DOCUMENT_MEMBERS = [
    pytest.param(
        "!include_dir_merge_list",
        "- &x 1\n- *x\n---\n- &x 2\n- *x\n",
        [2],
        id="merge_list",
    ),
    pytest.param(
        "!include_dir_list",
        "a: &x 1\nb: *x\n---\na: &x 2\nb: *x\n",
        [1, "a"],
        id="list",
    ),
]


@pytest.mark.parametrize(("tag", "member", "anchored"), MULTI_DOCUMENT_MEMBERS)
def test_deleting_an_anchor_a_documents_alias_needs_is_refused(
    tmp_path, tag, member, anchored
):
    """An anchor in one document of a directory member does not cover an alias in the next."""
    _write_files(tmp_path, {"root.yaml": f"l: {tag} d\n", "d/m.yaml": member})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    *container, last = anchored
    view = doc["l"]
    for step in container:
        view = view[step]

    with pytest.raises(ValueError, match=r"anchor '&x', still referenced by an alias"):
        del view[last]
    assert (
        doc["l"].unwrap()
        == yamlrocks.load(tmp_path / "root.yaml", option=yamlrocks.OPT_INCLUDES)["l"]
    )


@pytest.mark.parametrize(("tag", "member", "anchored"), MULTI_DOCUMENT_MEMBERS)
def test_an_alias_does_not_reach_an_anchor_in_an_earlier_document(
    tmp_path, tag, member, anchored
):
    """Renaming the anchor a document's alias needs is refused: the alias would not fall back to the previous document's."""
    _write_files(tmp_path, {"root.yaml": f"l: {tag} d\n", "d/m.yaml": member})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    unwrapped = doc["l"].unwrap()
    node = doc.node["l"]
    for step in anchored:
        node = node[step]

    with pytest.raises(ValueError, match=r"the result would not re-parse"):
        node.anchor = "y"

    assert doc["l"].unwrap() == unwrapped


def test_removing_a_directory_entry_keeps_the_documents_left_apart(tmp_path):
    """Removing an entry of a directory list leaves the other documents of its file in their own scopes."""
    member = "a: &x 1\nb: *x\n---\na: &x 2\nb: *x\n---\nz: 0\n"
    _write_files(
        tmp_path, {"root.yaml": "l: !include_dir_list d\n", "d/m.yaml": member}
    )
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    del doc["l"][2]

    assert doc["l"].unwrap() == [{"a": 1, "b": 1}, {"a": 2, "b": 2}]
    # The second document's alias would dangle, not fall back to the first's.
    with pytest.raises(ValueError, match=r"the result would not re-parse"):
        doc.node["l"][1]["a"].anchor = "y"


def test_an_alias_does_not_reach_an_earlier_document_of_a_nested_directory(tmp_path):
    """A directory merged in through another one keeps its members' documents apart too."""
    files = {
        "root.yaml": "l: !include_dir_merge_list outer\n",
        "outer/m.yaml": "!include_dir_merge_list ../inner\n",
        "inner/a.yaml": "- &x 1\n- *x\n---\n- &x 2\n- *x\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    # The second document's alias would dangle, not fall back to the first's.
    with pytest.raises(ValueError, match=r"the result would not re-parse"):
        doc.node["l"][2].anchor = "y"

    assert doc["l"].unwrap() == [1, 1, 2, 2]


def test_an_alias_in_an_included_file_means_its_own_anchor_not_the_directives(tmp_path):
    """An alias made in an included file uses that file's anchor, not the one on its directive."""
    files = {"root.yaml": "inc: &x !include inc.yaml\n", "inc.yaml": "a: &x 1\nb: 2\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    doc.node["inc"]["b"].make_alias("x")

    assert doc["inc"]["b"] == 1
    doc.save()
    assert (tmp_path / "inc.yaml").read_text() == "a: &x 1\nb: *x\n"


def test_an_alias_is_not_made_to_an_anchor_in_an_earlier_document(tmp_path):
    """An alias cannot be made to an anchor only an earlier document of its file defines."""
    member = "- &x 1\n---\n- 2\n"
    _write_files(
        tmp_path, {"root.yaml": "l: !include_dir_merge_list d\n", "d/m.yaml": member}
    )
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    with pytest.raises(ValueError, match=r"no anchor '&x'"):
        doc.node["l"][1].make_alias("x")
    assert doc["l"].unwrap() == [1, 2]


def test_a_detached_copy_of_an_included_value_is_written_where_the_alias_is(tmp_path):
    """A detached copy of an included value belongs to the alias's file, so its anchor is usable."""
    root = "a: &a !include child.yaml\nb: *a\nc: 0\n"
    _write_files(tmp_path, {"root.yaml": root, "child.yaml": "k: 1\n"})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    doc.node["b"].detach()
    doc.node["b"].anchor = "copy"
    doc.node["c"].make_alias("copy")

    assert doc["c"].unwrap() == {"k": 1}
    assert doc.node["b"]["k"].file == str(tmp_path / "root.yaml")
    assert doc.to_yaml().decode() == (
        "a: &a !include child.yaml\nb: &copy\n  k: 1\nc: *copy\n"
    )


@pytest.mark.parametrize(
    "child_newline", ["\n", "\r\n", "\r"], ids=["lf", "crlf", "cr"]
)
@pytest.mark.parametrize("root_newline", ["\n", "\r\n", "\r"], ids=["lf", "crlf", "cr"])
def test_a_detached_copy_is_written_in_the_line_endings_of_the_alias_file(
    tmp_path, root_newline, child_newline
):
    """A detached copy from a file in other line endings takes the alias's file's, and keeps its value."""
    # A keep-chomped block scalar is replayed from its source text, which
    # holds the included file's line endings.
    (tmp_path / "child.yaml").write_bytes(
        f"k: |+{child_newline}    x{child_newline}".encode()
    )
    root = f"a: &a !include child.yaml{root_newline}b: *a{root_newline}"
    (tmp_path / "root.yaml").write_bytes(root.encode())
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    doc.node["b"].detach()

    expected = f"a: &a !include child.yaml{root_newline}b:{root_newline}  k: |+{root_newline}    x{root_newline}"
    assert doc.to_yaml() == expected.encode()
    assert yamlrocks.loads(doc.to_yaml())["b"] == {"k": "x\n"}


def test_a_detached_copy_nests_as_deep_as_its_own_file_allows(tmp_path):
    """A copy detached in an included file is held to that file's nesting limit, not to the includer's."""
    # In `child.yaml`, `b` sits in the root mapping: 998 lists around a
    # scalar nest the copy 1,000 levels deep, the most the parser reads. One
    # list further in, at `c`, it is a level too deep.
    definition = "[" * 998 + "x" + "]" * 998
    child = f"a: &a {definition}\nb: *a\nc: [*a]\n"
    _write_files(
        tmp_path, {"root.yaml": "inc: !include child.yaml\n", "child.yaml": child}
    )
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    with pytest.raises(yamlrocks.YAMLRocksParseError, match="nesting depth") as error:
        doc.node["inc"]["c"][0].detach()
    assert error.value.file == str(tmp_path / "child.yaml")
    assert doc.node["inc"]["c"][0].is_alias

    doc.node["inc"]["b"].detach()
    doc.save()
    data = yamlrocks.loads((tmp_path / "child.yaml").read_bytes())
    assert deep.equal(data["b"], data["a"])


_DEEP = "[" * 998 + "x" + "]" * 998


@pytest.mark.parametrize(
    ("directive", "member", "fits", "too_deep"),
    [
        (
            "!include_dir_merge_named",
            f"a: &a {_DEEP}\nb: *a\nc: [*a]\n",
            ("b",),
            ("c", 0),
        ),
        (
            "!include_dir_merge_list",
            f"- &a {_DEEP}\n- *a\n- [*a]\n",
            (1,),
            (2, 0),
        ),
    ],
    ids=["merge-named", "merge-list"],
)
@pytest.mark.parametrize("behind_include", [False, True], ids=["member", "included"])
def test_a_detached_copy_nests_as_deep_as_its_merged_member_file_allows(
    tmp_path, directive, member, fits, too_deep, behind_include
):
    """A copy detached in a file a merging directory include read is held to that file's nesting limit."""
    # The member's root mapping or list is merged away, but still nests what
    # is in it in the file: 998 lists around a scalar fit there one level
    # in, and not two. When the member's root is an `!include`, that root is
    # in the file it includes, and so are the entries.
    files = {"root.yaml": f"all: {directive} members\n"}
    if behind_include:
        files |= {"members/m.yaml": "!include ../child.yaml\n", "child.yaml": member}
        holder = tmp_path / "child.yaml"
    else:
        files |= {"members/m.yaml": member}
        holder = tmp_path / "members" / "m.yaml"
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    def node(steps):
        found = doc.node["all"]
        for step in steps:
            found = found[step]
        return found

    with pytest.raises(yamlrocks.YAMLRocksParseError, match="nesting depth") as error:
        node(too_deep).detach()
    assert error.value.file == str(holder)
    assert node(too_deep).is_alias

    node(fits).detach()
    doc.save()
    yamlrocks.loads(holder.read_bytes())


def test_an_alias_made_on_a_value_added_to_an_included_file_reads_that_file(tmp_path):
    """An alias made on a value added to an included file means that file's anchor."""
    root = "outside: &x 0\ninc: !include inc.yaml\n"
    _write_files(tmp_path, {"root.yaml": root, "inc.yaml": "a: &x 1\n"})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    doc["inc"]["b"] = [0]
    doc.node["inc"]["b"][0].make_alias("x")

    assert doc["inc"]["b"].unwrap() == [1]
    assert doc.node["inc"]["b"][0].file == str(tmp_path / "inc.yaml")


# A directive the anchor `&x` precedes, the files it reads, and its tag. Each
# writes its value somewhere an alias made in its place cannot go.
ALIASED_DIRECTIVES = {
    "include": (
        "inc: !include inc.yaml\n",
        {"inc.yaml": "k: 1\n"},
        "!include",
    ),
    "empty include": ("inc: !include inc.yaml\n", {"inc.yaml": ""}, "!include"),
    "include chain": (
        "inc: !include inc.yaml\n",
        {"inc.yaml": "!include leaf.yaml\n", "leaf.yaml": "k: 1\n"},
        "!include",
    ),
    "directory include": (
        "inc: !include_dir_named d\n",
        {"d/m.yaml": "k: 1\n"},
        "!include_dir_named",
    ),
    "secret": ("inc: !secret pw\n", {"secrets.yaml": "pw: hunter2\n"}, "!secret"),
    "env var": ("inc: !env_var YAMLROCKS_ALIASED\n", {}, "!env_var"),
}


@pytest.mark.parametrize(
    ("root", "included", "tag"),
    ALIASED_DIRECTIVES.values(),
    ids=ALIASED_DIRECTIVES.keys(),
)
def test_an_alias_is_not_made_on_a_directive(
    tmp_path, monkeypatch, root, included, tag
):
    """make_alias on a directive raises and leaves the document and its files as they were."""
    monkeypatch.setenv("YAMLROCKS_ALIASED", "value")
    files = {"root.yaml": f"a: &x 1\n{root}", **included}
    _write_files(tmp_path, files)
    option = RT_INC | yamlrocks.OPT_SECRETS | yamlrocks.OPT_ENV_VAR
    doc = yamlrocks.load(tmp_path / "root.yaml", option=option)
    value = doc.to_dict()["inc"]

    with pytest.raises(ValueError, match=rf"written as a '{tag}' directive"):
        doc.node["inc"].make_alias("x")

    assert doc.to_dict()["inc"] == value
    assert doc.node["inc"].source_tag == tag
    assert doc.to_yaml().decode() == files["root.yaml"]
    doc.save()
    assert _read_files(tmp_path, files) == files


def test_an_alias_is_made_on_a_member_of_a_merged_directory(tmp_path):
    """A merged directory's entry is content of its member file, so it can become an alias."""
    files = {
        "root.yaml": "a: &x 0\ninc: !include_dir_merge_named d\n",
        "d/m.yaml": "k: &x 1\nj: 2\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    doc.node["inc"]["j"].make_alias("x")

    assert doc["inc"].unwrap() == {"k": 1, "j": 1}
    doc.save()
    assert _read_files(tmp_path, files) == {**files, "d/m.yaml": "k: &x 1\nj: *x\n"}


def test_an_anchor_set_on_an_included_value_goes_with_its_directive(tmp_path):
    """Setting the anchor of an included value writes it on the directive, in the including file."""
    files = {"root.yaml": "a: !include leaf.yaml\n", "leaf.yaml": "k: 1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc.node["a"].anchor = "a"

    edited = "a: &a !include leaf.yaml\n"
    assert doc.to_yaml().decode() == edited
    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": edited}


def test_every_directive_in_a_flow_collection_keeps_its_target(tmp_path, monkeypatch):
    """!include, !secret, !env_var and !include_dir_* in a flow collection keep their target."""
    monkeypatch.delenv("YAMLROCKS_UNSET", raising=False)
    root = (
        "a: {i: !include \"leaf #1.yaml\", s: !secret 'p: w', "
        "e: !env_var \"YAMLROCKS_UNSET x #y\", d: !include_dir_named 'd #1', z: 1}\n"
        "b: [!include_dir_list d, !include_dir_merge_list d, "
        "!include_dir_merge_named n, 1]\n"
    )
    files = {
        "root.yaml": root,
        "leaf #1.yaml": "k: 1\n",
        "secrets.yaml": "'p: w': s\n",
        "d #1/one.yaml": "x: 1\n",
        "d/one.yaml": "[1]\n",
        "n/one.yaml": "y: 1\n",
    }
    _write_files(tmp_path, files)
    option = RT_INC | yamlrocks.OPT_SECRETS | yamlrocks.OPT_ENV_VAR
    doc = yamlrocks.load(tmp_path / "root.yaml", option=option)
    doc["a"]["z"] = 2
    doc["b"][3] = 2

    edited = root.replace("z: 1", "z: 2").replace(", 1]", ", 2]")
    assert reemit.emit_both_ways(doc).decode() == edited
    assert _saved(doc) == ["root.yaml"]
    assert _read_files(tmp_path, files) == {**files, "root.yaml": edited}
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=option)
    assert reloaded.to_dict() == {
        "a": {"i": {"k": 1}, "s": "s", "e": "x #y", "d": {"one": {"x": 1}}, "z": 2},
        "b": [[[1]], [1], {"y": 1}, 2],
    }


def test_a_flow_directive_in_an_included_file_survives_an_edit(tmp_path):
    """An included file holding a directive in a flow mapping keeps it when rewritten."""
    files = {
        "root.yaml": "a: !include mid.yaml\n",
        "mid.yaml": "{x: !include leaf.yaml, y: 1}\n",
        "leaf.yaml": "k: 1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["y"] = 2

    edited = "{x: !include leaf.yaml, y: 2}\n"
    assert _saved(doc) == ["mid.yaml"]
    assert _read_files(tmp_path, files) == {**files, "mid.yaml": edited}
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": {"x": {"k": 1}, "y": 2}}


def test_a_flow_directive_in_a_directory_member_survives_an_edit(tmp_path):
    """A directory member holding a directive in a flow sequence keeps it when rewritten."""
    files = {
        "root.yaml": "a: !include_dir_named d\n",
        "d/m.yaml": "[!include ../leaf.yaml, 1]\n",
        "leaf.yaml": "k: 1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["m"][1] = 2

    edited = "[!include ../leaf.yaml, 2]\n"
    assert _saved(doc) == ["m.yaml"]
    assert _read_files(tmp_path, files) == {**files, "d/m.yaml": edited}
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": {"m": [{"k": 1}, 2]}}


def test_an_edit_behind_a_flow_directive_goes_to_its_file(tmp_path):
    """An edit to content a flow directive read lands in that file, the directive stays."""
    files = {
        "root.yaml": "a: {x: !include leaf.yaml, y: 1}\n",
        "leaf.yaml": "k: 1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["a"]["x"]["k"] = 2

    assert reemit.emit_both_ways(doc).decode() == files["root.yaml"]
    assert _saved(doc) == ["leaf.yaml"]
    assert _read_files(tmp_path, files) == {**files, "leaf.yaml": "k: 2\n"}
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": {"x": {"k": 2}, "y": 1}}


def test_an_unedited_flow_directive_reemits_byte_for_byte(tmp_path):
    """A flow collection holding directives and comments re-emits unchanged when unedited."""
    root = "a: {x: !include leaf.yaml,   y: 1} # note\nb: [ !include 'leaf.yaml' ,2 ]\n"
    files = {"root.yaml": root, "leaf.yaml": "k: 1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    assert doc.to_yaml().decode() == root
    assert _saved(doc) == []
    assert _read_files(tmp_path, files) == files
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    assert reloaded.to_dict() == {"a": {"x": {"k": 1}, "y": 1}, "b": [{"k": 1}, 2]}


# -- Tags and styles set inside included content --------------------------------


def test_a_tag_set_in_an_included_file_uses_that_files_handles(tmp_path):
    """A tag set on a node of an included file is checked against its own %TAG lines."""
    files = {
        "root.yaml": "a:   !include leaf.yaml\n",
        "leaf.yaml": "%TAG !e! tag:example.com,2000:\n---\nx:   1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc.node["a"]["x"].tag = "!e!x"

    assert doc.save()
    assert _read_files(tmp_path, files) == {
        **files,
        "leaf.yaml": "%TAG !e! tag:example.com,2000:\n---\nx:   !e!x 1\n",
    }


def test_a_tag_of_the_root_file_is_unknown_in_an_included_one(tmp_path):
    """A handle the root file declares does not reach into an included file."""
    files = {
        "root.yaml": "%TAG !e! tag:example.com,2000:\n---\na: !include leaf.yaml\n",
        "leaf.yaml": "x: 1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    with pytest.raises(ValueError, match="no %TAG directive"):
        doc.node["a"]["x"].tag = "!e!x"


def test_a_style_set_in_an_included_file_goes_into_its_text(tmp_path):
    """A new style of a scalar in an included file is written into that file only."""
    files = {"root.yaml": SPACED_ROOT, "leaf.yaml": "x:   abc\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc.node["a"]["x"].style = "double"

    assert {os.path.basename(path) for path in doc.save()} == {"leaf.yaml"}
    assert _read_files(tmp_path, files) == {**files, "leaf.yaml": 'x:   "abc"\n'}


@pytest.mark.parametrize(("name", "value"), [("tag", "!t"), ("tag", None)])
def test_the_tag_of_a_directive_is_the_directive(tmp_path, name, value):
    """An `!include` node has the tag of its directive, which is not set on its own."""
    files = {"root.yaml": SPACED_ROOT, "leaf.yaml": "x: 1\n"}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    with pytest.raises(ValueError, match="directive"):
        setattr(doc.node["a"], name, value)
    assert doc.save() == []


MEMBER_WITH_HANDLES = (
    "%TAG !! tag:other,2000:\n%TAG !e! tag:example.com,2000:\n---\nk: 5\nz: !e!x 1\n"
)


def test_a_tag_set_in_a_directory_member_uses_that_files_handles(tmp_path):
    """A tag set in a file a directory include read goes by that file's %TAG lines."""
    files = {
        "root.yaml": "items: !include_dir_named d\n",
        "d/one.yaml": MEMBER_WITH_HANDLES,
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc.node["items"]["one"]["k"].tag = "!!int"
    doc.node["items"]["one"]["z"].tag = "!e!y"
    expected = doc.to_dict()

    assert expected == {"items": {"one": {"k": "5", "z": "1"}}}
    assert doc.save()
    assert _read_files(tmp_path, files)["d/one.yaml"] == MEMBER_WITH_HANDLES.replace(
        "k: 5", "k: !!int 5"
    ).replace("!e!x", "!e!y")
    assert yamlrocks.load(tmp_path / "root.yaml", option=RT_INC).to_dict() == expected


def test_a_value_object_in_a_directory_member_writes_its_core_tag_verbatim(tmp_path):
    """A value object's `!!str` stays the core tag in a member file that redefines `!!`."""
    files = {
        "root.yaml": "items: !include_dir_named d\n",
        "d/one.yaml": MEMBER_WITH_HANDLES,
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["items"]["one"]["k"] = yamlrocks.YAMLRocksScalar("7", tag="!!str")
    expected = doc.to_dict()

    assert expected["items"]["one"]["k"] == "7"
    assert doc.save()
    assert (
        "k: !<tag:yaml.org,2002:str> '7'" in _read_files(tmp_path, files)["d/one.yaml"]
    )
    assert yamlrocks.load(tmp_path / "root.yaml", option=RT_INC).to_dict() == expected


def test_a_block_style_in_a_merged_member_whose_root_is_in_flow(tmp_path):
    """A key of a `_merge_named` file written as a flow mapping takes no block style."""
    files = {
        "root.yaml": "all: !include_dir_merge_named d\n",
        "d/one.yaml": "{k: abc}\n",
        "d/two.yaml": "j: x\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    with pytest.raises(ValueError, match="inside a flow collection"):
        doc.node["all"]["k"].style = "literal"
    doc.node["all"]["j"].style = "literal"

    assert {os.path.basename(path) for path in doc.save()} == {"two.yaml"}
    assert _read_files(tmp_path, files)["d/two.yaml"] == "j: |-\n  x\n"


REDEFINED_MEMBER = "%TAG !! tag:other,2000:\n---\n"


@pytest.mark.parametrize(
    ("root", "member", "edit"),
    [
        pytest.param(
            "all: !include_dir_merge_named d\n",
            "k: 1\nz: 2\n",
            lambda doc, value: doc["all"].__setitem__("k", value),
            id="merged-entry",
        ),
        pytest.param(
            "items: !include_dir_named d\n",
            "k: 1\n",
            lambda doc, value: doc["items"].__setitem__("one", value),
            id="whole-member",
        ),
        pytest.param(
            "items: !include_dir_list d\n",
            "k: 1\n",
            lambda doc, value: doc["items"].__setitem__(0, value),
            id="list-member",
        ),
        pytest.param(
            "items: !include_dir_merge_list d\n",
            "- 1\n- 2\n",
            lambda doc, value: doc["items"].__setitem__(1, value),
            id="merged-item",
        ),
        pytest.param(
            "items: !include_dir_named d\n",
            "l: [1]\n",
            lambda doc, value: doc["items"]["one"]["l"].append(value),
            id="appended-in-a-member",
        ),
    ],
)
def test_a_value_assigned_into_a_directory_goes_by_its_files_handles(
    tmp_path, root, member, edit
):
    """A value object assigned to an entry of a directory is written under that file's %TAG."""
    files = {"root.yaml": root, "d/one.yaml": REDEFINED_MEMBER + member}
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    edit(doc, yamlrocks.YAMLRocksScalar("5", tag="!!int", style="plain"))
    expected = doc.to_dict()

    assert doc.save()
    assert "!<tag:yaml.org,2002:int> 5" in _read_files(tmp_path, files)["d/one.yaml"]
    assert yamlrocks.load(tmp_path / "root.yaml", option=RT_INC).to_dict() == expected


@pytest.mark.parametrize(
    ("member", "key", "option"),
    [
        pytest.param("k: 1\n", yamlrocks.YAMLRocksScalar("k"), 0, id="value-object"),
        pytest.param(
            "k: 1\n", yamlrocks.YAMLRocksScalar("k", style="double"), 0, id="quoted"
        ),
        pytest.param(
            "1: 1\n", yamlrocks.YAMLRocksScalar("1", style="plain"), 0, id="plain-int"
        ),
        pytest.param(
            "~: 1\n",
            yamlrocks.YAMLRocksScalar("null", style="plain"),
            0,
            id="plain-null",
        ),
        pytest.param(
            "true: 1\n",
            yamlrocks.YAMLRocksScalar("yes", style="plain"),
            yamlrocks.OPT_YAML_1_1,
            id="yaml-1.1-bool",
        ),
        pytest.param(
            "'<<': 1\n",
            yamlrocks.YAMLRocksScalar("<<", style="plain"),
            0,
            id="merge-text",
        ),
        pytest.param("1: 1\n", 1.0, 0, id="float-over-int"),
        pytest.param("yes: 1\n", True, yamlrocks.OPT_YAML_1_1, id="bool-over-yes"),
    ],
)
def test_a_key_that_reads_as_a_members_key_takes_that_members_handles(
    tmp_path, member, key, option
):
    """A key matched only as it reads in the file is written under that file's %TAG."""
    files = {
        "root.yaml": "all: !include_dir_merge_named d\n",
        "d/one.yaml": REDEFINED_MEMBER + member + "z: 2\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC | option)
    doc["all"][key] = yamlrocks.YAMLRocksScalar("5", tag="!!int", style="plain")
    expected = doc.to_dict()

    assert doc.save()
    written = _read_files(tmp_path, files)["d/one.yaml"]
    assert (
        written
        == REDEFINED_MEMBER
        + member.replace("1\n", "!<tag:yaml.org,2002:int> 5\n")
        + "z: 2\n"
    )
    assert (
        yamlrocks.load(tmp_path / "root.yaml", option=RT_INC | option).to_dict()
        == expected
    )


class _NeverEqual(str):
    """A string that is equal to nothing, so a lookup of it never matches."""

    __hash__ = str.__hash__

    def __eq__(self, other: object) -> bool:
        """Say no to everything, itself included."""
        return False


def test_a_never_equal_key_that_reads_as_a_members_key_takes_its_handles(tmp_path):
    """A `str` subclass Python never matches still lands on the member's key, under its %TAG."""
    files = {
        "root.yaml": "all: !include_dir_merge_named d\n",
        "d/one.yaml": REDEFINED_MEMBER + "k: 1\nz: 2\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["all"][_NeverEqual("k")] = yamlrocks.YAMLRocksScalar(
        "5", tag="!!int", style="plain"
    )
    expected = doc.to_dict()

    assert doc.save()
    assert _read_files(tmp_path, files)["d/one.yaml"] == (
        REDEFINED_MEMBER + "k: !<tag:yaml.org,2002:int> 5\nz: 2\n"
    )
    assert yamlrocks.load(tmp_path / "root.yaml", option=RT_INC).to_dict() == expected


@pytest.mark.parametrize("redefined", ["d/one.yaml", "d/two.yaml"])
def test_a_key_two_merged_members_hold_is_written_in_the_last(tmp_path, redefined):
    """The member whose value a merged directory reads is the one written, under its own %TAG."""
    files = {
        "root.yaml": "all: !include_dir_merge_named d\n",
        "d/one.yaml": "k: 1\n",
        "d/two.yaml": "k: 2\n",
    }
    files[redefined] = REDEFINED_MEMBER + files[redefined]
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["all"][yamlrocks.YAMLRocksScalar("k")] = yamlrocks.YAMLRocksScalar(
        "5", tag="!!int", style="plain"
    )
    expected = doc.to_dict()

    assert doc.save()
    written = _read_files(tmp_path, files)
    assert written["d/one.yaml"] == files["d/one.yaml"]
    assert written["d/two.yaml"].endswith(
        "k: !<tag:yaml.org,2002:int> 5\n"
        if redefined == "d/two.yaml"
        else "k: !!int 5\n"
    )
    assert (
        yamlrocks.load(tmp_path / "root.yaml", option=RT_INC).to_dict()
        == expected
        == {"all": {"k": 5}}
    )


def test_a_block_scalar_assigned_to_a_key_of_a_merged_flow_member(tmp_path):
    """A key of a `_merge_named` file written as a flow mapping takes no block scalar."""
    files = {
        "root.yaml": "all: !include_dir_merge_named d\n",
        "d/one.yaml": "{k: abc}\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    with pytest.raises(ValueError, match="inside a flow collection"):
        doc["all"]["k"] = yamlrocks.YAMLRocksScalar("x", style="literal")
    assert doc.save() == []


@pytest.mark.parametrize(
    ("leaf", "edit", "written"),
    [
        pytest.param(
            "k: 5\n",
            lambda doc: setattr(doc.node["all"]["k"], "tag", "!!int"),
            "k: !!int 5\n",
            id="core-tag",
        ),
        pytest.param(
            "%TAG !e! tag:e,2000:\n---\nk: 5\n",
            lambda doc: setattr(doc.node["all"]["k"], "tag", "!e!x"),
            "%TAG !e! tag:e,2000:\n---\nk: !e!x 5\n",
            id="leaf-handle",
        ),
    ],
)
def test_a_tag_in_a_merged_member_that_includes_its_root(tmp_path, leaf, edit, written):
    """A `_merge_named` file whose root is an `!include` has its entries tagged by the leaf's %TAG."""
    files = {
        "root.yaml": "all: !include_dir_merge_named d\n",
        "d/one.yaml": REDEFINED_MEMBER + "!include ../leaf.yaml\n",
        "leaf.yaml": leaf,
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    edit(doc)
    expected = doc.to_dict()

    assert doc.save()
    assert _read_files(tmp_path, files)["leaf.yaml"] == written
    assert yamlrocks.load(tmp_path / "root.yaml", option=RT_INC).to_dict() == expected


def test_a_block_style_in_a_merged_member_that_includes_a_flow_root(tmp_path):
    """The entries of a `_merge_named` file whose root includes a flow mapping take no block style."""
    files = {
        "root.yaml": "all: !include_dir_merge_named d\n",
        "d/one.yaml": "!include ../leaf.yaml\n",
        "leaf.yaml": "{k: abc}\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    with pytest.raises(ValueError, match="inside a flow collection"):
        doc.node["all"]["k"].style = "literal"


YES_TWICE = yamlrocks.YAMLRocksMapping(
    [
        (yamlrocks.YAMLRocksScalar("yes", style="plain"), 1),
        (yamlrocks.YAMLRocksScalar("yes", style="double"), 2),
    ]
)


@pytest.mark.parametrize(
    ("root", "member", "option"),
    [
        pytest.param(
            "%YAML 1.1\n---\nm: !include m.yaml\n", "a: 1\n", 0, id="1.1-root"
        ),
        pytest.param(
            "m: !include m.yaml\n",
            "%YAML 1.2\n---\na: 1\n",
            yamlrocks.OPT_YAML_1_1,
            id="1.1-options",
        ),
        pytest.param(
            "m: !include m.yaml\n", "%YAML 1.1\n---\na: 1\n", 0, id="1.1-member"
        ),
    ],
)
@pytest.mark.parametrize(
    "value", [YES_TWICE, {"n": YES_TWICE}], ids=["mapping", "nested-mapping"]
)
def test_a_mapping_whose_keys_read_as_one_in_either_schema_is_refused(
    tmp_path, root, member, option, value
):
    """Keys that are two under one YAML version and one under the other are refused."""
    _write_files(tmp_path, {"root.yaml": root, "m.yaml": member})
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC | option)

    with pytest.raises(ValueError, match="read as the same key"):
        doc["m"]["x"] = value
    assert doc.save() == []


@pytest.mark.parametrize(
    ("edit"),
    [
        pytest.param(
            lambda mapping: mapping.__setitem__(
                yamlrocks.YAMLRocksScalar("yes", style="double"), 2
            ),
            id="assigned",
        ),
        pytest.param(lambda mapping: mapping.__setitem__("yes", 2), id="assigned-str"),
        pytest.param(
            lambda mapping: mapping.insert(
                yamlrocks.YAMLRocksScalar("yes", style="double"), 2, before="b"
            ),
            id="inserted",
        ),
    ],
)
def test_a_key_the_included_file_alone_reads_as_one_it_has_is_refused(tmp_path, edit):
    """A key new to a 1.1 document but present in the 1.2 file it lands in is refused."""
    files = {
        "root.yaml": "%YAML 1.1\n---\nm: !include m.yaml\n",
        "m.yaml": "yes: 1\nb: 2\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    with pytest.raises(ValueError, match=r"reads on its own under YAML 1\.2"):
        edit(doc["m"])
    assert doc.to_dict() == {"m": {True: 1, "b": 2}}
    assert doc.save() == []


def test_a_key_that_is_new_under_both_schemas_is_still_added(tmp_path):
    """A 1.1 file holding a bool `yes` takes a string `"yes"` beside it."""
    files = {
        "root.yaml": "%YAML 1.1\n---\nm: !include m.yaml\n",
        "m.yaml": "%YAML 1.1\n---\nyes: 1\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["m"][yamlrocks.YAMLRocksScalar("yes", style="double")] = 2

    assert doc.save()
    assert (
        _read_files(tmp_path, files)["m.yaml"] == '%YAML 1.1\n---\nyes: 1\n"yes": 2\n'
    )
    assert yamlrocks.load(tmp_path / "m.yaml") == {True: 1, "yes": 2}


def _leaf_setup(tmp_path, root_version, leaf):
    """Write a root of `root_version` that includes `leaf.yaml`, and load it."""
    files = {
        "root.yaml": f"%YAML {root_version}\n---\nm: !include leaf.yaml\n",
        "leaf.yaml": leaf,
    }
    _write_files(tmp_path, files)
    return files, yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)


@pytest.mark.parametrize(
    ("root_version", "leaf", "key", "name", "value"),
    [
        pytest.param(
            "1.1", '%YAML 1.2\n---\nx: "0o17"\n', "x", "style", "plain", id="octal"
        ),
        pytest.param(
            "1.1", '%YAML 1.2\n---\nx: "1e3"\n', "x", "style", "plain", id="exponent"
        ),
        pytest.param(
            "1.1", "%YAML 1.2\n---\nk: yes\n", "k", "tag", "!!bool", id="bool-tag"
        ),
        pytest.param(
            "1.2", "%YAML 1.1\n---\nk: yes\n", "k", "style", "double", id="1.1-leaf"
        ),
    ],
)
def test_a_tag_or_style_is_checked_as_the_included_file_reads_alone(
    tmp_path, root_version, leaf, key, name, value
):
    """A tag or style the included file would read as another value on its own is refused."""
    _, doc = _leaf_setup(tmp_path, root_version, leaf)

    with pytest.raises(
        ValueError, match=r"does not read as|would read as another value"
    ):
        setattr(doc.node["m"][key], name, value)
    assert doc.save() == []


@pytest.mark.parametrize(
    ("root_version", "leaf"),
    [
        pytest.param("1.2", "%YAML 1.1\n---\nk: !!str yes\n", id="1.1-leaf"),
        pytest.param("1.1", "%YAML 1.2\n---\nk: !t 0o17\n", id="1.2-leaf"),
    ],
)
def test_a_tag_whose_text_reads_apart_untagged_stays(tmp_path, root_version, leaf):
    """A tag is not taken off a text the document and the file alone would read apart."""
    _, doc = _leaf_setup(tmp_path, root_version, leaf)

    with pytest.raises(ValueError, match="reads as another value in the file"):
        doc.node["m"]["k"].tag = None
    assert doc.save() == []


def test_a_tag_on_an_assigned_text_stays_where_readers_differ(tmp_path):
    """An assigned `!!str yes` keeps its tag: the untagged text it replaced says nothing."""
    files, doc = _leaf_setup(tmp_path, "1.1", "%YAML 1.2\n---\nx: abc\n")
    doc["m"]["x"] = yamlrocks.YAMLRocksScalar("yes", tag="!!str", style="plain")

    with pytest.raises(ValueError, match="reads as another value in the file"):
        doc.node["m"]["x"].tag = None
    doc.save()
    assert _read_files(tmp_path, files)["leaf.yaml"] == "%YAML 1.2\n---\nx: !!str yes\n"


def test_a_tag_set_on_an_untagged_text_can_be_taken_off_again(tmp_path):
    """Taking a tag set since off again goes back to the text the file wrote."""
    files, doc = _leaf_setup(tmp_path, "1.2", "%YAML 1.1\n---\nk: yes\n")
    node = doc.node["m"]["k"]
    node.tag = "!t"
    node.tag = None

    assert doc.save() == []
    assert _read_files(tmp_path, files)["leaf.yaml"] == "%YAML 1.1\n---\nk: yes\n"


def test_a_bool_tag_on_a_bool_both_readers_agree_on_is_taken(tmp_path):
    """`!!bool` on `true` reads as the same bool to the document and the file alone."""
    files, doc = _leaf_setup(tmp_path, "1.1", "%YAML 1.2\n---\nk: true\n")
    doc.node["m"]["k"].tag = "!!bool"

    assert doc.save()
    assert (
        _read_files(tmp_path, files)["leaf.yaml"] == "%YAML 1.2\n---\nk: !!bool true\n"
    )
    assert yamlrocks.load(tmp_path / "leaf.yaml") == {"k": True}


@pytest.mark.parametrize(
    "value",
    [
        pytest.param(
            yamlrocks.YAMLRocksScalar("yes", tag="!!bool", style="plain"), id="scalar"
        ),
        pytest.param(
            yamlrocks.YAMLRocksTag(
                "!!bool", yamlrocks.YAMLRocksScalar("yes", style="plain")
            ),
            id="tag",
        ),
    ],
)
def test_a_value_object_tag_is_checked_as_the_included_file_reads_alone(
    tmp_path, value
):
    """A value object's `!!bool yes` reads as a string to a 1.2 document: refused."""
    _, doc = _leaf_setup(tmp_path, "1.2", "%YAML 1.1\n---\nk: 1\n")

    with pytest.raises(ValueError, match="does not read as !!bool"):
        doc["m"]["k"] = value
    assert doc.save() == []


def test_a_value_object_bool_tag_both_readers_agree_on_is_taken(tmp_path):
    """A value object's `!!bool true` goes into a file of the other YAML version."""
    _, doc = _leaf_setup(tmp_path, "1.2", "%YAML 1.1\n---\nk: 1\n")
    doc["m"]["k"] = yamlrocks.YAMLRocksScalar("true", tag="!!bool", style="plain")

    assert doc.save()
    assert yamlrocks.load(tmp_path / "leaf.yaml") == {"k": True}


def test_keys_are_checked_in_the_member_they_land_in(tmp_path):
    """A 1.2 member elsewhere in the directory does not refuse keys a 1.1 member tells apart."""
    files = {
        "root.yaml": "%YAML 1.1\n---\nall: !include_dir_merge_named d\n",
        "d/a.yaml": "%YAML 1.1\n---\nx: 1\n",
        "d/b.yaml": "%YAML 1.2\n---\nz: 2\n",
    }
    _write_files(tmp_path, files)
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)
    doc["all"]["x"] = YES_TWICE
    expected = doc.to_dict()

    assert doc.save()
    assert yamlrocks.load(tmp_path / "d/a.yaml") == {"x": {True: 1, "yes": 2}}
    assert yamlrocks.load(tmp_path / "root.yaml", option=RT_INC).to_dict() == expected

    with pytest.raises(ValueError, match="read as the same key"):
        doc["all"]["z"] = YES_TWICE


def test_a_directive_replaced_by_value_goes_by_the_file_it_is_written_in(tmp_path):
    """Replacing an `!include` through `.value` checks keys under the including file."""
    files, doc = _leaf_setup(tmp_path, "1.1", "%YAML 1.2\n---\na: 1\n")
    doc.node["m"].value = YES_TWICE

    assert doc.save()
    assert _read_files(tmp_path, files)["root.yaml"] == (
        '%YAML 1.1\n---\nm:\n  yes: 1\n  "yes": 2\n'
    )


@pytest.mark.parametrize("value", [{}, []], ids=["mapping", "sequence"])
def test_an_empty_collection_replacing_a_commented_directive_keeps_the_comment(
    tmp_path, value
):
    """A directive below comment lines, replaced by an empty collection, leaves them in place."""
    _write_files(
        tmp_path,
        {
            "root.yaml": "a:\n  # below\n  !include leaf.yaml\nb: 1\n",
            "leaf.yaml": "k: 1\n",
        },
    )
    doc = yamlrocks.load(tmp_path / "root.yaml", option=RT_INC)

    doc["a"] = value

    flow = "{}" if value == {} else "[]"
    assert reemit.emit_both_ways(doc).decode() == f"a:\n  # below\n  {flow}\nb: 1\n"
