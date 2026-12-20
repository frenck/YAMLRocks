"""A `%YAML` directive picks the schema of its own document, not the stream's."""

from __future__ import annotations

import pytest

import yamlrocks

# The same `b: yes` reads as a string under 1.2 and as a boolean under 1.1, so
# each stream shows which schema its second document was read under.
ONE_ONE_THEN_ONE_TWO = b"%YAML 1.1\n---\na: yes\n...\n%YAML 1.2\n---\nb: yes\n"
ONE_TWO_THEN_ONE_ONE = b"%YAML 1.2\n---\na: yes\n...\n%YAML 1.1\n---\nb: yes\n"
# Per the spec, a directive belongs to the one document after it, so a second
# document opened by a bare `---` has no directives at all.
ONE_ONE_THEN_BARE = b"%YAML 1.1\n---\na: yes\n---\nb: yes\n"
BARE_THEN_ONE_ONE = b"a: yes\n...\n%YAML 1.1\n---\nb: yes\n"

STREAMS = [
    (ONE_ONE_THEN_ONE_TWO, [{"a": True}, {"b": "yes"}]),
    (ONE_TWO_THEN_ONE_ONE, [{"a": "yes"}, {"b": True}]),
    (ONE_ONE_THEN_BARE, [{"a": True}, {"b": "yes"}]),
    (BARE_THEN_ONE_ONE, [{"a": "yes"}, {"b": True}]),
]


def _plain(documents):
    """Each loaded document as plain data, whatever object the mode returns."""
    return [
        doc.to_dict() if isinstance(doc, yamlrocks.YAMLRocksDocument) else dict(doc)
        for doc in documents
    ]


@pytest.mark.parametrize(
    "mode",
    [0, yamlrocks.OPT_ANNOTATED, yamlrocks.OPT_ROUND_TRIP],
    ids=["fast", "annotated", "round-trip"],
)
@pytest.mark.parametrize(("source", "expected"), STREAMS)
def test_each_document_reads_under_its_own_directive(mode, source, expected):
    """loads_all() types each document by its own `%YAML` directive in every mode."""
    assert _plain(yamlrocks.loads_all(source, option=mode)) == expected


@pytest.mark.parametrize(
    "mode",
    [0, yamlrocks.OPT_ANNOTATED, yamlrocks.OPT_ROUND_TRIP],
    ids=["fast", "annotated", "round-trip"],
)
def test_a_document_without_a_directive_follows_the_options(mode):
    """A directive-less document after a 1.2 one reads under OPT_YAML_1_1."""
    source = b"%YAML 1.2\n---\na: yes\n---\nb: yes\n"
    documents = yamlrocks.loads_all(source, option=mode | yamlrocks.OPT_YAML_1_1)

    assert _plain(documents) == [{"a": "yes"}, {"b": True}]


@pytest.mark.parametrize(("source", "expected"), STREAMS)
def test_loads_returns_the_first_document_under_its_directive(source, expected):
    """loads() of a mixed stream returns the first document, read by its directive."""
    assert yamlrocks.loads(source) == expected[0]


@pytest.mark.parametrize(("source", "_expected"), STREAMS)
def test_round_trip_reemits_a_mixed_stream_byte_for_byte(source, _expected):
    """An unmodified mixed-version stream re-emits exactly, per document and whole."""
    documents = yamlrocks.loads_all(source, option=yamlrocks.OPT_ROUND_TRIP)
    assert b"".join(doc.to_yaml() for doc in documents) == source

    whole = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    assert whole.to_yaml() == source


@pytest.mark.parametrize(
    "mode",
    [0, yamlrocks.OPT_ANNOTATED, yamlrocks.OPT_ROUND_TRIP],
    ids=["fast", "annotated", "round-trip"],
)
@pytest.mark.parametrize(
    ("source", "line"),
    [(ONE_ONE_THEN_ONE_TWO, 3), (ONE_TWO_THEN_ONE_ONE, 7), (BARE_THEN_ONE_ONE, 5)],
)
def test_yaml_1_1_warn_covers_only_the_1_1_documents(caplog, mode, source, line):
    """OPT_YAML_1_1_WARN warns about the documents read as 1.1, and only those."""
    with caplog.at_level("WARNING", logger="yamlrocks"):
        yamlrocks.loads_all(source, option=mode | yamlrocks.OPT_YAML_1_1_WARN)

    messages = [record.message for record in caplog.records]
    assert len(messages) == 1
    assert f"at line {line}, column 4" in messages[0]


@pytest.mark.parametrize(
    "mode",
    [0, yamlrocks.OPT_ANNOTATED, yamlrocks.OPT_ROUND_TRIP],
    ids=["fast", "annotated", "round-trip"],
)
def test_duplicate_keys_compare_under_each_documents_schema(mode):
    """`yes` and `true` repeat a key only in a document read as 1.1."""
    keys = b"yes: 1\ntrue: 2\n"
    option = mode | yamlrocks.OPT_DUPLICATE_KEYS_ERROR

    as_1_2 = b"%YAML 1.1\n---\na: 1\n...\n%YAML 1.2\n---\n" + keys
    assert len(yamlrocks.loads_all(as_1_2, option=option)) == 2

    as_1_1 = b"%YAML 1.2\n---\na: 1\n...\n%YAML 1.1\n---\n" + keys
    with pytest.raises(yamlrocks.YAMLRocksDuplicateKeyError):
        yamlrocks.loads_all(as_1_1, option=option)


def test_pyyaml_compat_still_ignores_the_directive():
    """OPT_PYYAML_COMPAT reads every document the PyYAML way, directives or not."""
    out = yamlrocks.loads_all(ONE_ONE_THEN_ONE_TWO, option=yamlrocks.OPT_PYYAML_COMPAT)
    assert out == [{"a": True}, {"b": True}]


def test_yaml_version_still_reports_the_first_document():
    """yaml_version() keeps reporting the first document's declaration."""
    assert yamlrocks.yaml_version(ONE_ONE_THEN_ONE_TWO) == "1.1"
    assert yamlrocks.yaml_version(BARE_THEN_ONE_ONE) is None


def test_upgrade_leaves_a_document_declared_1_2_alone():
    """upgrade() keeps the meaning of a later document already declared 1.2."""
    out = yamlrocks.upgrade(ONE_ONE_THEN_ONE_TWO)

    assert out == b"%YAML 1.2\n---\na: true\n...\n%YAML 1.2\n---\nb: yes\n"
    assert yamlrocks.loads_all(out) == [{"a": True}, {"b": "yes"}]


def test_upgrade_rewrites_a_later_document_declared_1_1():
    """upgrade() rewrites a later 1.1 document and declares it 1.2."""
    out = yamlrocks.upgrade(ONE_TWO_THEN_ONE_ONE)

    assert out == b"%YAML 1.2\n---\na: yes\n...\n%YAML 1.2\n---\nb: true\n"
    assert yamlrocks.loads_all(out) == [{"a": "yes"}, {"b": True}]


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (
            b"a: 1\n---\nc: 0777\nd: 1:30\n",
            b"%YAML 1.2\n---\na: 1\n...\n%YAML 1.2\n---\nc: 511\nd: 90\n",
        ),
        (
            BARE_THEN_ONE_ONE,
            b"%YAML 1.2\n---\na: true\n...\n%YAML 1.2\n---\nb: true\n",
        ),
        (
            ONE_ONE_THEN_BARE,
            b"%YAML 1.2\n---\na: true\n...\n%YAML 1.2\n---\nb: true\n",
        ),
        (
            b"a: yes\n...\n%TAG !e! tag:x:\n---\nb: !e!foo on\n",
            b"%YAML 1.2\n---\na: true\n...\n%YAML 1.2\n%TAG !e! tag:x:\n---\nb: !e!foo on\n",
        ),
    ],
)
def test_upgrade_declares_every_document_1_2(source, expected):
    """upgrade() stamps `%YAML 1.2` on each document of a stream, not just the first."""
    assert yamlrocks.upgrade(source) == expected


@pytest.mark.parametrize(
    "source",
    [
        b"a: 1\n---\nc: 0777777777777777777777777777777\nd: 1:30\n",
        ONE_ONE_THEN_ONE_TWO,
        ONE_TWO_THEN_ONE_ONE,
        ONE_ONE_THEN_BARE,
        BARE_THEN_ONE_ONE,
        b"# head\n%YAML 1.2\n---\n---\na: yes\n",
    ],
)
def test_upgraded_stream_reads_the_same_under_every_option(source):
    """An upgraded stream reads the same with or without the 1.1 options, and is stable."""
    out = yamlrocks.upgrade(source)
    expected = yamlrocks.loads_all(out)

    assert yamlrocks.loads_all(out, option=yamlrocks.OPT_YAML_1_1) == expected
    upgrading = yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_UPGRADE_1_1
    documents = yamlrocks.loads_all(out, option=upgrading)
    assert [document.to_dict() for document in documents] == expected
    assert yamlrocks.upgrade(out) == out


def test_upgrade_keeps_a_stream_already_declared_1_2_byte_for_byte():
    """A stream whose every document already declares 1.2 comes back unchanged."""
    source = b"%YAML 1.2\n---\na: 1\n...\n%YAML 1.2 # keep\n---\nb: yes  # note\n"
    assert yamlrocks.upgrade(source) == source


def test_round_trip_upgrade_load_stamps_every_document():
    """loads(OPT_ROUND_TRIP | OPT_UPGRADE_1_1) re-emits each document declared 1.2."""
    doc = yamlrocks.loads(
        b"a: yes\n---\nb: 0777\n",
        option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_UPGRADE_1_1,
    )
    assert doc.to_yaml() == b"%YAML 1.2\n---\na: true\n...\n%YAML 1.2\n---\nb: 511\n"


def test_save_writes_an_upgrade_that_only_restamps_a_later_document(tmp_path):
    """save() writes the file when the upgrade changed only a later directive."""
    path = tmp_path / "config.yaml"
    path.write_bytes(b"%YAML 1.2\n---\na: 1\n...\n%YAML 1.1\n---\nb: 1\n")
    doc = yamlrocks.load(
        str(path), option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_UPGRADE_1_1
    )

    assert doc.save() == [str(path)]
    assert path.read_bytes() == doc.to_yaml()
    assert path.read_bytes().endswith(b"...\n%YAML 1.2\n---\nb: 1\n")


def test_upgrade_reads_an_included_files_documents_by_their_own_directive(tmp_path):
    """A later document of an included file keeps its own `%YAML 1.2` reading."""
    root = tmp_path / "root.yaml"
    included = tmp_path / "inc.yaml"
    root.write_bytes(
        b"%YAML 1.2\n---\nx: 1\n...\n%YAML 1.1\n---\nv: !include inc.yaml\n"
    )
    included.write_bytes(b"a: yes\n...\n%YAML 1.2\n---\nb: yes\n")
    doc = yamlrocks.load(
        str(root),
        option=yamlrocks.OPT_ROUND_TRIP
        | yamlrocks.OPT_UPGRADE_1_1
        | yamlrocks.OPT_INCLUDES,
    )
    doc.save()

    assert included.read_bytes() == b"a: true\n...\n%YAML 1.2\n---\nb: yes\n"


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (
            b"a: 1\n...\n%YAML 1.1\n---\n",
            b"%YAML 1.2\n---\na: 1\n...\n%YAML 1.2\n---\n",
        ),
        (b"---\n---\n", b"%YAML 1.2\n---\n...\n%YAML 1.2\n---\n"),
        (
            b"a: 1\n---\n# only\n---\nb: 2\n--- # end\n",
            b"%YAML 1.2\n---\na: 1\n...\n%YAML 1.2\n---\n# only\n"
            b"...\n%YAML 1.2\n---\nb: 2\n...\n%YAML 1.2\n--- # end\n",
        ),
        (
            b"a: 1\n...\n%TAG !e! tag:x:\n# note\n%YAML 1.1\n---\n",
            b"%YAML 1.2\n---\na: 1\n...\n%TAG !e! tag:x:\n# note\n%YAML 1.2\n---\n",
        ),
        # A lone `\r` and `\r\n` end a line as `\n` does, so the existing
        # `%YAML 1.1` is found and rewritten, not shadowed by a second one,
        # and the stream keeps its line endings.
        (
            b"a: 1\r...\r%TAG !e! tag:x:\r%YAML 1.1\r---\r",
            b"%YAML 1.2\r---\ra: 1\r...\r%TAG !e! tag:x:\r%YAML 1.2\r---\r",
        ),
        (
            b"a: 1\r...\r%TAG !e! tag:x:\r# note\r%YAML 1.1\r---\r",
            b"%YAML 1.2\r---\ra: 1\r...\r%TAG !e! tag:x:\r# note\r%YAML 1.2\r---\r",
        ),
        (
            b"a: 1\r\n...\r\n%TAG !e! tag:x:\r\n# note\r\n%YAML 1.1\r\n---\r\n",
            b"%YAML 1.2\r\n---\r\na: 1\r\n...\r\n%TAG !e! tag:x:\r\n# note\r\n%YAML 1.2\r\n---\r\n",
        ),
    ],
)
def test_upgrade_declares_empty_documents_1_2(source, expected):
    """upgrade() stamps empty documents too, keeping the document count."""
    out = yamlrocks.upgrade(source)

    assert out == expected
    assert len(yamlrocks.loads_all(out)) == len(yamlrocks.loads_all(source))
    assert yamlrocks.upgrade(out) == out


def test_upgrade_keeps_the_comment_on_a_rewritten_directive():
    """upgrade() replaces only the version of a later `%YAML 1.1 # note` line."""
    out = yamlrocks.upgrade(b"a: 1\n...\n%YAML 1.1 # migration note\n---\nb: yes\n")
    assert (
        out == b"%YAML 1.2\n---\na: 1\n...\n%YAML 1.2 # migration note\n---\nb: true\n"
    )


def _load_upgraded_with_includes(path):
    """Load `path` round-trip, upgraded from 1.1, with its includes resolved."""
    return yamlrocks.load(
        str(path),
        option=yamlrocks.OPT_ROUND_TRIP
        | yamlrocks.OPT_UPGRADE_1_1
        | yamlrocks.OPT_INCLUDES,
    )


def test_upgrade_restamps_an_included_files_declared_versions(tmp_path):
    """save() writes an upgraded included file with its `%YAML 1.1` lines as 1.2."""
    root = tmp_path / "root.yaml"
    included = tmp_path / "inc.yaml"
    root.write_bytes(b"v: !include inc.yaml\n")
    included.write_bytes(
        b"%YAML 1.1 # keep\n---\na: yes\n...\n%YAML 1.1\n---\nb: yes\n---\nc: yes\n"
    )
    doc = _load_upgraded_with_includes(root)

    assert doc.save() == [str(included)]
    # The third document declared no version, so it gets none.
    assert included.read_bytes() == (
        b"%YAML 1.2 # keep\n---\na: true\n...\n%YAML 1.2\n---\nb: true\n---\nc: true\n"
    )
    assert root.read_bytes() == b"v: !include inc.yaml\n"


def test_upgrade_restamps_an_included_file_with_only_a_later_1_1_directive(tmp_path):
    """save() writes an included file whose only change is a later directive."""
    root = tmp_path / "root.yaml"
    included = tmp_path / "inc.yaml"
    root.write_bytes(b"v: !include inc.yaml\n")
    included.write_bytes(b"a: 1\n...\n%YAML 1.1\n---\nb: 1\n")

    _load_upgraded_with_includes(root).save()

    assert included.read_bytes() == b"a: 1\n...\n%YAML 1.2\n---\nb: 1\n"


def test_upgrade_leaves_an_included_file_without_a_version_alone(tmp_path):
    """save() does not stamp an included file that never declared a version."""
    root = tmp_path / "root.yaml"
    included = tmp_path / "inc.yaml"
    root.write_bytes(b"v: !include inc.yaml\n")
    included.write_bytes(b"a: 1\n---\nb: 1\n")

    assert _load_upgraded_with_includes(root).save() == []
    assert included.read_bytes() == b"a: 1\n---\nb: 1\n"


# The later document reads `yes` and `true` as two keys under its own 1.2; the
# first reads `yes` as a boolean under its 1.1.
MIXED_KEYS = b"%YAML 1.1\n---\nyes: 1\n...\n%YAML 1.2\n---\nyes: 1\ntrue: 2\n"


def test_round_trip_reads_each_document_under_its_own_directive():
    """A round-trip stream reads a later document's keys under its directive."""
    doc = yamlrocks.loads(
        MIXED_KEYS,
        option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_DUPLICATE_KEYS_ERROR,
    )

    assert doc.to_dict() == [{True: 1}, {"yes": 1, True: 2}]
    assert yamlrocks.to_json(doc) == b'[{"true":1},{"yes":1,"true":2}]'

    later = doc[1]
    assert later["yes"] == 1
    assert later.get(True) == 2
    assert "yes" in later
    assert later.keys() == ["yes", True]
    assert later.node["yes"].value == 1
    assert later.node[True].value == 2


def test_round_trip_first_document_keeps_its_own_reading():
    """The first document of a mixed stream still reads under its 1.1."""
    doc = yamlrocks.loads(MIXED_KEYS, option=yamlrocks.OPT_ROUND_TRIP)

    first = doc[0]
    assert first[True] == 1
    assert "yes" not in first
    assert doc.locate([True]) is not None
    assert doc.locate(["yes"]) is None


def test_round_trip_writes_each_document_under_its_own_directive():
    """A new value is quoted the way the document it lands in reads it."""
    # `1:20` is a sexagesimal integer under 1.1 and a string under 1.2.
    doc = yamlrocks.loads(
        b"%YAML 1.2\n---\na: 1\n...\n%YAML 1.1\n---\nb: 1\n",
        option=yamlrocks.OPT_ROUND_TRIP,
    )
    doc[0]["a"] = "1:20"
    doc[1]["b"] = "1:20"

    out = doc.to_yaml()
    assert out == b'%YAML 1.2\n---\na: 1:20\n...\n%YAML 1.1\n---\nb: "1:20"\n'
    assert yamlrocks.loads_all(out) == [{"a": "1:20"}, {"b": "1:20"}]


# The directive follows lines ended by a lone `\r`, which a scan of the text
# for `\n` alone misses; the parse does not.
CR_ONLY_1_2 = b"# head\r%YAML 1.2\r---\ryes: 1\rtrue: 2\r"


@pytest.mark.parametrize(
    "mode",
    [0, yamlrocks.OPT_ANNOTATED, yamlrocks.OPT_ROUND_TRIP],
    ids=["fast", "annotated", "round-trip"],
)
def test_first_document_reads_its_directive_after_lone_cr_breaks(mode):
    """Every load path reads a `\\r`-only stream's `%YAML 1.2` as the checks do."""
    option = mode | yamlrocks.OPT_YAML_1_1 | yamlrocks.OPT_DUPLICATE_KEYS_ERROR
    loaded = yamlrocks.loads(CR_ONLY_1_2, option=option)

    assert _plain([loaded]) == [{"yes": 1, True: 2}]
    assert yamlrocks.yaml_version(CR_ONLY_1_2) == "1.2"


def test_schema_validation_reads_the_first_documents_own_directive():
    """JSON Schema validation reads scalars under the document's own directive."""
    # `yes` is the string the schema asks for under 1.2, a boolean under 1.1.
    schema = {"type": "object", "properties": {"x": {"type": "string"}}}
    source = b"# head\r%YAML 1.2\r---\rx: yes\r"

    for mode in (0, yamlrocks.OPT_ANNOTATED, yamlrocks.OPT_ROUND_TRIP):
        yamlrocks.loads(source, option=mode | yamlrocks.OPT_YAML_1_1, schema=schema)


def _replace_later_document(doc, value):
    """Replace the second document's root through the index."""
    doc[1] = value


def _replace_later_document_node(doc, value):
    """Replace the second document's root through its node cursor."""
    doc[1].node.value = value


@pytest.mark.parametrize(
    "replace", [_replace_later_document, _replace_later_document_node]
)
def test_replacing_a_document_keeps_its_directive(replace):
    """A replaced document root keeps its `%YAML`, so its value reads back."""
    doc = yamlrocks.loads(
        b"%YAML 1.1\n---\na: 1\n...\n%YAML 1.2\n---\nb: 1\n",
        option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_YAML_1_1,
    )
    # `1:20` is a string under 1.2, so it is written plain into the 1.2
    # document, and reads back as 80 if the directive is lost.
    replace(doc, {"b": "1:20"})

    out = doc.to_yaml()
    assert out == b"%YAML 1.1\n---\na: 1\n...\n%YAML 1.2\n---\nb: 1:20\n"
    assert yamlrocks.loads_all(out, option=yamlrocks.OPT_YAML_1_1) == [
        {"a": 1},
        {"b": "1:20"},
    ]


def test_upgrade_reads_an_included_file_as_its_parent_does(tmp_path):
    """A `%YAML 1.1` file included from a 1.2 document is read and kept as 1.2."""
    root = tmp_path / "root.yaml"
    included = tmp_path / "inc.yaml"
    root.write_bytes(b"%YAML 1.2\n---\nv: !include inc.yaml\n")
    included.write_bytes(b"%YAML 1.1\n---\nb: yes\n")

    doc = _load_upgraded_with_includes(root)
    doc.save()

    # The document reads the file's `yes` as 1.2, a string, and the upgrade
    # agrees: nothing in the file is upgraded, so nothing is declared 1.2.
    assert doc.to_dict() == {"v": {"b": "yes"}}
    assert included.read_bytes() == b"%YAML 1.1\n---\nb: yes\n"


def test_upgrade_reads_each_directory_file_as_its_parent_does(tmp_path):
    """Every file of a directory include is upgraded under the parent's schema."""
    root = tmp_path / "root.yaml"
    root.write_bytes(b"%YAML 1.1\n---\nv: !include_dir_merge_list d\n")
    directory = tmp_path / "d"
    directory.mkdir()
    (directory / "a.yaml").write_bytes(b"%YAML 1.2\n---\n- yes\n")
    (directory / "b.yaml").write_bytes(b"%YAML 1.1\n---\n- on\n")

    doc = _load_upgraded_with_includes(root)
    doc.save()

    # Both read as 1.1 in the document, so both are upgraded. A file already
    # declared 1.2 keeps its directive, one declared 1.1 is restamped.
    assert doc.to_dict() == {"v": [True, True]}
    assert (directory / "a.yaml").read_bytes() == b"%YAML 1.2\n---\n- true\n"
    assert (directory / "b.yaml").read_bytes() == b"%YAML 1.2\n---\n- true\n"


def test_upgrade_quotes_a_1_1_string_that_1_2_reads_as_a_number():
    """upgrade() keeps `0o17` a string, and two keys two keys."""
    out = yamlrocks.upgrade(b"0o17: 1\n15: 2\nv: 0o17\n")

    assert out == b'%YAML 1.2\n---\n"0o17": 1\n15: 2\nv: "0o17"\n'
    assert yamlrocks.loads(out) == {"0o17": 1, 15: 2, "v": "0o17"}


def test_upgrade_checks_duplicate_keys_as_written():
    """An upgrade cannot make the keys a document holds look like duplicates."""
    sevens = "7" * 22
    # Under 1.1, the first key is a C-style octal integer, the second a string.
    source = (
        f'%YAML 1.2\n---\na: 1\n...\n%YAML 1.1\n---\n0{sevens}: 1\n"0o{sevens}": 2\n'
    ).encode()
    doc = yamlrocks.loads(
        source,
        option=yamlrocks.OPT_ROUND_TRIP
        | yamlrocks.OPT_UPGRADE_1_1
        | yamlrocks.OPT_DUPLICATE_KEYS_ERROR,
    )

    assert doc.to_dict()[1] == {int("0o" + sevens, 8): 1, "0o" + sevens: 2}

    with pytest.raises(yamlrocks.YAMLRocksDuplicateKeyError):
        yamlrocks.loads(
            b"%YAML 1.1\n---\nyes: 1\ntrue: 2\n",
            option=yamlrocks.OPT_ROUND_TRIP
            | yamlrocks.OPT_UPGRADE_1_1
            | yamlrocks.OPT_DUPLICATE_KEYS_ERROR,
        )
