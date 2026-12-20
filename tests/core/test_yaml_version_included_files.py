"""Included content is upgraded under the schema of the document including it."""

from __future__ import annotations

import itertools

import pytest

import yamlrocks

UPGRADE = yamlrocks.OPT_INCLUDES | yamlrocks.OPT_UPGRADE_1_1
# A load that reads as the upgrade does, without upgrading: only a round-trip
# document is upgraded.
READ_AS_1_1 = yamlrocks.OPT_INCLUDES | yamlrocks.OPT_YAML_1_1

# What the parent and the file under test declare: nothing, or a version.
DIRECTIVES = {
    "none": b"",
    "1.1": b"%YAML 1.1\n---\n",
    "1.2": b"%YAML 1.2\n---\n",
}

# How the root reaches the file under test, `leaf.yaml` or `d/leaf.yaml`, and
# whether that file holds a mapping or a sequence. `{parent}` is the root's
# directive. The files around the leaf declare nothing, except the outer
# file of the nested directory include, which declares 1.1.
KINDS = {
    "include": ({"root.yaml": b"{parent}v: !include leaf.yaml\n"}, "leaf.yaml", "map"),
    "chained include": (
        {
            "root.yaml": b"{parent}v: !include mid.yaml\n",
            "mid.yaml": b"!include leaf.yaml\n",
        },
        "leaf.yaml",
        "map",
    ),
    "dir_named": (
        {"root.yaml": b"{parent}v: !include_dir_named d\n"},
        "d/leaf.yaml",
        "map",
    ),
    "dir_list": (
        {"root.yaml": b"{parent}v: !include_dir_list d\n"},
        "d/leaf.yaml",
        "map",
    ),
    "dir_merge_named": (
        {"root.yaml": b"{parent}v: !include_dir_merge_named d\n"},
        "d/leaf.yaml",
        "map",
    ),
    "dir_merge_list": (
        {"root.yaml": b"{parent}v: !include_dir_merge_list d\n"},
        "d/leaf.yaml",
        "seq",
    ),
    "nested dir_merge_list": (
        {
            "root.yaml": b"{parent}v: !include_dir_merge_list outer\n",
            "outer/m.yaml": b"%YAML 1.1\n---\n!include_dir_merge_list ../d\n",
        },
        "d/leaf.yaml",
        "seq",
    ),
}

BODIES = {"map": (b"b: yes\n", b"b: true\n"), "seq": (b"- yes\n", b"- true\n")}


def _cases():
    """Every parent directive, leaf directive and include kind."""
    for parent, leaf, kind in itertools.product(DIRECTIVES, DIRECTIVES, KINDS):
        yield pytest.param(parent, leaf, kind, id=f"parent {parent}-leaf {leaf}-{kind}")
    # A file opened with `---` but no directive is a stream all the same.
    for parent in DIRECTIVES:
        yield pytest.param(
            parent, "---", "include", id=f"parent {parent}-leaf ----include"
        )


@pytest.mark.parametrize(("parent", "leaf", "kind"), list(_cases()))
def test_included_content_is_upgraded_under_the_including_schema(
    tmp_path, parent, leaf, kind
):
    """Included content upgrades as the parent reads it, restamped to match."""
    files, leaf_path, shape = KINDS[kind]
    original, upgraded_body = BODIES[shape]
    header = b"---\n" if leaf == "---" else DIRECTIVES[leaf]

    written = {}
    for relative, text in files.items():
        written[relative] = text.replace(b"{parent}", DIRECTIVES[parent])
    written[leaf_path] = header + original
    for relative, text in written.items():
        path = tmp_path / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(text)
    root = str(tmp_path / "root.yaml")

    doc = yamlrocks.load(root, option=yamlrocks.OPT_ROUND_TRIP | UPGRADE)

    # The upgrade and the reads agree on what the included content holds.
    upgraded = doc.to_dict()
    assert yamlrocks.load(root, option=READ_AS_1_1) == upgraded
    annotated = yamlrocks.OPT_ANNOTATED | READ_AS_1_1
    assert yamlrocks.load(root, option=annotated) == upgraded

    doc.save()

    # The parent reads its includes under its own directive, or as 1.1
    # without one, and the upgrade follows: only 1.1 content is upgraded.
    is_upgraded = parent != "1.2"
    for relative, text in written.items():
        if relative == "root.yaml":
            continue
        expected = text
        if is_upgraded:
            # A file is declared 1.2 only once its content was upgraded.
            expected = expected.replace(b"%YAML 1.1", b"%YAML 1.2")
            expected = expected.replace(original, upgraded_body)
        assert (tmp_path / relative).read_bytes() == expected

    # Reading it again gives what the upgrade held.
    assert yamlrocks.load(root, option=READ_AS_1_1) == upgraded


def _upgrade_and_save(root):
    """Load `root` upgraded from 1.1 with its includes, save it, return paths."""
    return yamlrocks.load(str(root), option=yamlrocks.OPT_ROUND_TRIP | UPGRADE).save()


@pytest.mark.parametrize("value", ["1:20", "yes"])
def test_a_value_written_into_an_included_file_is_quoted_for_that_file(tmp_path, value):
    """An edit in a 1.1 file included from a 1.2 document reads back as written."""
    root = tmp_path / "root.yaml"
    child = tmp_path / "child.yaml"
    root.write_bytes(
        b"%YAML 1.1\n---\na: 1\n...\n%YAML 1.2\n---\nextra: !include child.yaml\n"
    )
    child.write_bytes(b"%YAML 1.1\n---\nmode: 1\n")
    option = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES
    doc = yamlrocks.load(str(root), option=option)

    # `1:20` is the 1.1 integer 80 and `yes` the 1.1 true, so the file,
    # which reads as 1.1 on its own, needs them quoted.
    doc[1]["extra"]["mode"] = value
    doc.save()

    assert child.read_bytes() == f'%YAML 1.1\n---\nmode: "{value}"\n'.encode()
    assert doc.to_dict()[1] == {"extra": {"mode": value}}
    assert yamlrocks.load(str(root), option=option).to_dict()[1] == {
        "extra": {"mode": value}
    }
    assert yamlrocks.loads(child.read_bytes()) == {"mode": value}


@pytest.mark.parametrize("bom", [b"", "\ufeff".encode()], ids=["plain", "bom"])
def test_upgrade_restamps_an_included_file_without_a_root(tmp_path, bom):
    """An included file of only directives and markers is restamped too."""
    root = tmp_path / "root.yaml"
    child = tmp_path / "child.yaml"
    root.write_bytes(b"%YAML 1.2\n---\nv: !include child.yaml\n")
    child.write_bytes(bom + b"%YAML 1.1 # keep\n---\n...\n%YAML 1.1\n---\n")

    assert _upgrade_and_save(root) == [str(child)]
    assert child.read_bytes() == bom + b"%YAML 1.2 # keep\n---\n...\n%YAML 1.2\n---\n"


def test_upgrade_keeps_a_big_octal_an_integer_in_an_unstamped_file(tmp_path):
    """A big octal is written in hex, which both versions read as that integer."""
    root = tmp_path / "root.yaml"
    child = tmp_path / "child.yaml"
    root.write_bytes(b"v: !include child.yaml\n")
    child.write_bytes(b"---\nsize: 07777777777777777777777\n")
    value = int("7777777777777777777777", 8)

    # The file declares no version, so every load reads it as 1.1 again.
    for _ in range(2):
        _upgrade_and_save(root)
        saved = child.read_bytes()
        assert saved == b"---\nsize: 0x3ffffffffffffffff\n"
        assert yamlrocks.loads(saved, option=yamlrocks.OPT_YAML_1_1) == {"size": value}
        assert yamlrocks.loads(saved) == {"size": value}


def test_a_save_that_cannot_write_the_root_writes_nothing(tmp_path):
    """Without a destination for a changed root, `save()` writes no included file either."""
    child = tmp_path / "child.yaml"
    child.write_bytes(b"flag: yes\n")
    doc = yamlrocks.loads(
        b"a: 1\n---\nv: !include child.yaml\n",
        option=yamlrocks.OPT_ROUND_TRIP | UPGRADE,
        include_dir=tmp_path,
    )

    with pytest.raises(ValueError, match="needs a path"):
        doc.save()
    assert child.read_bytes() == b"flag: yes\n"
