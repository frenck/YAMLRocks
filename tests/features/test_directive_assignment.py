"""Assigning over a ``!secret`` or an ``!env_var`` in round-trip mode.

Assigning the value such a directive already resolved to changes nothing, so
the directive stays and the plain value does not end up in the file. Any other
value replaces the directive, as it does any value. In a mapping or a list
assigned as a whole, that goes for each directive under the same key or index.

See ``test_secret_write_back`` for an edit inside the content of a ``!secret``,
and ``test_secret_tag`` and ``test_env_var_tag`` for how the two resolve.
"""

from __future__ import annotations

import pytest

import yamlrocks

SECRETS = """\
password: hunter2
integer: 1
float: 1.0
boolean: true
text: "1"
"null":
nan: .nan
negative_zero: -0.0
day: 2020-01-02
tagged: !color red
login: {user: frenck, port: 1}
ports: [80, 443]
nested: {hosts: [{name: a, up: true}, {name: b, up: false}]}
upgraded: yes
upgraded_map: {mode: 010, flags: [no]}
nan_key: {.nan: hunter2}
huge_key:
  ? 0x{huge}
  : hunter2
nan_keys: {.nan: hunter2, .NaN: hunter2}
nan_paints: {.nan: !color red, .NaN: !paint red}
nan_logins: {.nan: {user: a, .nan: 1}, .NaN: hunter3, user: !color red}
colors: [!color red, red]
paints: {first: !color red, second: !paint red}
""".replace("{huge}", "f" * 4000)

OPTIONS = (
    yamlrocks.OPT_ROUND_TRIP
    | yamlrocks.OPT_INCLUDES
    | yamlrocks.OPT_SECRETS
    | yamlrocks.OPT_ENV_VAR
)


@pytest.fixture
def load(tmp_path, monkeypatch):
    """Load a source as ``config.yaml``, next to the secrets above."""
    monkeypatch.setenv("YAMLROCKS_TOKEN", "abc123")
    (tmp_path / "secrets.yaml").write_text(SECRETS)

    def load_source(source, option=0):
        path = tmp_path / "config.yaml"
        path.write_bytes(source)
        return yamlrocks.load(path, option=OPTIONS | option)

    return load_source


def assert_untouched(doc, source):
    """The document is as it was loaded: the same bytes, and nothing to save."""
    assert doc.to_yaml() == source
    assert doc.save() == []


# -- The value the directive resolved to --------------------------------------


@pytest.mark.parametrize(
    "name",
    [
        "password",
        "integer",
        "float",
        "boolean",
        "text",
        "null",
        "nan",
        "negative_zero",
        "day",
        "tagged",
    ],
)
def test_assigning_a_secret_its_own_value_keeps_the_directive(load, name):
    """A scalar secret assigned the value it reads as stays a !secret."""
    source = f"# Note\nkey:   !secret {name}  # keep\nother: 1\n".encode()
    doc = load(source)
    doc["key"] = doc["key"]
    assert_untouched(doc, source)


@pytest.mark.parametrize(
    "directive", ["!env_var YAMLROCKS_TOKEN", "!env_var YAMLROCKS_UNSET 5432"]
)
def test_assigning_an_env_var_its_own_value_keeps_the_directive(load, directive):
    """An !env_var assigned its value, or its default, stays an !env_var."""
    source = f"key: {directive}\n".encode()
    doc = load(source)
    doc["key"] = doc["key"]
    assert_untouched(doc, source)


@pytest.mark.parametrize("name", ["login", "ports", "nested"])
def test_assigning_a_collection_secret_its_own_value_keeps_the_directive(load, name):
    """A mapping or list secret is compared with the assigned data all the way down."""
    source = f"key: !secret {name}\n".encode()
    doc = load(source)
    doc["key"] = doc["key"].to_dict()
    assert_untouched(doc, source)


def test_key_order_is_no_difference(load):
    """A mapping secret assigned the same keys in another order stays a !secret."""
    source = b"key: !secret login\n"
    doc = load(source)
    doc["key"] = {"port": 1, "user": "frenck"}
    assert_untouched(doc, source)


def test_sequence_items_keep_the_directive(load):
    """Items are covered as mapping values are, by a negative index too."""
    source = b"- !secret password\n- !secret ports\n- !env_var YAMLROCKS_TOKEN\n"
    doc = load(source)
    doc[0] = doc[0]
    doc[1] = doc[1].to_dict()
    doc[-1] = doc[-1]
    assert_untouched(doc, source)


def test_nested_views_keep_the_directive(load):
    """An assignment through a view of a nested collection is covered."""
    source = (
        b"wifi:\n  keys: [!secret password, x]\n  token: !env_var YAMLROCKS_TOKEN\n"
    )
    doc = load(source)
    doc["wifi"]["keys"][0] = doc["wifi"]["keys"][0]
    doc["wifi"]["token"] = "abc123"
    assert_untouched(doc, source)


def test_whole_documents_keep_the_directive(load):
    """Replacing a whole document of a stream that is only a directive is covered."""
    source = b"--- !secret password\n--- !secret login\n--- !env_var YAMLROCKS_TOKEN\n"
    doc = load(source)
    doc[0] = doc[0]
    doc[1] = doc[1].to_dict()
    doc[2] = doc[2]
    assert_untouched(doc, source)


@pytest.mark.parametrize(
    "source", [b"key: !secret password\n", b"key: !env_var YAMLROCKS_TOKEN\n"]
)
def test_the_node_cursor_keeps_the_directive(load, source):
    """Assigning `.value` of a cursor is covered as item assignment is."""
    doc = load(source)
    doc.node["key"].value = doc.node["key"].value
    assert_untouched(doc, source)


def test_a_root_directive_is_kept_through_the_cursor(load):
    """The root node of a document that is only a directive is covered."""
    source = b"!secret password\n"
    doc = load(source)
    doc.node.value = "hunter2"
    assert_untouched(doc, source)


def test_a_directive_in_an_included_file_is_kept(load, tmp_path):
    """A !secret in an included file, or as all of it, is covered."""
    (tmp_path / "wifi.yaml").write_bytes(b"key: !secret password\n")
    (tmp_path / "only.yaml").write_bytes(b"!secret password\n")
    source = b"wifi: !include wifi.yaml\nonly: !include only.yaml\n"
    doc = load(source)
    doc["wifi"]["key"] = doc["wifi"]["key"]
    doc["only"] = doc["only"]
    assert_untouched(doc, source)
    assert (tmp_path / "wifi.yaml").read_bytes() == b"key: !secret password\n"


def test_comments_and_anchors_set_on_the_directive_do_not_matter(load):
    """An edit to the directive itself is kept, and so is the directive."""
    doc = load(b"key: !secret login\n")
    doc.node["key"].anchor = "login"
    doc.node["key"].comment = "from the vault"
    doc["key"] = doc["key"].to_dict()
    assert doc.to_yaml() == b"key: &login !secret login # from the vault\n"


@pytest.mark.parametrize("name", ["upgraded", "upgraded_map"])
def test_an_upgraded_value_keeps_the_directive(load, name):
    """The 1.1 to 1.2 upgrade of a secret's value is no edit to it."""
    doc = load(
        f"%YAML 1.1\n---\nkey: !secret {name}\n".encode(), yamlrocks.OPT_UPGRADE_1_1
    )
    value = doc["key"]
    doc["key"] = value if name == "upgraded" else value.to_dict()
    assert doc.to_yaml() == f"%YAML 1.2\n---\nkey: !secret {name}\n".encode()


# -- Any other value ----------------------------------------------------------


@pytest.mark.parametrize("name", ["integer", "float", "boolean", "text"])
@pytest.mark.parametrize(
    ("value", "text"), [(1, "1"), (1.0, "1.0"), (True, "true"), ("1", '"1"')]
)
def test_only_a_value_of_the_same_type_is_equal(load, name, value, text):
    """`1`, `1.0`, `True` and `"1"` are four values, though Python has three equal."""
    source = f"key: !secret {name}\n".encode()
    doc = load(source)
    same = type(doc["key"]) is type(value)
    doc["key"] = value
    assert doc.to_yaml() == (source if same else f"key: {text}\n".encode())


@pytest.mark.parametrize(
    ("name", "value"),
    [
        ("login", {"user": "frenck", "port": 1.0}),
        ("login", {"user": "frenck", "port": True}),
        ("login", {"user": "frenck"}),
        ("login", {"user": "frenck", "port": 1, "host": "a"}),
        ("ports", [443, 80]),
        ("ports", [80]),
        ("ports", [80, "443"]),
        (
            "nested",
            {"hosts": [{"name": "a", "up": True}, {"name": "b", "up": 0}]},
        ),
        ("negative_zero", 0.0),
        ("null", "null"),
    ],
)
def test_a_different_value_replaces_the_directive(load, name, value):
    """A difference in type, at any depth, or in a key or an item is a new value."""
    doc = load(f"key: !secret {name}\n".encode())
    doc["key"] = value
    assert b"!secret" not in doc.to_yaml()
    assert repr(doc.to_dict()) == repr({"key": value})


def test_a_different_value_replaces_an_env_var(load):
    """A new value takes the place of an !env_var, and is what save() writes."""
    doc = load(b"key: !env_var YAMLROCKS_TOKEN # keep\n")
    doc["key"] = "other"
    assert doc.to_yaml() == b"key: other # keep\n"
    assert doc.save() == [doc.origin]


def test_a_different_custom_tag_replaces_the_directive(load):
    """A tag the value brings along is part of it, though it reads the same."""
    source = b"key: !secret tagged\n"
    doc = load(source)
    doc["key"] = yamlrocks.YAMLRocksTag("!color", "red")
    assert_untouched(doc, source)
    doc["key"] = yamlrocks.YAMLRocksTag("!paint", "red")
    assert doc.to_yaml() == b"key: !paint red\n"


def test_a_value_other_than_the_edited_one_replaces_the_directive(load):
    """After an inner edit, the value from the load is a new value."""
    source = b"key: !secret login\n"
    doc = load(source)
    loaded = doc["key"].to_dict()
    doc["key"]["port"] = 2
    doc["key"] = doc["key"].to_dict()
    assert doc.to_yaml() == source

    doc["key"] = loaded
    assert doc.to_yaml() == b"key:\n  user: frenck\n  port: 1\n"


def test_an_inner_edit_after_an_upgrade_keeps_the_directive(load):
    """The upgraded content is compared as edited, in the document's version."""
    doc = load(
        b"%YAML 1.1\n---\nkey: !secret upgraded_map\n", yamlrocks.OPT_UPGRADE_1_1
    )
    doc["key"]["mode"] = 9
    doc["key"] = doc["key"].to_dict()
    assert doc.to_yaml() == b"%YAML 1.2\n---\nkey: !secret upgraded_map\n"


# -- Directives inside an assigned mapping or list ----------------------------


def test_an_assigned_mapping_keeps_the_directives_in_it(load):
    """A mapping assigned its own data keeps each directive as it is written."""
    source = (
        b"wifi:\n"
        b"  # The router\n"
        b"  password: &pw !secret password # keep\n"
        b"  token: !env_var YAMLROCKS_TOKEN\n"
        b"  login: !secret login\n"
        b"  ssid: home\n"
        b"again: *pw\n"
    )
    doc = load(source)
    doc["wifi"] = doc["wifi"].to_dict()
    assert doc.to_yaml() == source


def test_an_assigned_list_keeps_the_directives_in_it(load):
    """A list assigned its own data keeps each directive, with its comments."""
    source = b"keys:\n- !secret password # keep\n- x\n# Two\n- !secret ports\n"
    doc = load(source)
    doc["keys"] = doc["keys"].to_dict()
    assert doc.to_yaml() == source


def test_directives_are_kept_at_every_depth(load):
    """The path of same keys and same indexes may be of any length."""
    source = b"a:\n  b:\n  - x\n  - c:\n      d: !secret password\n      e: 1\n"
    doc = load(source)
    doc["a"] = doc["a"].to_dict()
    assert doc.to_yaml() == source


def test_only_the_changed_entries_of_a_mapping_are_written(load):
    """A changed or new sibling is written, a removed one goes, the rest stays."""
    doc = load(
        b"wifi:\n  password: !secret password\n  token: !env_var YAMLROCKS_TOKEN\n"
        b"  port: !secret integer\n  ssid: home\n  old: !secret text\n"
    )
    doc["wifi"] = {
        "new": "hunter2",
        "password": "hunter2",
        "token": "other",
        "port": 1.0,
        "ssid": "work",
    }
    assert doc.to_yaml() == (
        b"wifi:\n  new: hunter2\n  password: !secret password\n  token: other\n"
        b"  port: 1.0\n  ssid: work\n"
    )


def test_items_that_still_line_up_keep_their_directive(load):
    """In a list of another length, an index that holds the same value stays."""
    doc = load(b"keys:\n- !secret password\n- x\n- !secret integer\n")
    doc["keys"] = ["hunter2", "y", 2, "z"]
    assert doc.to_yaml() == b"keys:\n- !secret password\n- y\n- 2\n- z\n"
    doc["keys"] = ["hunter2"]
    assert doc.to_yaml() == b"keys:\n- !secret password\n"


def test_items_that_shift_are_written_plain(load):
    """An item in front of a secret moves it to an index that held another value."""
    doc = load(b"keys:\n- !secret password\n- x\n")
    doc["keys"] = ["new", *doc["keys"].to_dict()]
    assert doc.to_yaml() == b"keys:\n- new\n- hunter2\n- x\n"


def test_a_whole_document_keeps_the_directives_in_it(load):
    """Replacing a mapping or list document of a stream is covered."""
    source = b"---\nkey: !secret password\n---\n- !env_var YAMLROCKS_TOKEN\n"
    doc = load(source)
    doc[0] = doc[0].to_dict()
    doc[1] = doc[1].to_dict()
    assert doc.to_yaml() == source


def test_the_node_cursor_keeps_the_directives_in_a_collection(load):
    """Assigning `.value` of a cursor, the root one too, is covered."""
    source = b"wifi:\n  password: !secret password\nkeys:\n- !secret ports\n"
    doc = load(source)
    doc.node["wifi"].value = {"password": "hunter2"}
    doc.node.value = doc.to_dict()
    assert doc.to_yaml() == source


def test_a_collection_in_an_included_file_keeps_its_directives(load, tmp_path):
    """The write goes to the included file, with the directive in it."""
    included = tmp_path / "wifi.yaml"
    included.write_bytes(b"keys:\n- !secret password\n- x\n")
    doc = load(b"wifi: !include wifi.yaml\n")
    doc["wifi"]["keys"] = ["hunter2", "y"]
    assert doc.save() == [str(included)]
    assert included.read_bytes() == b"keys:\n- !secret password\n- y\n"


def test_keys_are_told_apart_by_type(load):
    """The key `true` is another one than `1`, though a dict has them equal."""
    doc = load(b"map:\n  true: !secret password\n  2: !secret password\n")
    doc["map"] = {1: "hunter2", 2: "hunter2"}
    assert doc.to_yaml() == b"map:\n  1: hunter2\n  2: !secret password\n"


def test_a_key_written_as_an_alias_keeps_its_directive(load):
    """The value under `*name` is found by what the key reads as."""
    doc = load(b"name: &n key\nmap:\n  *n : !secret password\n")
    doc["map"] = doc["map"].to_dict()
    assert doc.to_yaml() == b"name: &n key\nmap:\n  key: !secret password\n"


def test_tags_and_inner_edits_inside_a_collection(load):
    """Each kept directive follows the rules of a direct assignment."""
    source = b"map:\n  color: !secret tagged\n  login: !secret login\n"
    doc = load(source)
    doc["map"]["login"]["port"] = 2
    doc["map"] = {
        "color": yamlrocks.YAMLRocksTag("!paint", "red"),
        "login": doc["map"]["login"].to_dict(),
    }
    assert doc.to_yaml() == (b"map:\n  color: !paint red\n  login: !secret login\n")


def test_a_cursor_on_a_kept_directive_stays_valid(load):
    """The kept node is the one that was there, so an edit through it lands."""
    doc = load(b"keys:\n- !secret password\n- x\n")
    cursor = doc.node["keys"][0]
    doc["keys"] = doc["keys"].to_dict()
    cursor.comment = "keep"
    assert doc.to_yaml() == b"keys:\n- !secret password # keep\n- x\n"


# -- What still writes a value plain ------------------------------------------


def test_copying_a_secret_to_another_key_writes_it_plain(load):
    """Only the directive that is assigned over is kept: a copy is plain data."""
    doc = load(b"key: !secret password\n")
    doc["copy"] = doc["key"]
    assert doc.to_yaml() == b"key: !secret password\ncopy: hunter2\n"


@pytest.mark.parametrize(
    ("source", "written"),
    [
        (b"a: &p !secret password\nb: *p\n", b"a: &p !secret password\nb: hunter2\n"),
        (
            b"a: &p !env_var YAMLROCKS_TOKEN\nb: *p\n",
            b"a: &p !env_var YAMLROCKS_TOKEN\nb: abc123\n",
        ),
    ],
)
def test_assigning_over_an_alias_of_a_secret_writes_it_plain(load, source, written):
    """An alias is no directive: a value assigned over it is written."""
    doc = load(source)
    doc["b"] = doc["b"]
    assert doc.to_yaml() == written


def test_overriding_a_merged_in_secret_writes_it_plain(load):
    """A key only a merge key brings in gets an entry of its own, in plain text."""
    doc = load(b"a: &a {p: !secret password}\nb:\n  <<: *a\n")
    doc["b"]["p"] = doc["b"]["p"]
    assert doc.to_yaml() == (
        b"a: &a {p: !secret password}\nb:\n  <<: *a\n  p: hunter2\n"
    )


def test_aliases_and_merges_in_an_assigned_mapping_are_written_plain(load):
    """The data of a mapping has no aliases or merges left to keep."""
    doc = load(
        b"a: &a {p: !secret password}\nv: &v !secret text\n"
        b"b:\n  <<: *a\n  own: !secret password\n  ref: *v\n"
    )
    doc["b"] = doc["b"].to_dict()
    assert doc.to_yaml() == (
        b"a: &a {p: !secret password}\nv: &v !secret text\n"
        b'b:\n  p: hunter2\n  own: !secret password\n  ref: "1"\n'
    )


def test_moving_an_item_writes_it_plain(load):
    """An item taken out of a list and added again is plain data."""
    doc = load(b"keys:\n  - !secret password\n  - x\n")
    doc["keys"].append(doc["keys"].pop(0))
    assert doc.to_yaml() == b"keys:\n  - x\n  - hunter2\n"


def test_replacing_an_include_writes_its_secrets_plain(load, tmp_path):
    """The directives of an included file are not kept in the file replacing it."""
    (tmp_path / "wifi.yaml").write_bytes(b"key: !secret password\n")
    doc = load(b"wifi: !include wifi.yaml\nmap:\n  wifi: !include wifi.yaml\n")
    doc["wifi"] = doc["wifi"].to_dict()
    doc["map"] = doc["map"].to_dict()
    assert doc.to_yaml() == (
        b"wifi:\n  key: hunter2\nmap:\n  wifi:\n    key: hunter2\n"
    )


def test_a_nan_key_is_the_key_it_was(load):
    """``nan`` equals nothing, itself included, but is the same key spelled again."""
    source = b"key: !secret nan_key\n"
    doc = load(source)
    doc["key"] = doc["key"].to_dict()
    assert_untouched(doc, source)


def test_a_tag_that_moved_replaces_the_directive(load):
    """The same tags on other items are an edit, though the items read the same."""
    doc = load(b"key: !secret colors\n")
    doc["key"] = ["red", yamlrocks.YAMLRocksTag("!color", "red")]
    assert doc.to_yaml() == b"key:\n- red\n- !color red\n"


def test_tags_are_matched_by_key_not_by_order(load):
    """A mapping with its tagged values in another order is still the same one."""
    source = b"key: !secret paints\n"
    doc = load(source)
    doc["key"] = {
        "second": yamlrocks.YAMLRocksTag("!paint", "red"),
        "first": yamlrocks.YAMLRocksTag("!color", "red"),
    }
    assert_untouched(doc, source)


def test_a_tag_on_an_assigned_key_is_written(load):
    """The directive stays under a key that gets a tag, and so does the tag."""
    doc = load(b"map:\n  password: !secret password\n")
    doc["map"] = {yamlrocks.YAMLRocksScalar("password", tag="!field"): "hunter2"}
    assert doc.to_yaml() == b"map:\n  !field 'password': !secret password\n"


@pytest.mark.parametrize("name", ["nan_keys", "nan_logins"])
def test_several_nan_keys_are_the_keys_they_were(load, name):
    """A mapping secret with more than one ``nan`` key keeps its directive too."""
    source = f"key: !secret {name}\n".encode()
    doc = load(source)
    doc["key"] = doc["key"].to_dict()
    assert_untouched(doc, source)


def test_tags_under_several_nan_keys_are_matched_in_order(load):
    """Each ``nan`` key finds the tag of the one in its own place."""
    source = b"key: !secret nan_paints\n"
    color = yamlrocks.YAMLRocksTag("!color", "red")
    paint = yamlrocks.YAMLRocksTag("!paint", "red")

    doc = load(source)
    doc["key"] = {float("nan"): color, float("NaN"): paint}
    assert_untouched(doc, source)

    doc["key"] = {float("nan"): paint, float("NaN"): color}
    assert doc.to_yaml() == b"key:\n  .nan: !paint red\n  .nan: !color red\n"


def test_each_nan_key_keeps_a_directive_of_its_own(load):
    """Two directives under ``nan`` keys stay apart, also when they read the same."""
    source = (
        b"map:\n  .nan: !secret password\n  .NaN: !env_var YAMLROCKS_UNSET hunter2\n"
    )
    doc = load(source)
    doc["map"] = doc["map"].to_dict()
    assert doc.to_yaml() == source


@pytest.mark.parametrize(
    ("entries", "expected"),
    [
        (
            b"*n : !secret integer, *n : !secret password",
            b"  .nan: !secret password\n",
        ),
        (
            b"*n : !secret integer, .nan: !secret ports, *n : !secret password",
            b"  .nan: !secret password\n  .nan: !secret ports\n",
        ),
        (
            b"&m .nan: !secret integer, *m : !secret password, *n : !secret ports",
            b"  .nan: !secret password\n  .nan: !secret ports\n",
        ),
    ],
    ids=["alias-twice", "another-between", "anchor-and-alias"],
)
def test_aliases_of_one_nan_are_one_key(load, entries, expected):
    """A ``dict`` finds the ``nan`` an alias repeats, and its last value counts."""
    doc = load(b"n: &n .nan\nmap: {" + entries + b"}\n")
    doc["map"] = doc["map"].to_dict()
    assert doc.to_yaml() == b"n: &n .nan\nmap:\n" + expected


@pytest.mark.parametrize(
    ("entries", "expected"),
    [
        (
            b"<<: *base, .nan: !secret password",
            b"  .nan: 1\n  .nan: 2\n  .nan: !secret password\n",
        ),
        (
            b".nan: !secret password, <<: *base",
            b"  .nan: !secret password\n  .nan: 1\n  .nan: 2\n",
        ),
        (
            b"<<: *base, *n : !secret password, .nan: !secret ports",
            b"  .nan: !secret password\n  .nan: 2\n  .nan: !secret ports\n",
        ),
        (
            b"<<: *base, .nan: {pw: !secret password, x: 1}",
            b"  .nan: 1\n  .nan: 2\n  .nan:\n    pw: !secret password\n    x: 1\n",
        ),
    ],
    ids=["merge-first", "merge-last", "merged-key-overridden", "directive-inside"],
)
def test_nan_keys_a_merge_brings_in_shift_no_directive(load, entries, expected):
    """The ``nan`` keys of a merge are in the ``dict`` too, and are counted."""
    head = b"n: &n .nan\nbase: &base {*n : 1, .nan: 2}\n"
    doc = load(head + b"map: {" + entries + b"}\n")
    doc["map"] = doc["map"].to_dict()
    assert doc.to_yaml() == head + b"map:\n" + expected


def test_another_value_under_one_of_two_nan_keys(load):
    """Only the ``nan`` key with a new value loses its directive."""
    doc = load(b"map:\n  .nan: !secret password\n  .NaN: !secret integer\n")
    doc["map"] = {float("nan"): "hunter2", float("NaN"): 2}
    assert doc.to_yaml() == b"map:\n  .nan: !secret password\n  .nan: 2\n"


def test_nan_keys_in_another_order_are_an_edit(load):
    """Only their order tells ``nan`` keys apart, so a swap is a change."""
    doc = load(b"key: !secret nan_logins\n")
    first, second, user = doc["key"].to_dict().values()
    doc["key"] = {float("nan"): second, float("NaN"): first, "user": user}
    assert b"!secret" not in doc.to_yaml()


def test_two_nan_keys_do_not_find_one_entry_twice(load):
    """A mapping with another key in place of the second ``nan`` is another one."""
    doc = load(b"key: !secret nan_keys\n")
    doc["key"] = {float("nan"): "hunter2", "new": "changed"}
    assert doc.to_yaml() == b"key:\n  .nan: hunter2\n  new: changed\n"


def test_an_anchor_defined_twice_does_not_keep_its_directive(load):
    """An alias means the last anchor of its name, so one of two cannot stay."""
    doc = load(b"map: {a: &x !secret password, b: &x !secret text}\nref: *x\n")
    with pytest.raises(ValueError, match="would remove anchor '&x'"):
        doc["map"] = {"a": "hunter2"}
    assert doc["ref"] == "1"


def test_an_integer_key_too_long_to_print_is_the_key_it_was(load):
    """Python refuses to write such a key in decimal, and it is found anyway."""
    source = b"key: !secret huge_key\n"
    doc = load(source)
    doc["key"] = doc["key"].to_dict()
    assert_untouched(doc, source)
