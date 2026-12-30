"""YAML 1.1 to 1.2 upgrade (``yamlrocks.upgrade`` / ``OPT_UPGRADE_1_1``)."""

from __future__ import annotations

import os

import pytest

import yamlrocks

# upgrade() stamps a `%YAML 1.2` version directive so the result declares itself
# as upgraded and is read back as 1.2 (not re-coerced under OPT_UPGRADE_1_1).
STAMP = b"%YAML 1.2\n---\n"


def test_upgrade_booleans():
    """upgrade() converts 1.1 yes/no/on/off scalars to true/false."""
    out = yamlrocks.upgrade(b"a: yes\nb: no\nc: on\nd: off\n")
    assert out == STAMP + b"a: true\nb: false\nc: true\nd: false\n"


def test_upgrade_octal():
    """upgrade() converts 1.1 leading-zero octals to decimal integers."""
    assert yamlrocks.upgrade(b"perms: 0777\n") == STAMP + b"perms: 511\n"


def test_upgrade_leaves_12_values_untouched():
    """upgrade() leaves values already valid in 1.2 unchanged (but stamps it)."""
    src = b"a: true\nb: 42\nc: hello\nd: 3.14\n"
    assert yamlrocks.upgrade(src) == STAMP + src


def test_upgrade_preserves_comments():
    """upgrade() keeps header and inline comments while converting values."""
    src = b"# header\nenabled: yes  # inline\nname: app\n"
    out = yamlrocks.upgrade(src).decode()
    assert "# header" in out
    assert "# inline" in out
    assert "enabled: true" in out
    assert "name: app" in out


def test_upgrade_preserves_unchanged_values():
    """upgrade() preserves unchanged values and comments when re-emitting."""
    # Once a scalar is upgraded the document is re-emitted, so spacing may be
    # normalized, but unchanged values and comments are preserved.
    src = b"untouched: spaced_value  # keep me\nflag: yes\n"
    out = yamlrocks.upgrade(src).decode()
    assert "untouched: spaced_value" in out
    assert "# keep me" in out
    assert "flag: true" in out


def test_upgrade_unchanged_document_only_gains_the_stamp():
    """A pure 1.2 document keeps its content verbatim, gaining only the stamp."""
    # No scalar needs changing, so the body is preserved exactly; upgrade only
    # prepends the `%YAML 1.2` declaration.
    src = b"a: 1\nb:    2   # spaced\nc: hello\n"
    assert yamlrocks.upgrade(src) == STAMP + src


def test_upgrade_nested():
    """upgrade() converts 1.1 booleans nested in mappings and sequences."""
    src = b"outer:\n  inner: off\n  list:\n    - yes\n    - no\n"
    out = yamlrocks.upgrade(src)
    assert yamlrocks.loads(out) == {"outer": {"inner": False, "list": [True, False]}}


def test_upgrade_without_comments_reformats():
    """upgrade(preserve_comments=False) still converts 1.1 booleans."""
    out = yamlrocks.upgrade(b"a: yes\nb: no\n", preserve_comments=False)
    assert yamlrocks.loads(out) == {"a": True, "b": False}


def test_upgrade_round_trips_to_valid_12():
    """upgrade() output parses as real booleans under the 1.2 loader."""
    # After upgrade, the default (1.2) loader sees real booleans.
    out = yamlrocks.upgrade(b"enabled: yes\n")
    assert yamlrocks.loads(out) == {"enabled": True}


def test_opt_upgrade_via_loads():
    """OPT_UPGRADE_1_1 applies the 1.1 upgrade during loads()."""
    doc = yamlrocks.loads(
        b"x: yes\n", option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_UPGRADE_1_1
    )
    assert doc.to_yaml() == STAMP + b"x: true\n"


def test_upgrade_single_letter_booleans():
    """upgrade() converts single-letter 1.1 y/n booleans to true/false."""
    out = yamlrocks.upgrade(b"a: y\nb: n\n")
    assert out == STAMP + b"a: true\nb: false\n"


def test_upgrade_hex_left_unchanged():
    """upgrade() leaves hex integers alone since 1.2 also reads them as ints."""
    # 0xFF is integer 255 in both 1.1 and 1.2, so no rewrite is needed.
    assert yamlrocks.upgrade(b"x: 0xFF\n") == STAMP + b"x: 0xFF\n"


def test_upgrade_binary_to_decimal():
    """upgrade() rewrites binary integers to canonical decimal."""
    assert yamlrocks.upgrade(b"x: 0b1010\n") == STAMP + b"x: 10\n"


def test_upgrade_sexagesimal_to_decimal():
    """upgrade() rewrites a base-60 integer to its decimal value."""
    assert yamlrocks.upgrade(b"x: 1:30\n") == STAMP + b"x: 90\n"


def test_upgrade_quoted_scalar_untouched():
    """upgrade() leaves quoted scalars alone since they are always strings."""
    src = b'x: "yes"\n'
    assert yamlrocks.upgrade(src) == STAMP + src


def test_upgrade_float_gets_canonical_form():
    """upgrade() rewrites a 1.1 sexagesimal float to a canonical 1.2 float."""
    # 1:30.5 is a YAML 1.1 sexagesimal float; 1.2 has no such form.
    out = yamlrocks.upgrade(b"x: 1:30.5\n")
    assert yamlrocks.loads(out) == {"x": 90.5}


# -- The %YAML version directive: detection, honoring, and the upgrade round-trip


def test_yaml_version_detects_declared_version():
    """yaml_version() reports the document's declared %YAML version, or None."""
    assert yamlrocks.yaml_version(b"%YAML 1.1\n---\nx: 1\n") == "1.1"
    assert yamlrocks.yaml_version(b"%YAML 1.2\n---\nx: 1\n") == "1.2"
    assert yamlrocks.yaml_version(b"x: 1\n") is None


def test_directive_overrides_the_flag():
    """A document's %YAML directive selects the schema, overriding the flags."""
    # %YAML 1.2 wins even when the caller asks for 1.1.
    src_12 = b"%YAML 1.2\n---\nx: yes\n"
    assert yamlrocks.loads(src_12, option=yamlrocks.OPT_YAML_1_1) == {"x": "yes"}
    upgrading = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_UPGRADE_1_1
    assert yamlrocks.loads(src_12, option=upgrading).to_dict() == {"x": "yes"}
    # %YAML 1.1 wins even in the default 1.2 mode.
    assert yamlrocks.loads(b"%YAML 1.1\n---\nx: yes\n") == {"x": True}


def test_no_directive_keeps_flag_behavior():
    """Without a directive the flags still decide the schema."""
    assert yamlrocks.loads(b"x: yes\n") == {"x": "yes"}
    assert yamlrocks.loads(b"x: yes\n", option=yamlrocks.OPT_YAML_1_1) == {"x": True}


def test_upgrade_stamps_version_directive():
    """upgrade() prepends a %YAML 1.2 directive declaring the result."""
    out = yamlrocks.upgrade(b"enabled: yes\n")
    assert out.startswith(b"%YAML 1.2\n---\n")
    assert yamlrocks.yaml_version(out) == "1.2"


def test_upgrade_is_idempotent():
    """Upgrading an already-stamped document does not add a second directive."""
    once = yamlrocks.upgrade(b"# c\nenabled: yes\nmask: 0777\n")
    assert yamlrocks.upgrade(once) == once


def test_stamped_file_is_safe_under_persistent_upgrade_mode():
    """A stamped file is read as 1.2 under OPT_UPGRADE_1_1, not re-coerced.

    This is the migration guarantee: once a file is upgraded and stamped, a
    later value the user writes that *looks* like a 1.1 boolean stays a string.
    """
    upgraded = yamlrocks.upgrade(b"enabled: yes\n")
    edited = upgraded + b"note: yes\n"
    doc = yamlrocks.loads(
        edited, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_UPGRADE_1_1
    )
    assert doc.to_dict() == {"enabled": True, "note": "yes"}


def test_roundtrip_upgrade_save_stamps(tmp_path):
    """A round-trip OPT_UPGRADE_1_1 document stamps the file it writes back."""
    path = tmp_path / "config.yaml"
    path.write_bytes(b"# device\nenabled: yes  # was on\n")
    doc = yamlrocks.load(
        str(path), option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_UPGRADE_1_1
    )
    doc.save()
    written = path.read_bytes()
    assert written.startswith(b"%YAML 1.2\n---\n")
    # The inline comment keeps its original two-space alignment padding.
    assert b"enabled: true  # was on" in written


def test_upgrade_keeps_tag_directive_in_scope():
    """upgrade() stamps `%YAML 1.2` ahead of a `%TAG`, keeping the handle valid.

    The version directive must precede the `%TAG`, not displace it after a
    document start, or the named handle would no longer resolve on reload.
    """
    src = b"%TAG !e! tag:example.com,2020:\n---\nv: !e!foo old\n"
    out = yamlrocks.upgrade(src)
    assert out == (b"%YAML 1.2\n%TAG !e! tag:example.com,2020:\n---\nv: !e!foo old\n")
    # The result reloads: the handle is still defined for the document.
    assert yamlrocks.loads(out) == {"v": "old"}


def test_upgrade_replaces_declared_version_before_tag_directive():
    """A declared `%YAML 1.1` is replaced by 1.2 while `%TAG` stays in place."""
    src = b"%YAML 1.1\n%TAG !e! tag:x:\n---\nv: !e!foo 1\n"
    out = yamlrocks.upgrade(src)
    assert out == b"%YAML 1.2\n%TAG !e! tag:x:\n---\nv: !e!foo 1\n"
    assert yamlrocks.loads(out) == {"v": "1"}


def test_upgrade_keeps_a_multiline_plain_scalar_loadable():
    """upgrade() replays an untouched multi-line plain scalar as written."""
    out = yamlrocks.upgrade(b"a: yes\nb: text\n\n  ...\nc: 3\n")
    assert out == STAMP + b"a: true\nb: text\n\n  ...\nc: 3\n"
    assert yamlrocks.loads(out) == {"a": True, "b": "text\n...", "c": 3}


def test_upgrade_keeps_a_multiline_single_quoted_scalar_loadable():
    """upgrade() replays an untouched multi-line single-quoted scalar as written."""
    out = yamlrocks.upgrade(b"a: yes\nr:\n  - 'a\n\n    b'\n")
    assert out == STAMP + b"a: true\nr:\n  - 'a\n\n    b'\n"
    assert yamlrocks.loads(out) == {"a": True, "r": ["a\nb"]}


def test_upgrade_rewrites_a_quoted_scalar_that_a_tag_types():
    """A quoted scalar under an explicit tag keeps its 1.1 value after the upgrade."""
    for src in (
        b"%YAML 1.1\n---\na: !!bool 'yes'\n",
        b"%YAML 1.1\n%TAG !e! tag:yaml.org,2002:\n---\na: !e!bool 'yes'\n",
    ):
        doc = yamlrocks.loads(
            src, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_UPGRADE_1_1
        )
        out = doc.to_yaml()

        assert out.startswith(b"%YAML 1.2\n")
        assert yamlrocks.loads(out) == yamlrocks.loads(src) == {"a": True}


def test_upgrade_leaves_an_untagged_quoted_scalar_alone():
    """A quoted scalar without a tag is a string in both schemas and is not rewritten."""
    src = b"%YAML 1.1\n---\na: 'yes'\nb: !!str 'yes'\n"
    doc = yamlrocks.loads(
        src, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_UPGRADE_1_1
    )

    assert doc.to_yaml() == b"%YAML 1.2\n---\na: 'yes'\nb: !!str 'yes'\n"


@pytest.mark.parametrize(
    ("src", "expected"),
    [
        pytest.param('d: !!int "0o17"\n', 'd: !!str "0o17"\n', id="quoted"),
        pytest.param("d: !!int 0o17\n", "d: !!str 0o17\n", id="plain"),
        pytest.param(
            "d: !<tag:yaml.org,2002:int> 0o17\n",
            "d: !<tag:yaml.org,2002:str> 0o17\n",
            id="verbatim",
        ),
        pytest.param("!!int 0o17 : a\n", "!!str 0o17 : a\n", id="key"),
    ],
)
def test_upgrade_keeps_a_tagged_string_a_string(src, expected):
    """A core-tagged scalar that 1.1 reads as a string keeps that string, under !!str."""
    source = f"%YAML 1.1\n---\n{src}".encode()

    out = yamlrocks.upgrade(source)

    assert out == f"%YAML 1.2\n---\n{expected}".encode()
    assert yamlrocks.loads(out) == yamlrocks.loads(source)


def test_upgrade_spells_a_handle_tagged_string_verbatim():
    """A string under a %TAG handle for the core types goes to the verbatim !!str."""
    source = b"%YAML 1.1\n%TAG !e! tag:yaml.org,2002:\n---\nd: !e!int 0o17\n"

    out = yamlrocks.upgrade(source)

    assert out == (
        b"%YAML 1.2\n%TAG !e! tag:yaml.org,2002:\n---\n"
        b"d: !<tag:yaml.org,2002:str> 0o17\n"
    )
    assert yamlrocks.loads(out) == yamlrocks.loads(source) == {"d": "0o17"}


@pytest.mark.parametrize(
    "tag", ["!!int", "!!float", "!!bool", "!!null", "!<tag:yaml.org,2002:int>"]
)
@pytest.mark.parametrize(
    "value",
    [
        "0o17",
        '"0o17"',
        "-0o17",
        "017",
        "0b101",
        "1_000",
        "1:30",
        "1_000.5",
        "0x1F",
        "yes",
        "'yes'",
        "y",
        "TRUE",
        "~",
        "1e3",
        ".inf",
        "0o777777777777777777777777",
    ],
)
def test_upgrade_keeps_every_core_tagged_value(tag, value):
    """A core-tagged scalar reads the same after the upgrade as under 1.1."""
    source = f"%YAML 1.1\n---\nd: {tag} {value}\n".encode()
    expected = yamlrocks.loads(source)

    out = yamlrocks.upgrade(source)
    got = yamlrocks.loads(out)

    assert got == expected
    assert type(got["d"]) is type(expected["d"])


# A file a directory include read, before and after the upgrade, and a file in
# the same directory the upgrade leaves alone. `_merge_list` merges sequences.
DIRECTORY_MEMBERS = {
    "!include_dir_named": ("# one\nx: yes\n", "# one\nx: true\n", "z: 1\n"),
    "!include_dir_list": ("# one\nx: yes\n", "# one\nx: true\n", "z: 1\n"),
    "!include_dir_merge_named": ("# one\nx: yes\n", "# one\nx: true\n", "z: 1\n"),
    "!include_dir_merge_list": ("# one\n- yes\n", "# one\n- true\n", "- 1\n"),
}


def _write_directory(tmp_path, tag, member, other):
    (tmp_path / "d").mkdir()
    # Bytes, so the text is the same on every platform.
    (tmp_path / "root.yaml").write_bytes(f"a: {tag} d\n".encode())
    (tmp_path / "d" / "one.yaml").write_bytes(member.encode())
    (tmp_path / "d" / "two.yaml").write_bytes(other.encode())


@pytest.mark.parametrize("tag", DIRECTORY_MEMBERS)
def test_upgrade_writes_its_rewrites_into_directory_members(tmp_path, tag):
    """OPT_UPGRADE_1_1 rewrites a 1.1 scalar inside a directory include in its own file."""
    before, after, other = DIRECTORY_MEMBERS[tag]
    _write_directory(tmp_path, tag, before, other)
    option = (
        yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_UPGRADE_1_1
    )
    doc = yamlrocks.load(tmp_path / "root.yaml", option=option)

    changes = yamlrocks.dump_includes_map(doc)
    assert {
        os.path.basename(path): text.decode() for path, text in changes.items()
    } == {
        "one.yaml": after,
        "two.yaml": other,
    }

    written = {os.path.basename(path) for path in doc.save()}
    assert "one.yaml" in written
    assert "two.yaml" not in written
    assert (tmp_path / "d" / "one.yaml").read_bytes().decode() == after
    assert (tmp_path / "d" / "two.yaml").read_bytes().decode() == other


LENIENT_MEMBERS = {
    "!include_dir_named": ("values: [\n  'a'\n]\n", {"one": {"values": ["a"]}}),
    "!include_dir_list": ("values: [\n  'a'\n]\n", [{"values": ["a"]}]),
    "!include_dir_merge_named": ("values: [\n  'a'\n]\n", {"values": ["a"]}),
    "!include_dir_merge_list": ("- [\n  'a'\n]\n", [["a"]]),
}


@pytest.mark.parametrize("tag", LENIENT_MEMBERS)
def test_pyyaml_compat_upgrade_normalizes_a_lenient_directory_member(tmp_path, tag):
    """An upgrade rewrites a directory member only the lenient reader accepts."""
    lenient, expected = LENIENT_MEMBERS[tag]
    (tmp_path / "d").mkdir()
    (tmp_path / "root.yaml").write_bytes(f"a: {tag} d\n".encode())
    (tmp_path / "d" / "one.yaml").write_bytes(lenient.encode())
    option = (
        yamlrocks.OPT_PYYAML_COMPAT
        | yamlrocks.OPT_ROUND_TRIP
        | yamlrocks.OPT_INCLUDES
        | yamlrocks.OPT_UPGRADE_1_1
    )
    doc = yamlrocks.load(tmp_path / "root.yaml", option=option)

    assert {os.path.basename(path) for path in doc.save()} == {"one.yaml"}
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=yamlrocks.OPT_INCLUDES)
    assert reloaded == {"a": expected}


@pytest.mark.parametrize(
    "between",
    [
        {"d/f.yaml": "!include_dir_merge_named ../e\n"},
        {"d/f.yaml": "!include ../x.yaml\n", "x.yaml": "!include_dir_merge_named e\n"},
    ],
    ids=["directory", "include of a directory"],
)
def test_pyyaml_compat_upgrade_reaches_a_directory_behind_a_merged_member(
    tmp_path, between
):
    """An upgrade rewrites a lenient file of a directory behind a merged member."""
    files = {
        "root.yaml": "a: !include_dir_merge_named d\n",
        **between,
        "e/g.yaml": "values: [\n  'a'\n]\n",
    }
    for name, text in files.items():
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / name).write_bytes(text.encode())
    option = (
        yamlrocks.OPT_PYYAML_COMPAT
        | yamlrocks.OPT_ROUND_TRIP
        | yamlrocks.OPT_INCLUDES
        | yamlrocks.OPT_UPGRADE_1_1
    )
    doc = yamlrocks.load(tmp_path / "root.yaml", option=option)

    assert {os.path.basename(path) for path in doc.save()} == {"g.yaml"}
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=yamlrocks.OPT_INCLUDES)
    assert reloaded == {"a": {"values": ["a"]}}


LATER_DOCUMENT_ROOTS = {
    "include": ("a: !include f.yaml\n", "f.yaml"),
    "named": ("a: !include_dir_named d\n", "d/f.yaml"),
    "merge_named": ("a: !include_dir_merge_named d\n", "d/f.yaml"),
}


@pytest.mark.parametrize(
    ("later", "upgraded", "option"),
    [
        ("on: yes\n", "true: true\n", 0),
        (
            "values: [\n  'a'\n]\n",
            "values: [\n  'a'\n ]\n",
            yamlrocks.OPT_PYYAML_COMPAT,
        ),
    ],
    ids=["1.1 scalars", "lenient layout"],
)
@pytest.mark.parametrize("shape", LATER_DOCUMENT_ROOTS)
def test_upgrade_rewrites_a_later_document_of_an_included_file(
    tmp_path, shape, later, upgraded, option
):
    """The 1.1 upgrade rewrites a later document of an included file, which then reads strictly."""
    root, file = LATER_DOCUMENT_ROOTS[shape]
    (tmp_path / file).parent.mkdir(parents=True, exist_ok=True)
    (tmp_path / "root.yaml").write_bytes(root.encode())
    (tmp_path / file).write_bytes(f"z: 1\n---\n{later}".encode())
    option |= (
        yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_UPGRADE_1_1
    )
    doc = yamlrocks.load(tmp_path / "root.yaml", option=option)

    assert {os.path.basename(path) for path in doc.save()} == {"f.yaml"}
    written = (tmp_path / file).read_bytes()
    assert written == f"z: 1\n---\n{upgraded}".encode()
    assert len(yamlrocks.loads_all(written)) == 2


# A document the emitter would rebuild in a layout of its own: a flow sequence
# over several lines, padding inside a flow collection, a quoted scalar over
# two lines.
UNTOUCHED = "z: [\n  'a'\n  ]\nb: [ 1,   2 ]   # pad\nq: \"one\n  two\"\n"


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            f"a: yes\n---\n{UNTOUCHED}",
            f"a: true\n...\n%YAML 1.2\n---\n{UNTOUCHED}",
            id="after",
        ),
        pytest.param(
            f"{UNTOUCHED}---\na: yes\n",
            f"{UNTOUCHED}...\n%YAML 1.2\n---\na: true\n",
            id="before",
        ),
        pytest.param(
            f"a: yes\n# between\n...\n---\n{UNTOUCHED}...\n",
            f"a: true\n# between\n...\n%YAML 1.2\n---\n{UNTOUCHED}...\n",
            id="closed",
        ),
        pytest.param(
            f"a: yes\n...\n%YAML 1.1 # old\n---\n{UNTOUCHED}",
            f"a: true\n...\n%YAML 1.2 # old\n---\n{UNTOUCHED}",
            id="declared",
        ),
        pytest.param(
            f"a: yes\n...\n{UNTOUCHED}",
            f"a: true\n...\n%YAML 1.2\n---\n{UNTOUCHED}",
            id="bare",
        ),
        pytest.param(
            f"a: yes\n---\n# empty\n---\n{UNTOUCHED}",
            f"a: true\n...\n%YAML 1.2\n---\n# empty\n...\n%YAML 1.2\n---\n{UNTOUCHED}",
            id="empty-between",
        ),
    ],
)
def test_upgrade_keeps_the_documents_it_does_not_rewrite(source, expected):
    """A document of a stream that needs no rewrite keeps its bytes, apart from its stamp."""
    out = yamlrocks.upgrade(source)

    assert out == STAMP + expected.encode()
    assert yamlrocks.loads_all(out) == yamlrocks.loads_all(
        source, option=yamlrocks.OPT_YAML_1_1
    )
    assert yamlrocks.upgrade(out) == out


def test_upgrade_save_keeps_the_documents_it_does_not_rewrite(tmp_path):
    """save() of an upgraded stream writes the documents it left alone as they were."""
    path = tmp_path / "config.yaml"
    path.write_bytes(f"{UNTOUCHED}---\na: yes\n".encode())
    doc = yamlrocks.load(path, option=UPGRADE_RT)

    doc.save()

    assert path.read_bytes() == (
        STAMP + f"{UNTOUCHED}...\n%YAML 1.2\n---\na: true\n".encode()
    )


@pytest.mark.parametrize(
    ("text", "written"),
    [
        pytest.param(
            f"{UNTOUCHED}---\non: yes\n",
            f"{UNTOUCHED}---\ntrue: true\n",
            id="first-untouched",
        ),
        pytest.param(
            f"on: yes\n---\n{UNTOUCHED}",
            f"true: true\n---\n{UNTOUCHED}",
            id="later-untouched",
        ),
        pytest.param(
            f"%YAML 1.1\n---\n{UNTOUCHED}",
            f"%YAML 1.2\n---\n{UNTOUCHED}",
            id="only-restamped",
        ),
        pytest.param(
            f"{UNTOUCHED}...\n%YAML 1.1\n---\n{UNTOUCHED}",
            f"{UNTOUCHED}...\n%YAML 1.2\n---\n{UNTOUCHED}",
            id="later-restamped",
        ),
    ],
)
@pytest.mark.parametrize("shape", LATER_DOCUMENT_ROOTS)
def test_upgrade_keeps_the_documents_of_an_included_file_it_does_not_rewrite(
    tmp_path, shape, text, written
):
    """A document of an included file that needs no rewrite keeps its bytes on save."""
    root, file = LATER_DOCUMENT_ROOTS[shape]
    (tmp_path / file).parent.mkdir(parents=True, exist_ok=True)
    (tmp_path / "root.yaml").write_bytes(root.encode())
    (tmp_path / file).write_bytes(text.encode())
    option = (
        yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_UPGRADE_1_1
    )
    doc = yamlrocks.load(tmp_path / "root.yaml", option=option)

    assert {os.path.basename(path) for path in doc.save()} == {"f.yaml"}
    assert (tmp_path / file).read_bytes() == written.encode()


@pytest.mark.parametrize("newline", ["\r\n", "\r"], ids=["crlf", "cr"])
@pytest.mark.parametrize("edited", [0, 1])
def test_upgrade_writes_one_line_ending_for_a_carriage_return_stream(newline, edited):
    """A stream in `\\r\\n` or `\\r` upgrades in its own line endings throughout."""
    documents = ["a: 1", "b: 2"]
    documents[edited] = "a: yes"
    source = f"{newline}---{newline}".join(documents) + newline

    out = yamlrocks.upgrade(source)

    expected = [document.replace("yes", "true") for document in documents]
    between = f"{newline}...{newline}%YAML 1.2{newline}---{newline}"
    stamp = f"%YAML 1.2{newline}---{newline}"
    assert out == (stamp + between.join(expected) + newline).encode()


@pytest.mark.parametrize("newline", ["\r\n", "\r"], ids=["crlf", "cr"])
@pytest.mark.parametrize("shape", LATER_DOCUMENT_ROOTS)
def test_upgrade_writes_one_line_ending_for_a_carriage_return_included_file(
    tmp_path, shape, newline
):
    """An included file in `\\r\\n` or `\\r` is written back in its own line endings."""
    root, file = LATER_DOCUMENT_ROOTS[shape]
    (tmp_path / file).parent.mkdir(parents=True, exist_ok=True)
    (tmp_path / "root.yaml").write_bytes(root.encode())
    (tmp_path / file).write_bytes(f"x: 1{newline}---{newline}on: yes{newline}".encode())
    option = (
        yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES | yamlrocks.OPT_UPGRADE_1_1
    )
    doc = yamlrocks.load(tmp_path / "root.yaml", option=option)

    assert {os.path.basename(path) for path in doc.save()} == {"f.yaml"}
    assert (tmp_path / file).read_bytes() == (
        f"x: 1{newline}---{newline}true: true{newline}".encode()
    )


def test_upgrade_rewrites_a_lenient_later_document_behind_a_directive(tmp_path):
    """A lenient later document of a member whose root is an !include is rewritten."""
    files = {
        "root.yaml": "a: !include_dir_named d\n",
        "d/m.yaml": "!include ../leaf.yaml\n---\nvalues: [\n  'a'\n]\n",
        "leaf.yaml": "x: 1\n",
    }
    for name, text in files.items():
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / name).write_bytes(text.encode())
    option = (
        yamlrocks.OPT_PYYAML_COMPAT
        | yamlrocks.OPT_ROUND_TRIP
        | yamlrocks.OPT_INCLUDES
        | yamlrocks.OPT_UPGRADE_1_1
    )
    doc = yamlrocks.load(tmp_path / "root.yaml", option=option)

    assert {os.path.basename(path) for path in doc.save()} == {"m.yaml"}
    written = (tmp_path / "d" / "m.yaml").read_bytes()
    assert written == b"!include ../leaf.yaml\n---\nvalues: [\n  'a'\n ]\n"
    assert len(yamlrocks.loads_all(written)) == 2
    reloaded = yamlrocks.load(tmp_path / "root.yaml", option=yamlrocks.OPT_INCLUDES)
    assert reloaded == {"a": {"m": {"x": 1}}}


# Streams with no document at all. A `%YAML` directive needs a document to
# belong to, so stamping one onto these would add a document out of nothing.
STREAMS_WITHOUT_DOCUMENTS = [
    b"",
    b"\xef\xbb\xbf",
    b"# only a comment\n",
    b"\n  \n\n",
    b"\xef\xbb\xbf# only a comment\n",
]
UPGRADE_RT = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_UPGRADE_1_1


@pytest.mark.parametrize("source", STREAMS_WITHOUT_DOCUMENTS)
def test_upgrade_leaves_a_stream_without_documents_unchanged(source):
    """An upgraded stream with no documents re-emits as it was, without a stamp."""
    doc = yamlrocks.loads(source, option=UPGRADE_RT)

    output = doc.to_yaml()

    assert output == source
    assert yamlrocks.loads_all(output) == []
    assert yamlrocks.upgrade(source) == source


@pytest.mark.parametrize("source", STREAMS_WITHOUT_DOCUMENTS)
def test_reformatting_upgrade_keeps_a_stream_without_documents_empty(source):
    """`upgrade(preserve_comments=False)` adds no document to a stream without one."""
    output = yamlrocks.upgrade(source, preserve_comments=False)

    assert output == b""
    assert yamlrocks.loads_all(output) == []


@pytest.mark.parametrize(
    "source",
    [
        b"a: yes\n---\nb: 0777\n",
        b"a: 1\n---\n---\nb: on\n",
        b"%YAML 1.1\n---\na: yes\n...\n%YAML 1.2\n---\nb: yes\n",
        b"--- x\n--- |+\n  y\n\n",
    ],
)
def test_reformatting_upgrade_returns_every_document(source):
    """`upgrade(preserve_comments=False)` returns every document, as the default path does."""
    output = yamlrocks.upgrade(source, preserve_comments=False)
    expected = yamlrocks.loads_all(source, option=yamlrocks.OPT_YAML_1_1)

    assert yamlrocks.loads_all(output) == expected
    assert yamlrocks.loads_all(output) == yamlrocks.loads_all(yamlrocks.upgrade(source))
    assert output.count(b"%YAML 1.2\n---\n") == len(expected)


def test_reformatting_upgrade_separates_documents_as_the_default_path_does():
    """Each reformatted document is stamped, and the one before it closed with `...`."""
    output = yamlrocks.upgrade(b"a: yes\n---\nb: 0777\n", preserve_comments=False)

    assert output == STAMP + b"a: true\n...\n" + STAMP + b"b: 511\n"


@pytest.mark.parametrize("source", STREAMS_WITHOUT_DOCUMENTS)
def test_upgrade_save_leaves_a_stream_without_documents_unchanged(tmp_path, source):
    """`save()` of an upgraded stream with no documents writes it back unstamped."""
    path = tmp_path / "config.yaml"
    path.write_bytes(source)
    doc = yamlrocks.load(str(path), option=UPGRADE_RT)

    doc.save(str(tmp_path / "copy.yaml"))

    assert (tmp_path / "copy.yaml").read_bytes() == source


def test_upgrade_stamps_a_stream_of_one_empty_document():
    """An explicit empty document is still a document, so the upgrade stamps it."""
    output = yamlrocks.upgrade(b"---\n")

    assert output == STAMP
    assert yamlrocks.loads_all(output) == [None]

    reformatted = yamlrocks.upgrade(b"---\n", preserve_comments=False)

    assert yamlrocks.loads_all(reformatted) == [None]


def test_upgrade_leaves_a_directive_line_inside_a_bare_document_alone():
    """A `%YAML` line inside a bare later document's quoted scalar stays text."""
    source = b'%YAML 1.1\n---\na: yes\n...\n"one\n%YAML 1.1\ntwo"\n'

    output = yamlrocks.loads(source, option=UPGRADE_RT).to_yaml()

    assert yamlrocks.loads_all(output) == [{"a": True}, "one %YAML 1.1 two"]


def test_upgrade_restamps_a_directive_behind_a_whitespace_only_line():
    """A line of spaces between a later document's directives does not hide its `%YAML`."""
    source = b"a: yes\n...\n%TAG !e! tag:example.org,2026:\n   \n%YAML 1.1\n---\nx: 1\n"

    output = yamlrocks.loads(source, option=UPGRADE_RT).to_yaml()

    assert output.count(b"%YAML") == 2
    assert b"%YAML 1.1" not in output
    assert yamlrocks.loads_all(output) == [{"a": True}, {"x": 1}]


def test_upgrade_reads_a_no_break_space_line_as_content():
    """A bare document opening on a no-break space keeps a later `%YAML` line as text."""
    source = "a: yes\n...\n\u00a0\n%YAML 1.1\n".encode()

    output = yamlrocks.loads(source, option=UPGRADE_RT).to_yaml()

    assert yamlrocks.loads_all(output) == [{"a": True}, "\u00a0 %YAML 1.1"]


@pytest.mark.parametrize(
    "opening",
    ["...\n", "# c\n...\n", "...\n\n...\n", "...\n%YAML 1.1\n---\n"],
)
def test_upgrade_stamps_a_first_document_behind_stray_end_markers(opening):
    """Stray `...` lines opening a stream stay ahead of the first document's stamp."""
    source = f"{opening}a: 1\n---\nb: yes\n".encode()

    output = yamlrocks.loads(source, option=UPGRADE_RT).to_yaml()

    assert b"%YAML 1.1" not in output
    assert yamlrocks.loads_all(output) == [{"a": 1}, {"b": True}]


@pytest.mark.parametrize("opening", ["...\n", "# c\n...\n", "... # x\n"])
def test_upgrade_stamps_a_single_document_behind_stray_end_markers(opening):
    """A stray `...` opening a one-document stream does not become a document of its own."""
    output = yamlrocks.loads(f"{opening}a: 1\n".encode(), option=UPGRADE_RT).to_yaml()

    assert yamlrocks.loads_all(output) == [{"a": 1}]


@pytest.mark.parametrize(
    "included",
    [
        "...\n%YAML 1.1\n---\nx: 1\n",
        "# c\n...\n%YAML 1.1\n---\nx: 1\n",
        "...\n---\nx: 1\n",
    ],
)
def test_upgrade_save_stamps_an_included_file_behind_stray_end_markers(
    tmp_path, included
):
    """An included file opening on a stray `...` is stamped past it and still loads."""
    (tmp_path / "f.yaml").write_text(included)
    (tmp_path / "root.yaml").write_text("%YAML 1.1\n---\nr: !include f.yaml\nq: 1\n")
    doc = yamlrocks.load(
        str(tmp_path / "root.yaml"), option=UPGRADE_RT | yamlrocks.OPT_INCLUDES
    )

    doc["q"] = 2
    doc.save(str(tmp_path / "root.yaml"))

    written = (tmp_path / "f.yaml").read_text()
    assert "%YAML 1.1" not in written
    assert yamlrocks.loads_all(written) == [{"x": 1}]


# -- The upgrade writes only what it rewrites -----------------------------------
#
# A rewritten scalar goes in the place of the one it was loaded as, and the
# stamp goes on top. Everything else keeps its text: spacing, comments, flow
# padding, and the indentation of a block under a rewritten key.


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        pytest.param(
            "a:   yes   # pad\nb: [1,  2]\n# c\nc: 0o17\n",
            '%YAML 1.2\n---\na:   true   # pad\nb: [1,  2]\n# c\nc: "0o17"\n',
            id="values",
        ),
        pytest.param(
            "%YAML 1.1\n---\na:   on\nb: {x:  1}\n",
            "%YAML 1.2\n---\na:   true\nb: {x:  1}\n",
            id="declared",
        ),
        pytest.param(
            "on:\n    push:\n    pull_request:  # pr\nname:  ci\n",
            "%YAML 1.2\n---\ntrue:\n    push:\n    pull_request:  # pr\nname:  ci\n",
            id="key",
        ),
        pytest.param(
            "{on: 1,  off:  0777}\n",
            "%YAML 1.2\n---\n{true: 1,  false:  511}\n",
            id="flow",
        ),
        pytest.param(
            "- &a yes\n-   *a\n- !!bool  off\n",
            "%YAML 1.2\n---\n- &a true\n-   *a\n- !!bool  false\n",
            id="properties",
        ),
        pytest.param(
            "a: yes\n---\nb:  [1,  2]   # k\nc:   no\n...\n",
            "%YAML 1.2\n---\na: true\n...\n%YAML 1.2\n---\nb:  [1,  2]   # k\nc:   false\n...\n",
            id="stream",
        ),
        pytest.param(
            "a:   yes\r\nb: [1,  2]\r\n",
            "%YAML 1.2\r\n---\r\na:   true\r\nb: [1,  2]\r\n",
            id="crlf",
        ),
    ],
)
def test_upgrade_writes_only_what_it_rewrites(source, expected):
    """The upgrade rewrites only the 1.1 scalars and the stamp; the rest keeps its text."""
    loaded = yamlrocks.loads(source, option=UPGRADE_RT)

    assert yamlrocks.upgrade(source) == expected.encode()
    assert loaded.to_yaml() == expected.encode()
    assert yamlrocks.loads_all(expected) == yamlrocks.loads_all(
        source, option=yamlrocks.OPT_YAML_1_1
    )


def test_upgrade_rebuilds_a_scalar_whose_tag_it_rewrites():
    """A core-tagged scalar that becomes `!!str` is rebuilt, its old tag not kept."""
    out = yamlrocks.upgrade("a: !!int 0o17   # t\nb: 1\n")

    assert yamlrocks.loads(out) == {"a": "0o17", "b": 1}
    assert b"!!int" not in out


def test_an_edit_after_the_upgrade_stays_in_place():
    """An edit to an upgraded document is written into the upgraded text."""
    doc = yamlrocks.loads("on:   yes\nb: [1,  2]  # k\nc: 1\n", option=UPGRADE_RT)

    doc["c"] = 2

    assert doc.to_yaml() == b"%YAML 1.2\n---\ntrue:   true\nb: [1,  2]  # k\nc: 2\n"


def test_upgrade_save_writes_only_what_it_rewrites_in_an_included_file(tmp_path):
    """An included file gets only its rewritten scalars and its directive."""
    (tmp_path / "root.yaml").write_bytes(b"a:  !include f.yaml\nb:   on\n")
    (tmp_path / "f.yaml").write_bytes(b"%YAML 1.1\n---\nx:   yes   # c\nz: [1,  2]\n")
    doc = yamlrocks.load(
        tmp_path / "root.yaml", option=UPGRADE_RT | yamlrocks.OPT_INCLUDES
    )

    doc.save()

    assert (tmp_path / "root.yaml").read_bytes() == (
        b"%YAML 1.2\n---\na:  !include f.yaml\nb:   true\n"
    )
    assert (tmp_path / "f.yaml").read_bytes() == (
        b"%YAML 1.2\n---\nx:   true   # c\nz: [1,  2]\n"
    )


# Each layout with how many characters of the key's span are not the key
# itself: its properties, the line break and indentation after them, and
# the blanks before its `:`.
KEY_LAYOUTS = {
    "block": ("{key}: 1\nb:  2\n", 0),
    "anchor-above": ("{{&a\n  {key}: 1, b:  2}}\n", 5),
    "blanks-before-colon": ("{{!!str\n  {key}   : 1, b:  2}}\n", 11),
}


@pytest.mark.parametrize("short", [0, 1, 2, 3])
@pytest.mark.parametrize("layout", KEY_LAYOUTS)
def test_upgrade_keeps_a_quoted_key_within_the_implicit_key_limit(layout, short):
    """A key the upgrade quotes past the implicit key limit still reloads."""
    text, around = KEY_LAYOUTS[layout]
    # `short` characters below the longest key the layout can hold: quoting
    # adds two, so the first two still fit and the other two do not.
    key = "0o" + "7" * (1024 - around - 2 - short)
    source = text.format(key=key)
    expected = yamlrocks.loads(source, option=yamlrocks.OPT_YAML_1_1)

    out = yamlrocks.upgrade(source)

    assert yamlrocks.loads(out) == expected


@pytest.mark.parametrize(
    ("source", "index", "expected"),
    [
        pytest.param(
            "x: yes\n---\n  a: 1\n  b:  2\n  c: 3\n",
            1,
            "x: true\n...\n%YAML 1.2\n---\n  b:  2\n  c: 3\n",
            id="later",
        ),
        pytest.param(
            "  a: 1\n  b: yes\n  c:  2\n---\nz: 3\n",
            0,
            "  b: true\n  c:  2\n...\n%YAML 1.2\n---\nz: 3\n",
            id="first",
        ),
    ],
)
def test_upgrade_keeps_an_indented_root_loadable_after_a_delete(
    source, index, expected
):
    """A document whose root is indented keeps its indentation through a delete."""
    doc = yamlrocks.loads(source, option=UPGRADE_RT)

    del doc[index]["a"]

    assert doc.to_yaml() == STAMP + expected.encode()
