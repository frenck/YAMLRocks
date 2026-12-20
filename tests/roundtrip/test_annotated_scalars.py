"""Annotated scalars: the loader builds them without calling ``__new__``.

A load makes ``YAMLRocksAnnotatedStr``/``Int``/``Float`` values in Rust and fills
their attributes directly, while hand-built values go through the public
``__new__``. These tests pin that both paths give the same objects, and that
everything a user does with one (writing attributes, subclassing, copying,
pickling) keeps working.
"""

from __future__ import annotations

import copy
import pickle
import subprocess
import sys

import pytest

import yamlrocks

ANN = yamlrocks.OPT_ANNOTATED
NUM = ANN | yamlrocks.OPT_ANNOTATE_NUMBERS

SCALAR_CLASSES = [
    yamlrocks.YAMLRocksAnnotatedStr,
    yamlrocks.YAMLRocksAnnotatedInt,
    yamlrocks.YAMLRocksAnnotatedFloat,
]

# One plain value per class, keyed by class.
VALUES = {
    yamlrocks.YAMLRocksAnnotatedStr: "hello",
    yamlrocks.YAMLRocksAnnotatedInt: 7,
    yamlrocks.YAMLRocksAnnotatedFloat: 1.5,
}

# The public constructor's parameters after ``value``, in order, with values that
# differ from every default.
CONSTRUCTOR_ARGUMENTS = {
    "line": 12,
    "column": 3,
    "config_file": "configuration.yaml",
    "end_line": 14,
    "end_column": 9,
    "style": "double",
    "source_tag": "!include",
    "source_target": "automations.yaml",
    "offset": 120,
    "end_offset": 180,
}

# The attribute each constructor parameter lands in.
ATTRIBUTE_FOR = {
    "line": "__line__",
    "column": "__column__",
    "config_file": "__file__",
    "end_line": "__end_line__",
    "end_column": "__end_column__",
    "style": "__style__",
    "source_tag": "__source_tag__",
    "source_target": "__source_target__",
    "offset": "__offset__",
    "end_offset": "__end_offset__",
}

ATTRIBUTES = list(ATTRIBUTE_FOR.values())

# What hand construction with CONSTRUCTOR_ARGUMENTS gives, by attribute.
EXPECTED = {ATTRIBUTE_FOR[name]: value for name, value in CONSTRUCTOR_ARGUMENTS.items()}

# Values to write over every attribute, all different from EXPECTED.
WRITES = {
    "__line__": 40,
    "__column__": 5,
    "__file__": "packages/lights.yaml",
    "__end_line__": 41,
    "__end_column__": 2,
    "__style__": "literal",
    "__source_tag__": "!secret",
    "__source_target__": "api_key",
    "__offset__": 900,
    "__end_offset__": 950,
}

PROTOCOLS = [2, 3, 4, 5]


def _hand_built(cls):
    """Build an instance of ``cls`` by hand with every constructor argument set."""
    return cls(VALUES[cls], *CONSTRUCTOR_ARGUMENTS.values())


def _attributes(value):
    """Return every annotation attribute of ``value``, by name."""
    return {name: getattr(value, name) for name in ATTRIBUTES}


def _loaded(tmp_path):
    """Load one string, int, and float from a real file, keyed by class."""
    path = tmp_path / "configuration.yaml"
    path.write_text("text: 'hello'\nnumber: 7\nratio: 1.5\n")
    data = yamlrocks.load(str(path), option=NUM)
    return {
        yamlrocks.YAMLRocksAnnotatedStr: data["text"],
        yamlrocks.YAMLRocksAnnotatedInt: data["number"],
        yamlrocks.YAMLRocksAnnotatedFloat: data["ratio"],
    }


# Pickles written by the build before loads stopped calling ``__new__`` (main at
# 4701a8b), one per class at the lowest and highest protocol this suite covers.
# Each holds a value built by hand from CONSTRUCTOR_ARGUMENTS.
OLD_LAYOUT_PICKLES = {
    ("str", 2): (
        b"\x80\x02cyamlrocks\nYAMLRocksAnnotatedStr\nq\x00X\x05\x00\x00\x00hello"
        b"q\x01\x85q\x02\x81q\x03N}q\x04(X\n\x00\x00\x00__column__q\x05K\x03X"
        b"\x0e\x00\x00\x00__end_column__q\x06K\tX\x0c\x00\x00\x00__end_line__q"
        b"\x07K\x0eX\x0e\x00\x00\x00__end_offset__q\x08K\xb4X\x08\x00\x00\x00__f"
        b"ile__q\tX\x12\x00\x00\x00configuration.yamlq\nX\x08\x00\x00\x00__line_"
        b"_q\x0bK\x0cX\n\x00\x00\x00__offset__q\x0cKxX\x0e\x00\x00\x00__source_t"
        b"ag__q\rX\x08\x00\x00\x00!includeq\x0eX\x11\x00\x00\x00__source_target_"
        b"_q\x0fX\x10\x00\x00\x00automations.yamlq\x10X\t\x00\x00\x00__style__q"
        b"\x11X\x06\x00\x00\x00doubleq\x12u\x86q\x13b."
    ),
    ("str", 5): (
        b"\x80\x05\x95\x15\x01\x00\x00\x00\x00\x00\x00\x8c\tyamlrocks\x94\x8c"
        b"\x15YAMLRocksAnnotatedStr\x94\x93\x94\x8c\x05hello\x94\x85\x94\x81\x94"
        b"N}\x94(\x8c\n__column__\x94K\x03\x8c\x0e__end_column__\x94K\t\x8c\x0c_"
        b"_end_line__\x94K\x0e\x8c\x0e__end_offset__\x94K\xb4\x8c\x08__file__"
        b"\x94\x8c\x12configuration.yaml\x94\x8c\x08__line__\x94K\x0c\x8c\n__off"
        b"set__\x94Kx\x8c\x0e__source_tag__\x94\x8c\x08!include\x94\x8c\x11__sou"
        b"rce_target__\x94\x8c\x10automations.yaml\x94\x8c\t__style__\x94\x8c"
        b"\x06double\x94u\x86\x94b."
    ),
    ("int", 2): (
        b"\x80\x02cyamlrocks\nYAMLRocksAnnotatedInt\nq\x00K\x07\x85q\x01\x81q"
        b"\x02}q\x03(X\x08\x00\x00\x00__line__q\x04K\x0cX\n\x00\x00\x00__column_"
        b"_q\x05K\x03X\x08\x00\x00\x00__file__q\x06X\x12\x00\x00\x00configuratio"
        b"n.yamlq\x07X\x0c\x00\x00\x00__end_line__q\x08K\x0eX\x0e\x00\x00\x00__e"
        b"nd_column__q\tK\tX\t\x00\x00\x00__style__q\nX\x06\x00\x00\x00doubleq"
        b"\x0bX\x0e\x00\x00\x00__source_tag__q\x0cX\x08\x00\x00\x00!includeq\rX"
        b"\x11\x00\x00\x00__source_target__q\x0eX\x10\x00\x00\x00automations.yam"
        b"lq\x0fX\n\x00\x00\x00__offset__q\x10KxX\x0e\x00\x00\x00__end_offset__q"
        b"\x11K\xb4ub."
    ),
    ("int", 5): (
        b"\x80\x05\x95\x0c\x01\x00\x00\x00\x00\x00\x00\x8c\tyamlrocks\x94\x8c"
        b"\x15YAMLRocksAnnotatedInt\x94\x93\x94K\x07\x85\x94\x81\x94}\x94(\x8c"
        b"\x08__line__\x94K\x0c\x8c\n__column__\x94K\x03\x8c\x08__file__\x94\x8c"
        b"\x12configuration.yaml\x94\x8c\x0c__end_line__\x94K\x0e\x8c\x0e__end_c"
        b"olumn__\x94K\t\x8c\t__style__\x94\x8c\x06double\x94\x8c\x0e__source_ta"
        b"g__\x94\x8c\x08!include\x94\x8c\x11__source_target__\x94\x8c\x10automa"
        b"tions.yaml\x94\x8c\n__offset__\x94Kx\x8c\x0e__end_offset__\x94K\xb4ub."
    ),
    ("float", 2): (
        b"\x80\x02cyamlrocks\nYAMLRocksAnnotatedFloat\nq\x00G?\xf8\x00\x00\x00"
        b"\x00\x00\x00\x85q\x01\x81q\x02}q\x03(X\x08\x00\x00\x00__line__q\x04K"
        b"\x0cX\n\x00\x00\x00__column__q\x05K\x03X\x08\x00\x00\x00__file__q\x06X"
        b"\x12\x00\x00\x00configuration.yamlq\x07X\x0c\x00\x00\x00__end_line__q"
        b"\x08K\x0eX\x0e\x00\x00\x00__end_column__q\tK\tX\t\x00\x00\x00__style__"
        b"q\nX\x06\x00\x00\x00doubleq\x0bX\x0e\x00\x00\x00__source_tag__q\x0cX"
        b"\x08\x00\x00\x00!includeq\rX\x11\x00\x00\x00__source_target__q\x0eX"
        b"\x10\x00\x00\x00automations.yamlq\x0fX\n\x00\x00\x00__offset__q\x10KxX"
        b"\x0e\x00\x00\x00__end_offset__q\x11K\xb4ub."
    ),
    ("float", 5): (
        b"\x80\x05\x95\x15\x01\x00\x00\x00\x00\x00\x00\x8c\tyamlrocks\x94\x8c"
        b"\x17YAMLRocksAnnotatedFloat\x94\x93\x94G?\xf8\x00\x00\x00\x00\x00\x00"
        b"\x85\x94\x81\x94}\x94(\x8c\x08__line__\x94K\x0c\x8c\n__column__\x94K"
        b"\x03\x8c\x08__file__\x94\x8c\x12configuration.yaml\x94\x8c\x0c__end_li"
        b"ne__\x94K\x0e\x8c\x0e__end_column__\x94K\t\x8c\t__style__\x94\x8c\x06d"
        b"ouble\x94\x8c\x0e__source_tag__\x94\x8c\x08!include\x94\x8c\x11__sourc"
        b"e_target__\x94\x8c\x10automations.yaml\x94\x8c\n__offset__\x94Kx\x8c"
        b"\x0e__end_offset__\x94K\xb4ub."
    ),
}


# -- Hand construction through the public constructor --------------------------


@pytest.mark.parametrize("cls", SCALAR_CLASSES)
def test_hand_construction_with_positional_arguments(cls):
    """Every positional constructor argument lands in its attribute."""
    value = _hand_built(cls)
    assert type(value) is cls
    assert value == VALUES[cls]
    assert _attributes(value) == EXPECTED
    assert value.__config_file__ == "configuration.yaml"
    assert value.is_include


@pytest.mark.parametrize("cls", SCALAR_CLASSES)
def test_hand_construction_with_keyword_arguments(cls):
    """Every keyword constructor argument lands in its attribute."""
    value = cls(VALUES[cls], **CONSTRUCTOR_ARGUMENTS)
    assert value == VALUES[cls]
    assert _attributes(value) == EXPECTED


@pytest.mark.parametrize("cls", SCALAR_CLASSES)
def test_hand_construction_defaults(cls):
    """A value built from just its value gets the documented defaults."""
    value = cls(VALUES[cls])
    assert _attributes(value) == {
        "__line__": 0,
        "__column__": 0,
        "__file__": None,
        "__end_line__": 0,
        "__end_column__": 0,
        "__style__": "plain",
        "__source_tag__": None,
        "__source_target__": None,
        "__offset__": 0,
        "__end_offset__": 0,
    }


# -- Loaded values match hand-built ones ---------------------------------------


@pytest.mark.parametrize("cls", SCALAR_CLASSES)
def test_loaded_value_equals_the_same_value_built_by_hand(cls, tmp_path):
    """A loaded scalar has the type and attributes of one built by hand from them."""
    loaded = _loaded(tmp_path)[cls]
    rebuilt = cls(
        VALUES[cls],
        **{name: getattr(loaded, ATTRIBUTE_FOR[name]) for name in ATTRIBUTE_FOR},
    )
    assert type(loaded) is cls
    assert loaded == rebuilt
    assert _attributes(loaded) == _attributes(rebuilt)
    assert loaded.__file__ == str(tmp_path / "configuration.yaml")


def test_loaded_attributes_have_the_builtin_types(tmp_path):
    """Loaded positions are plain ints and the text attributes plain str or None."""
    for value in _loaded(tmp_path).values():
        for name in ("__line__", "__column__", "__end_line__", "__end_column__"):
            assert type(getattr(value, name)) is int
        assert type(value.__offset__) is int
        assert type(value.__end_offset__) is int
        assert type(value.__file__) is str
        assert type(value.__style__) is str
        assert value.__source_tag__ is None
        assert value.__source_target__ is None


def test_loaded_string_keeps_the_slot_layout():
    """A loaded string has the ten slots and no instance ``__dict__``."""
    text = yamlrocks.loads(b"a: hello\n", option=ANN)["a"]
    assert sorted(yamlrocks.YAMLRocksAnnotatedStr.__slots__) == sorted(ATTRIBUTES)
    assert not hasattr(text, "__dict__")
    with pytest.raises(AttributeError):
        text.anything_else = 1


@pytest.mark.parametrize("key", ["number", "ratio"])
def test_loaded_numbers_keep_their_attributes_in_the_instance_dict(key):
    """A loaded int or float holds the ten attributes in its ``__dict__``, in order."""
    value = yamlrocks.loads(b"number: 7\nratio: 1.5\n", option=NUM)[key]
    assert list(vars(value)) == ATTRIBUTES


def test_files_of_one_load_each_name_their_own_values(tmp_path):
    """Values from an included file and from the root name their own file."""
    (tmp_path / "sub.yaml").write_text("inner: hello\ncount: 3\n")
    root = tmp_path / "configuration.yaml"
    root.write_text("outer: hi\nsub: !include sub.yaml\nlast: bye\n")
    data = yamlrocks.load(str(root), option=NUM | yamlrocks.OPT_INCLUDES)
    assert data["outer"].__file__ == str(root)
    assert data["last"].__file__ == str(root)
    assert data["sub"]["inner"].__file__ == str(tmp_path / "sub.yaml")
    assert data["sub"]["count"].__file__ == str(tmp_path / "sub.yaml")


def test_lines_past_the_small_int_cache_are_exact():
    """Line numbers above 256 are right on keys, values, and multi-line scalars."""
    filler = b"".join(b"k%d: v\n" % index for index in range(300))
    data = yamlrocks.loads(filler + b"block: |\n  one\n  two\nafter: x\n", option=ANN)
    key = next(key for key in data if key == "block")
    assert (key.__line__, key.__end_line__) == (301, 301)
    assert (data["block"].__line__, data["block"].__end_line__) == (301, 304)
    assert (data["after"].__line__, data["after"].__end_line__) == (304, 304)
    assert data["k299"].__line__ == 300


# -- Writing attributes ----------------------------------------------------------


@pytest.mark.parametrize("cls", SCALAR_CLASSES)
@pytest.mark.parametrize("origin", ["hand built", "loaded"])
def test_every_attribute_is_writable(cls, origin, tmp_path):
    """Every attribute takes a new value, seen on the next read."""
    value = _hand_built(cls) if origin == "hand built" else _loaded(tmp_path)[cls]
    for name, new in WRITES.items():
        setattr(value, name, new)
    assert _attributes(value) == WRITES
    assert value.__config_file__ == "packages/lights.yaml"
    assert value.is_secret
    assert not value.is_include


@pytest.mark.parametrize("cls", SCALAR_CLASSES)
def test_config_file_and_file_stay_one_value_on_a_loaded_scalar(cls, tmp_path):
    """Writing ``__config_file__`` or ``__file__`` on a loaded scalar changes both."""
    value = _loaded(tmp_path)[cls]
    value.__config_file__ = "packages/one.yaml"
    assert value.__file__ == "packages/one.yaml"
    value.__file__ = "packages/two.yaml"
    assert value.__config_file__ == "packages/two.yaml"


def test_writing_one_value_leaves_its_neighbors_alone(tmp_path):
    """Values that share a file and a style keep their own attributes when one changes."""
    path = tmp_path / "configuration.yaml"
    path.write_text("a: one\nb: two\n")
    data = yamlrocks.load(str(path), option=ANN)
    first, second = data["a"], data["b"]
    first.__file__ = "elsewhere.yaml"
    first.__style__ = "folded"
    first.__line__ = 99
    assert second.__file__ == str(path)
    assert second.__style__ == "plain"
    assert second.__line__ == 2


# -- Subclasses --------------------------------------------------------------------


class NodeStrClass(yamlrocks.YAMLRocksAnnotatedStr):
    """A Home Assistant style subclass with its own slot."""

    __slots__ = ("origin",)


class TaggedStr(yamlrocks.YAMLRocksAnnotatedStr):
    """A subclass whose ``__new__`` takes an extra argument, named for ``pickle``."""

    __slots__ = ("tag",)

    def __new__(cls, value, tag, **positions):
        """Build the string and remember ``tag`` alongside the positions."""
        node = super().__new__(cls, value, **positions)
        node.tag = tag
        return node

    def __getnewargs__(self):
        """Hand ``pickle`` and ``copy`` the arguments ``__new__`` needs."""
        return (str(self), self.tag)


class NodeIntClass(yamlrocks.YAMLRocksAnnotatedInt):
    """A plain subclass of the annotated int."""


def test_subclass_with_own_slots_constructs_and_writes():
    """A subclass adding a slot builds through the base constructor and writes it."""
    node = NodeStrClass("hello", line=4, config_file="configuration.yaml")
    node.origin = "hand built"
    assert type(node) is NodeStrClass
    assert (node, node.__line__, node.__config_file__) == (
        "hello",
        4,
        "configuration.yaml",
    )
    assert node.origin == "hand built"
    assert not hasattr(node, "__dict__")


def test_subclass_overriding_new_constructs():
    """A subclass with its own ``__new__`` passes positions through to the base."""
    node = TaggedStr("hello", "custom", line=7, style="single")
    assert (node, node.tag, node.__line__, node.__style__) == (
        "hello",
        "custom",
        7,
        "single",
    )


def _duplicates(value, protocol=5):
    """Return ``value`` after copy, deepcopy, and a pickle round trip."""
    return {
        "copy": copy.copy(value),
        "deepcopy": copy.deepcopy(value),
        "pickle": pickle.loads(pickle.dumps(value, protocol)),
    }


@pytest.mark.parametrize("protocol", PROTOCOLS)
def test_subclasses_survive_copy_deepcopy_and_pickle(protocol):
    """Subclasses keep their type, positions, and own attributes when duplicated."""
    slotted = NodeStrClass("hello", **CONSTRUCTOR_ARGUMENTS)
    slotted.origin = "hand built"
    tagged = TaggedStr("hello", "custom", **CONSTRUCTOR_ARGUMENTS)
    number = NodeIntClass(7, **CONSTRUCTOR_ARGUMENTS)
    number.extra = "kept"

    for how, restored in _duplicates(slotted, protocol).items():
        assert type(restored) is NodeStrClass, how
        assert _attributes(restored) == EXPECTED, how
        assert restored.origin == "hand built", how
    for how, restored in _duplicates(tagged, protocol).items():
        assert type(restored) is TaggedStr, how
        assert _attributes(restored) == EXPECTED, how
        assert restored.tag == "custom", how
    for how, restored in _duplicates(number, protocol).items():
        assert type(restored) is NodeIntClass, how
        assert _attributes(restored) == EXPECTED, how
        assert restored.extra == "kept", how


# -- Copy and pickle -----------------------------------------------------------------


@pytest.mark.parametrize("cls", SCALAR_CLASSES)
@pytest.mark.parametrize("protocol", PROTOCOLS)
@pytest.mark.parametrize("origin", ["hand built", "loaded"])
def test_scalars_survive_copy_deepcopy_and_pickle(cls, protocol, origin, tmp_path):
    """copy, deepcopy, and every modern pickle protocol keep type, value, and attributes."""
    value = _hand_built(cls) if origin == "hand built" else _loaded(tmp_path)[cls]
    for how, restored in _duplicates(value, protocol).items():
        assert type(restored) is cls, how
        assert restored == value, how
        assert _attributes(restored) == _attributes(value), how


@pytest.mark.parametrize("protocol", PROTOCOLS)
def test_a_pickled_load_restores_every_value(protocol, tmp_path):
    """A whole loaded tree pickles and restores with every scalar's attributes."""
    path = tmp_path / "configuration.yaml"
    path.write_text("a: one\nb:\n  - 'two'\n  - 3\n  - 4.5\nc: one\n")
    data = yamlrocks.load(str(path), option=NUM)
    restored = pickle.loads(pickle.dumps(data, protocol))
    assert restored == data
    for original, copied in (
        (data["a"], restored["a"]),
        (data["c"], restored["c"]),
        *zip(data["b"], restored["b"], strict=True),
    ):
        assert type(copied) is type(original)
        assert _attributes(copied) == _attributes(original)


@pytest.mark.parametrize(("name", "protocol"), list(OLD_LAYOUT_PICKLES))
def test_pickles_from_before_the_direct_build_still_load(name, protocol):
    """A pickle written before loads stopped calling ``__new__`` restores in full."""
    cls = {
        "str": yamlrocks.YAMLRocksAnnotatedStr,
        "int": yamlrocks.YAMLRocksAnnotatedInt,
        "float": yamlrocks.YAMLRocksAnnotatedFloat,
    }[name]
    restored = pickle.loads(OLD_LAYOUT_PICKLES[(name, protocol)])
    assert type(restored) is cls
    assert restored == VALUES[cls]
    assert _attributes(restored) == EXPECTED


# -- Value semantics ---------------------------------------------------------------


def test_loaded_strings_hash_and_compare_as_str():
    """A loaded string equals, hashes like, and looks up as the plain string."""
    data = yamlrocks.loads(b"name: kitchen\nother: kitchen\n", option=ANN)
    name = data["name"]
    assert isinstance(name, str)
    assert name == "kitchen"
    assert hash(name) == hash("kitchen")
    assert name == data["other"]
    assert {"kitchen": 1}[name] == 1
    assert {name: 1}["kitchen"] == 1
    assert data["name"] is name
    assert str(name) == "kitchen"
    assert type(str(name)) is str


def test_loaded_numbers_hash_and_compare_as_numbers():
    """Loaded ints and floats equal, hash like, and look up as the plain numbers."""
    data = yamlrocks.loads(b"port: 8080\nratio: 1.5\n", option=NUM)
    port, ratio = data["port"], data["ratio"]
    assert isinstance(port, int)
    assert isinstance(ratio, float)
    assert (port, ratio) == (8080, 1.5)
    assert (hash(port), hash(ratio)) == (hash(8080), hash(1.5))
    assert {8080: "port", 1.5: "ratio"}[port] == "port"
    assert {8080: "port", 1.5: "ratio"}[ratio] == "ratio"


@pytest.mark.parametrize(
    ("class_name", "source", "option"),
    [
        ("YAMLRocksAnnotatedStr", b"value: kitchen", ANN),
        ("YAMLRocksAnnotatedInt", b"value: 8080", NUM),
        ("YAMLRocksAnnotatedFloat", b"value: 1.5", NUM),
    ],
)
def test_a_load_does_not_call_the_python_constructor(
    monkeypatch, class_name, source, option
):
    """A load builds the scalar itself: a ``__new__`` that raises is never reached."""
    annotated = getattr(yamlrocks, class_name)

    def refuse(cls, *args, **kwargs):
        raise AssertionError(f"{cls.__name__}.__new__ was called by a load")

    monkeypatch.setattr(annotated, "__new__", refuse)

    value = yamlrocks.loads(source, option=option)["value"]

    assert type(value) is annotated
    assert value.__line__ == 1


# The loader looks the slots up once per process, on the first annotated load,
# so a tampered class is only seen by a process that has not loaded yet.
_LOAD_WITH_A_TAMPERED_SLOT = """
import yamlrocks


class Wide(str):
    __slots__ = tuple(f"pad{number}" for number in range(64)) + ("__line__",)


class Renamed(str):
    __slots__ = ("__column__",)


annotated = yamlrocks.YAMLRocksAnnotatedStr
tamper = input()

if tamper == "foreign":
    annotated.__line__ = Wide.__dict__["__line__"]
elif tamper == "renamed":
    annotated.__line__ = Renamed.__dict__["__column__"]
elif tamper == "alias":
    annotated.__line__ = annotated.__dict__["__column__"]
elif tamper == "property":
    annotated.__line__ = property(lambda self: 1)
elif tamper == "object":
    yamlrocks.YAMLRocksAnnotatedStr = object

try:
    yamlrocks.loads(b"name: kitchen", option=yamlrocks.OPT_ANNOTATED)
except TypeError as error:
    print(error)
"""


@pytest.mark.parametrize("replacement", ["foreign", "renamed", "alias", "property"])
def test_a_load_refuses_a_slot_the_class_did_not_declare(replacement):
    """A ``__line__`` swapped for another class's slot or a property raises ``TypeError``."""
    # A slot of a larger class has an offset past the end of an annotated str,
    # so writing through it would corrupt memory rather than fail.
    result = subprocess.run(
        [sys.executable, "-c", _LOAD_WITH_A_TAMPERED_SLOT],
        input=replacement.encode(),
        capture_output=True,
        check=True,
        timeout=60,
    )

    assert result.stdout.decode().strip() == (
        "YAMLRocksAnnotatedStr.__line__ is not a writable object slot"
    )


def test_a_load_refuses_a_class_replaced_by_object():
    """``object`` in place of the annotated str raises ``TypeError``, it has no base."""
    result = subprocess.run(
        [sys.executable, "-c", _LOAD_WITH_A_TAMPERED_SLOT],
        input=b"object",
        capture_output=True,
        check=True,
        timeout=60,
    )

    assert result.stdout.decode().strip() == (
        "YAMLRocksAnnotatedStr has no base constructor"
    )
